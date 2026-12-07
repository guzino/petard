// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Symbol-aware debugger tools against a small PIE C fixture: launch in the project
//! root with captured output, symbol and file:line addresses, backtrace, and a data
//! watchpoint. Needs gcc and ptrace (run inside the Docker test container).

use crate::mcp::{call_tool, AppState};
use crate::review::test_support::scratch;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;

const FIXTURE: &str = r#"#include <stdio.h>
int counter;
__attribute__((noinline)) void leaf(int *p) {
    *p += 1;
}
__attribute__((noinline)) void middle(int *p) {
    leaf(p);
}
int main(void) {
    int x = 41; long L = 1, val = 2, slot = 3, loop = 4;
    middle(&x);
    counter = x;
    printf("counter=%d\n", counter);
    fprintf(stderr, "done\n");
    return 3;
}
struct pair {
    int a;
    long b;
    unsigned char c[3];
} g_pair = {1, 2, {3, 4, 5}};
typedef int my_pid;
enum mood { SAD = -2, OK = 0 };
struct quals {
    long long int ll;
    const int ci;
    volatile int vi;
    const double cd;
    my_pid pid;
    enum mood m;
    union { int u_i; float u_f; } u;
    _Atomic unsigned int au;
    volatile unsigned int vu;
    int *restrict rp;
    _Atomic long al[2];
    int *_Atomic api;
    _Atomic int *pai;
    _Atomic int *_Atomic apai;
    const int *const cpc;
    int *const restrict cpr;
    int *const arr[2];
    const int *volatile arr2[2];
    volatile int va[3];
} g_quals = {-6, -11, -12, 1.5, -7, SAD, {5}, 13, 14, 0, {15, 16}};
struct holder {
    signed char tc;
    struct pair hdr;
    struct pair *next;
    void (*fn)(int *);
    union { int as_int; float as_float; };
    double ratio;
} g_holder = {7, {8, 9, {1, 2, 3}}, &g_pair, leaf, {10}, 0.25};
"#;
/// Line of `*p += 1;` in `FIXTURE`.
const LEAF_LINE: u32 = 4;

fn build_fixture(root: &Path) {
    std::fs::write(root.join("fixture.c"), FIXTURE).unwrap();
    // Default Debian gcc output is PIE, which is what the PIE-base math must handle.
    let status = std::process::Command::new("gcc")
        .args([
            "-O0",
            "-g",
            "-fno-omit-frame-pointer",
            "-o",
            "fixture",
            "fixture.c",
        ])
        .current_dir(root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success(), "fixture build failed");
}

async fn tool(state: &Arc<Mutex<AppState>>, name: &str, args: Value) -> Value {
    call_tool(name, args.clone(), state)
        .await
        .unwrap_or_else(|e| panic!("{name} {args}: {e:#}"))
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn symbols_backtrace_watchpoint_and_output_on_a_pie_target() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-tools");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    build_fixture(&root);
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    {
        let mut app = state.lock().await;
        let AppState {
            session, review, ..
        } = &mut *app;
        review
            .register_session("p1", &root, None, &session.ir)
            .expect("review session");
    }

    // #300: a relative binary resolves against the project root, which is the cwd.
    // `never`: the last continue reports `exited` directly, as before #490.
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "fixture", "stop_at_exit": "never" }),
    )
    .await;
    assert_eq!(text(&launched["cwd"]), root.display().to_string());
    assert!(text(&launched["binary"]).ends_with("/p1/fixture"));
    assert_eq!(launched["stop_at_exit"], "never", "{launched}");

    // #297: names, file:line and symbol+off resolve with the PIE base applied.
    let leaf = tool(&state, "lookup_symbol", json!({ "query": "leaf" })).await;
    let leaf_addr = leaf["addr"].as_u64().unwrap();
    assert!(leaf_addr > 0x5000_0000_0000, "PIE runtime address: {leaf}");
    assert_eq!(text(&leaf["location"]["symbol"]), "leaf");
    let plus = tool(&state, "lookup_symbol", json!({ "query": "leaf+0x4" })).await;
    assert_eq!(plus["addr"].as_u64(), Some(leaf_addr + 4));
    let search = tool(&state, "lookup_symbol", json!({ "query": "midd" })).await;
    assert_eq!(text(&search["matches"][0]["name"]), "middle");

    let bp = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": format!("fixture.c:{LEAF_LINE}") }),
    )
    .await;
    let label = text(&bp["location"]);
    assert!(label.starts_with("leaf+"), "{bp}");
    assert!(label.ends_with(&format!("fixture.c:{LEAF_LINE})")), "{bp}");

    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert!(
        text(&stop["stop_reason"]["location"]).starts_with("leaf+"),
        "{stop}"
    );
    let regs = tool(&state, "get_regs", json!({})).await;
    assert!(text(&regs["pc_location"]).starts_with("leaf+"), "{regs}");

    // #298: leaf <- middle <- main, symbolized.
    let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
    let symbols: Vec<&str> = bt["frames"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["symbol"].as_str())
        .collect();
    assert!(
        symbols.starts_with(&["leaf", "middle", "main"]),
        "{symbols:?} / {bt}"
    );
    assert_eq!(bt["frames"][1]["line"], 7, "{bt}");
    // #310: the default is one compact line per frame.
    let compact = tool(&state, "backtrace", json!({})).await;
    let lines: Vec<&str> = compact["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().expect("compact frames are strings"))
        .collect();
    assert!(
        lines[0].starts_with("#0 0x") && lines[0].contains(" leaf"),
        "{compact}"
    );
    assert!(
        lines[1].starts_with("#1 0x") && lines[1].contains("fixture.c:7)"),
        "{compact}"
    );

    // #299: a write watchpoint on a global reports old/new bytes and the writer.
    let id = bp["id"].as_u64().unwrap();
    tool(&state, "remove_breakpoint", json!({ "id": id })).await;
    let watch = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "counter", "kind": "watch_write", "len": 4 }),
    )
    .await;
    assert_eq!(watch["kind"], "watch_write");
    assert_eq!(watch["current_hex"], "00000000");
    let hit = tool(&state, "continue", json!({})).await;
    let reason = &hit["stop_reason"];
    assert_eq!(reason["kind"], "watchpoint", "{hit}");
    assert_eq!(reason["watch"]["old_hex"], "00000000", "{hit}");
    assert_eq!(reason["watch"]["new_hex"], "2a000000", "{hit}");
    assert_eq!(reason["watch"]["changed"], true);
    assert!(
        text(&reason["watch"]["pc_after_location"]).starts_with("main+"),
        "{hit}"
    );
    assert!(
        text(&reason["watch"]["addr_location"]).starts_with("counter"),
        "{hit}"
    );
    let bad = call_tool(
        "set_breakpoint",
        json!({ "addr": "counter+1", "kind": "watch_write", "len": 4 }),
        &state,
    )
    .await;
    assert!(bad.unwrap_err().to_string().contains("aligned"));

    // #300: stdout and stderr are captured and reported on exit.
    let exit = tool(&state, "continue", json!({})).await;
    let reason = &exit["stop_reason"];
    assert_eq!(reason["kind"], "exited", "{exit}");
    assert_eq!(reason["exit_code"], 3);
    assert_eq!(reason["output"]["stdout"]["text"], "counter=42\n", "{exit}");
    assert_eq!(reason["output"]["stderr"]["text"], "done\n", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "counter=42\n");
    assert_eq!(out["live"], false);
}

const CPP_FIXTURE: &str = r#"#include <cstdio>
namespace ns {
struct Widget {
    int n;
    void poke(int d);
};
__attribute__((noinline)) void Widget::poke(int d) { n += d; }
__attribute__((noinline)) void f(int x) { std::printf("%d\n", x); }
__attribute__((noinline)) void f(const char *s) { std::puts(s); }
template <class T> __attribute__((noinline)) T twice(T v) { return v + v; }
}
struct A { int v; };
__attribute__((noinline)) A operator+(const A &a, const A &b) { return A{a.v + b.v}; }
int main() {
    ns::Widget w{1};
    w.poke(2);
    ns::f(w.n);
    ns::f("x");
    A s = A{1} + A{2};
    return ns::twice(s.v) == 6 ? 0 : 1;
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cpp_symbols_demangle_and_resolve_by_source_name() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-cpp");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("fixture.cpp"), CPP_FIXTURE).unwrap();
    let status = std::process::Command::new("g++")
        .args([
            "-O0",
            "-g",
            "-fno-omit-frame-pointer",
            "-o",
            "cpp",
            "fixture.cpp",
        ])
        .current_dir(&root)
        .status()
        .expect("g++ available (run in the Docker test container)");
    assert!(status.success(), "C++ fixture build failed");
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    {
        let mut app = state.lock().await;
        let AppState {
            session, review, ..
        } = &mut *app;
        review
            .register_session("p1", &root, None, &session.ir)
            .expect("review session");
    }
    tool(&state, "launch", json!({ "binary": "cpp" })).await;

    let search = tool(&state, "lookup_symbol", json!({ "query": "Widget::poke" })).await;
    let poke = search["matches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "ns::Widget::poke(int)")
        .unwrap_or_else(|| panic!("{search}"));
    assert_eq!(poke["mangled"], "_ZN2ns6Widget4pokeEi", "{search}");
    let poke_addr = poke["addr"].as_u64().unwrap();

    for (addr, want) in [
        ("ns::Widget::poke", poke_addr),
        ("ns::Widget::poke(int)+0x4", poke_addr + 4),
        ("_ZN2ns6Widget4pokeEi", poke_addr),
    ] {
        let bp = tool(&state, "set_breakpoint", json!({ "addr": addr })).await;
        assert_eq!(bp["addr"].as_u64(), Some(want), "{addr}: {bp}");
        tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    }

    let err = call_tool("set_breakpoint", json!({ "addr": "ns::f" }), &state)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("ns::f is overloaded")
            && err.contains("ns::f(int)")
            && err.contains("ns::f(char const*)"),
        "{err}"
    );
    let f_int = tool(&state, "set_breakpoint", json!({ "addr": "ns::f(int)" })).await;
    tool(&state, "remove_breakpoint", json!({ "id": f_int["id"] })).await;

    let plus = symbol_addr(&state, "operator+").await;
    let plus_8 = symbol_addr(&state, "operator+(A const&, A const&)+0x8").await;
    assert_eq!(plus_8, plus + 8);

    tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "ns::Widget::poke" }),
    )
    .await;
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
    assert_eq!(bt["frames"][0]["symbol"], "ns::Widget::poke(int)", "{bt}");
    assert_eq!(bt["frames"][1]["symbol"], "main", "{bt}");
    let at = tool(
        &state,
        "lookup_symbol",
        json!({ "query": "ns::Widget::poke" }),
    )
    .await;
    assert_eq!(at["location"]["mangled"], "_ZN2ns6Widget4pokeEi", "{at}");
    tool(&state, "stop", json!({})).await;
}

/// A 1 MiB `.bss` array runs far past the file-backed page into an anonymous mapping.
const BSS_FIXTURE: &str = r#"static char big_bss[1 << 20];
int g_zero;
int g_data = 7;
int main(void) {
    big_bss[0x80000] = 1;
    g_zero = g_data;
    return big_bss[0x80000] + g_zero;
}
"#;

/// Reverse `lookup_symbol` of `addr` must name `symbol` at `offset`.
async fn assert_reverse_lookup(state: &Arc<Mutex<AppState>>, addr: u64, symbol: &str, offset: u64) {
    let hex = format!("0x{addr:x}");
    let found = tool(state, "lookup_symbol", json!({ "query": hex })).await;
    assert_eq!(text(&found["location"]["symbol"]), symbol, "{hex}: {found}");
    assert_eq!(found["location"]["offset"], offset, "{hex}: {found}");
}

async fn symbol_addr(state: &Arc<Mutex<AppState>>, name: &str) -> u64 {
    let found = tool(state, "lookup_symbol", json!({ "query": name })).await;
    found["addr"]
        .as_u64()
        .unwrap_or_else(|| panic!("{name}: {found}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reverse_lookup_names_bss_globals() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for pie in [true, false] {
        let base = scratch(if pie { "bss-pie" } else { "bss-no-pie" });
        let workspace = base.join("workspace");
        let root = workspace.join("projects").join("p1");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("bss.c"), BSS_FIXTURE).unwrap();
        let mut args = vec!["-O0", "-g", "-o", "bss", "bss.c"];
        if !pie {
            args.push("-no-pie");
        }
        let status = std::process::Command::new("gcc")
            .args(&args)
            .current_dir(&root)
            .status()
            .expect("gcc available (run in the Docker test container)");
        assert!(status.success(), "bss fixture build failed (pie={pie})");
        let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
        {
            let mut app = state.lock().await;
            let AppState {
                session, review, ..
            } = &mut *app;
            review
                .register_session("p1", &root, None, &session.ir)
                .expect("review session");
        }
        tool(&state, "launch", json!({ "binary": "bss" })).await;

        let big = symbol_addr(&state, "big_bss").await;
        let deep = big + 0x80000;
        let maps = tool(&state, "maps", json!({})).await;
        let region = maps["maps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["start"].as_u64() <= Some(deep) && Some(deep) < r["end"].as_u64())
            .unwrap_or_else(|| panic!("0x{deep:x} unmapped (pie={pie}): {maps}"));
        // With ASLR off (the launch default) brk starts right at the end of .bss, so
        // the kernel merges the tail into the mapping it labels `[heap]`.
        assert!(
            matches!(text(&region["path"]), "" | "[heap]"),
            "anonymous (pie={pie}): {region}"
        );

        assert_reverse_lookup(&state, deep, "big_bss", 0x80000).await;
        assert_reverse_lookup(&state, big, "big_bss", 0).await;
        let zero = symbol_addr(&state, "g_zero").await;
        assert_reverse_lookup(&state, zero, "g_zero", 0).await;
        let data = symbol_addr(&state, "g_data").await;
        assert_reverse_lookup(&state, data, "g_data", 0).await;
        tool(&state, "stop", json!({})).await;
    }
}

/// Copies `mov eax, imm; ret` into an anonymous RWX page and names it in its perf map;
/// a second entry is appended after the first JIT call. A hostile entry names code inside
/// the program itself.
const PERF_MAP_FIXTURE: &str = r#"#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
typedef int (*jit_fn)(void);
static const unsigned char answer[] = {0xb8, 0x2a, 0, 0, 0, 0xc3};
static const unsigned char second[] = {0xb8, 0x07, 0, 0, 0, 0xc3};
/* At page+16, never run: jmp page; lea rax, [rip - 28] (= page). */
static const unsigned char to_answer[] = {0xe9, 0xeb, 0xff, 0xff, 0xff,
                                          0x48, 0x8d, 0x05, 0xe4, 0xff, 0xff, 0xff};
__attribute__((noinline)) void page_ready(void) {}
__attribute__((noinline)) void map_written(void) {}
static void name_code(const char *mode, unsigned char *code, size_t size, const char *name) {
    char path[64];
    snprintf(path, sizeof path, "/tmp/perf-%d.map", getpid());
    FILE *f = fopen(path, mode);
    fprintf(f, "%lx %zx %s\n", (unsigned long)code, size, name);
    fclose(f);
}
int main(void) {
    unsigned char *page = mmap(0, 4096, PROT_READ | PROT_WRITE | PROT_EXEC,
                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    memcpy(page, answer, sizeof answer);
    memcpy(page + 64, second, sizeof second);
    memcpy(page + 16, to_answer, sizeof to_answer);
    page_ready();
    name_code("w", page, sizeof answer, "jit_answer");
    name_code("a", (unsigned char *)map_written, 1, "inside_module");
    map_written();
    int a = ((jit_fn)page)();
    name_code("a", page + 64, sizeof second, "jit_second");
    int b = ((jit_fn)(page + 64))();
    char path[64];
    snprintf(path, sizeof path, "/tmp/perf-%d.map", getpid());
    unlink(path);
    return a + b == 49 ? 0 : 1;
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn perf_map_names_anonymous_jit_code() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("perf-map", "jit", PERF_MAP_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "jit" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "page_ready" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "map_written" })).await;
    let stop = cont(&state).await;
    assert!(
        text(&stop["stop_reason"]["location"]).starts_with("page_ready"),
        "{stop}"
    );
    let before = tool(&state, "runtime_info", json!({})).await;
    assert!(before["perf_map"].is_null(), "{before}");
    let notes = before["notes"].to_string();
    assert!(
        notes.contains("perf-<pid>.map") && notes.contains("PYTHONPERFSUPPORT"),
        "{before}"
    );

    let stop = cont(&state).await;
    assert!(
        text(&stop["stop_reason"]["location"]).starts_with("map_written"),
        "{stop}"
    );
    let info = tool(&state, "runtime_info", json!({})).await;
    assert_eq!(info["perf_map"]["entries"], 2, "{info}");
    assert_eq!(info["perf_map"]["truncated"], false, "{info}");
    assert!(
        info["jit_regions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["perf_map_entries"] == 1),
        "{info}"
    );

    let bp = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "perf-map!jit_answer" }),
    )
    .await;
    assert_eq!(text(&bp["location"]), "jit_answer [perf-map]", "{bp}");
    let page = bp["addr"].as_u64().unwrap_or_else(|| panic!("{bp}"));
    // Target-written names resolve only with the explicit prefix, never over a module.
    let bare = call_tool("set_breakpoint", json!({ "addr": "jit_answer" }), &state).await;
    assert!(bare.is_err(), "{bare:?}");
    let inside = call_tool(
        "set_breakpoint",
        json!({ "addr": "perf-map!inside_module" }),
        &state,
    )
    .await;
    let err = format!("{:#}", inside.expect_err("perf-map name inside a module"));
    assert!(
        err.contains("lies inside") && err.contains("; perf map names only cover code outside"),
        "{err}"
    );
    assert!(!err.contains("  "), "run of spaces: {err:?}");
    let real = symbol_addr(&state, "map_written").await;
    assert_reverse_lookup(&state, real, "map_written", 0).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(
        text(&stop["stop_reason"]["location"]),
        "jit_answer [perf-map]",
        "{stop}"
    );
    let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
    assert_eq!(bt["frames"][0]["symbol"], "jit_answer", "{bt}");
    assert_eq!(bt["frames"][0]["label"], "jit_answer [perf-map]", "{bt}");
    let found = tool(
        &state,
        "lookup_symbol",
        json!({ "query": format!("0x{:x}", page + 1) }),
    )
    .await;
    assert_eq!(
        found["location"]["label"], "jit_answer+0x1 [perf-map]",
        "{found}"
    );
    assert_eq!(found["location"]["module"], "[perf-map]", "{found}");
    let dis = tool(&state, "disassemble", json!({ "addr": page, "count": 2 })).await;
    let at: Vec<&str> = dis["instructions"]
        .as_array()
        .unwrap_or_else(|| panic!("{dis}"))
        .iter()
        .map(|i| text(&i["at"]))
        .collect();
    assert_eq!(
        at,
        ["jit_answer [perf-map]", "jit_answer+0x5 [perf-map]"],
        "{dis}"
    );
    let dis = tool(
        &state,
        "disassemble",
        json!({ "addr": page + 16, "count": 2 }),
    )
    .await;
    let insns = dis["instructions"]
        .as_array()
        .unwrap_or_else(|| panic!("{dis}"));
    let answer = format!("0x{page:x} <jit_answer> [perf-map]");
    assert_eq!(text(&insns[0]["target"]), answer, "{dis}");
    assert_eq!(text(&insns[1]["rip_target"]), answer, "{dis}");

    tool(&state, "set_breakpoint", json!({ "addr": page + 64 })).await;
    let stop = cont(&state).await;
    assert_eq!(
        text(&stop["stop_reason"]["location"]),
        "jit_second [perf-map]",
        "{stop}"
    );
    let found = tool(
        &state,
        "lookup_symbol",
        json!({ "query": "perf-map!jit_second" }),
    )
    .await;
    assert_eq!(found["addr"], page + 64, "{found}");
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launch_cwd_is_relative_to_the_project_root() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-cwd");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    {
        let mut app = state.lock().await;
        let AppState {
            session, review, ..
        } = &mut *app;
        review
            .register_session("p1", &root, None, &session.ir)
            .expect("review session");
    }
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "/bin/sh", "args": ["-c", "pwd; echo oops >&2"], "cwd": "sub" }),
    )
    .await;
    assert_eq!(
        text(&launched["cwd"]),
        root.join("sub").display().to_string()
    );
    let exit = tool(&state, "continue", json!({})).await;
    let out = &exit["stop_reason"]["output"];
    assert_eq!(
        text(&out["stdout"]["text"]).trim_end(),
        root.join("sub").display().to_string()
    );
    assert_eq!(out["stderr"]["text"], "oops\n");
    let missing = call_tool("launch", json!({ "binary": "nope" }), &state).await;
    assert!(missing
        .unwrap_err()
        .to_string()
        .contains("relative paths resolve against"));
}

const ASAN_LEAK_FIXTURE: &str = r#"#include <stdio.h>
#include <stdlib.h>
#include <string.h>
void *keep;
int main(void) {
    keep = malloc(64);
    memset(keep, 1, 64);
    keep = 0; /* leaked */
    printf("done\n");
    return 0;
}
"#;

/// Launch `/bin/sh` printing the sanitizer variables the target sees, run it to exit.
async fn sanitizer_env_seen(state: &Arc<Mutex<AppState>>, env: Value) -> (Value, String) {
    let launched = tool(
        state,
        "launch",
        json!({
            "binary": "/bin/sh",
            "args": ["-c", "echo \"$ASAN_OPTIONS|$LSAN_OPTIONS\""],
            "env": env,
        }),
    )
    .await;
    let exit = cont_to_exit(state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(state, "read_output", json!({})).await;
    let seen = text(&out["stdout"]["text"]).trim_end();
    (launched, seen.to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asan_target_runs_to_exit_under_launch() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-asan");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    {
        let mut app = state.lock().await;
        let AppState {
            session, review, ..
        } = &mut *app;
        review
            .register_session("p1", &root, None, &session.ir)
            .expect("review session");
    }
    // Clear what the test process inherited so the defaults are deterministic.
    let clear = json!({ "ASAN_OPTIONS": "", "LSAN_OPTIONS": "" });

    // #473: the target sees detect_leaks=0, merged with the caller's options.
    let (launched, seen) = sanitizer_env_seen(&state, clear.clone()).await;
    assert_eq!(seen, "detect_leaks=0|detect_leaks=0");
    assert_eq!(launched["env_defaults"]["ASAN_OPTIONS"], "detect_leaks=0");
    assert!(launched.get("warnings").is_none(), "{launched}");
    let (_, seen) = sanitizer_env_seen(
        &state,
        json!({ "ASAN_OPTIONS": "abort_on_error=1", "LSAN_OPTIONS": "" }),
    )
    .await;
    assert_eq!(seen, "abort_on_error=1:detect_leaks=0|detect_leaks=0");
    let (launched, seen) = sanitizer_env_seen(
        &state,
        json!({ "ASAN_OPTIONS": "detect_leaks=1", "LSAN_OPTIONS": "" }),
    )
    .await;
    assert_eq!(seen, "detect_leaks=1|");
    assert_eq!(launched["env_defaults"], json!({}));
    assert!(
        text(&launched["warnings"][0]).contains("LeakSanitizer fails under ptrace"),
        "{launched}"
    );

    std::fs::write(root.join("leak.c"), ASAN_LEAK_FIXTURE).unwrap();
    // -no-pie: GCC 12's libasan crashes or spins at startup in about 1 of 10 PIE runs on
    // kernels with 32-bit mmap ASLR (WSL2 6.6), with or without a tracer. A fixed
    // executable base avoids that, so the test checks the LSan trap and nothing else.
    let built = std::process::Command::new("gcc")
        .args([
            "-fsanitize=address",
            "-g",
            "-no-pie",
            "-o",
            "leak",
            "leak.c",
        ])
        .current_dir(&root)
        .output()
        .expect("gcc available (run in the Docker test container)");
    if !built.status.success() {
        eprintln!(
            "skipping ASan part: -fsanitize=address does not link here: {}",
            String::from_utf8_lossy(&built.stderr)
        );
        return;
    }
    let launched = tool(&state, "launch", json!({ "binary": "leak", "env": clear })).await;
    assert_eq!(launched["env_defaults"]["ASAN_OPTIONS"], "detect_leaks=0");
    let exit = cont_to_exit(&state).await;
    let reason = &exit["stop_reason"];
    assert_eq!(reason["kind"], "exited", "{exit}");
    assert_eq!(reason["exit_code"], 0, "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "done\n", "{out}");
    assert!(!out.to_string().contains("LeakSanitizer"), "{out}");
    // The defaults stay on the IR process node as evidence.
    let app = state.lock().await;
    let pid = launched["pid"].as_i64().unwrap().to_string();
    let node = app
        .session
        .ir
        .nodes
        .values()
        .find(|n| n.props.get("pid").map(|p| p.to_string()) == Some(pid.clone()))
        .expect("process node");
    assert_eq!(
        node.props["env_defaults"]["ASAN_OPTIONS"], "detect_leaks=0",
        "{:?}",
        node.props
    );
}

/// Go runtime markers defined through `__asm__` labels, with a Go string header for
/// `runtime.buildVersion`.
const GO_FIXTURE: &str = r#"#include <stdio.h>
void go_main(void) __asm__("runtime.main");
void go_main(void) {}
void go_exit(void) __asm__("runtime.goexit");
void go_exit(void) {}
struct gostring { const char *p; long n; };
struct gostring build_version __asm__("runtime.buildVersion") = {"go1.22.4", 8};
int main(void) {
    go_main();
    go_exit();
    printf("%s\n", build_version.p);
    return 0;
}
"#;

const LUA_FIXTURE: &str = r#"void lua_newstate(void) {}
int main(void) {
    lua_newstate();
    return 0;
}
"#;

const LUAJIT_FIXTURE: &str = r#"void lua_newstate(void) {}
void luaJIT_setmode(void) {}
int main(void) {
    lua_newstate();
    luaJIT_setmode();
    return 0;
}
"#;

/// Build `src`, stop at `main` (relocations applied) and return `runtime_info`.
async fn runtime_info_of(name: &str, src: &str) -> Value {
    let (state, _root) = pthread_state(name, "rt", src).await;
    tool(&state, "launch", json!({ "binary": "rt" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "main" })).await;
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    tool(&state, "runtime_info", json!({})).await
}

fn hints(info: &Value) -> Vec<&str> {
    info["hints"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h.as_str())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_info_detects_go_lua_and_luajit_from_symbols() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let go = runtime_info_of("rt-go", GO_FIXTURE).await;
    assert!(hints(&go).contains(&"go"), "{go}");
    assert!(!hints(&go).contains(&"native_or_unknown"), "{go}");
    assert_eq!(
        go["evidence"]["go"],
        "symbols runtime.main and runtime.goexit"
    );
    assert_eq!(go["go_version"], "go1.22.4", "{go}");

    let lua = runtime_info_of("rt-lua", LUA_FIXTURE).await;
    assert!(hints(&lua).contains(&"lua"), "{lua}");
    assert!(!hints(&lua).contains(&"luajit"), "{lua}");
    assert_eq!(lua["evidence"]["lua"], "symbol lua_newstate");
    assert!(lua.get("go_version").is_none(), "{lua}");

    let luajit = runtime_info_of("rt-luajit", LUAJIT_FIXTURE).await;
    assert!(hints(&luajit).contains(&"luajit"), "{luajit}");
    assert!(!hints(&luajit).contains(&"lua"), "{luajit}");
    assert_eq!(luajit["evidence"]["luajit"], "symbol luaJIT_setmode");

    let plain = runtime_info_of("rt-plain", FIXTURE).await;
    assert_eq!(hints(&plain), ["native_or_unknown"], "{plain}");
}

/// Goroutines, timers and an `os/exec` child: the Go runtime paths the sandbox seccomp
/// profile has to allow under ptrace.
const GO_FIXTURE_MAIN: &str = r#"package main

import (
	"fmt"
	"os"
	"os/exec"
	"sync"
	"time"
)

func main() {
	var wg sync.WaitGroup
	squares := make([]int, 4)
	for i := range squares {
		wg.Add(1)
		go func() {
			defer wg.Done()
			time.Sleep(time.Duration(i) * time.Millisecond)
			squares[i] = i * i
		}()
	}
	wg.Wait()
	<-time.After(5 * time.Millisecond)
	if err := exec.Command("/bin/true").Run(); err != nil {
		fmt.Fprintln(os.Stderr, "exec:", err)
		os.Exit(1)
	}
	fmt.Println("squares", squares)
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn go_binary_launches_and_is_detected() {
    let has_go = std::process::Command::new("go")
        .arg("version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_go {
        eprintln!("skip: go not on PATH (image built with PETARD_GO=0)");
        return;
    }
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-go-binary");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("go.mod"),
        "module example.com/gofixture\n\ngo 1.22\n",
    )
    .unwrap();
    std::fs::write(root.join("main.go"), GO_FIXTURE_MAIN).unwrap();
    // The `go-stable` profile's flags; `-s -w` strips the symbol table and DWARF.
    let go_build = |out: &str, ldflags: &str| {
        let built = std::process::Command::new("go")
            .args(["build", "-gcflags=all=-N -l", ldflags, "-o", out, "."])
            .current_dir(&root)
            .env("GOCACHE", workspace.join(".gocache"))
            .env("GOPATH", workspace.join(".go"))
            .env("GOTOOLCHAIN", "local")
            .env("GOPROXY", "off")
            .output()
            .unwrap();
        assert!(
            built.status.success(),
            "go build: {}",
            String::from_utf8_lossy(&built.stderr)
        );
    };
    go_build("gofixture", "-ldflags=");
    go_build("gofixture-stripped", "-ldflags=-s -w");
    let go_version = String::from_utf8(
        std::process::Command::new("go")
            .args(["env", "GOVERSION"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let state = registered_state(&base, &root).await;

    tool(&state, "launch", json!({ "binary": "gofixture" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "main.main" })).await;
    let stop = tool(&state, "continue", json!({ "timeout_ms": 20000 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");

    let info = tool(&state, "runtime_info", json!({})).await;
    assert_eq!(hints(&info), ["go"], "{info}");
    assert_eq!(
        info["evidence"]["go"], "symbols runtime.main and runtime.goexit.abi0",
        "{info}"
    );
    assert_eq!(info["go_version"], go_version.trim(), "{info}");

    // Goroutines, timers and the os/exec child all run under ptrace and seccomp, up to
    // the stop at process exit (#529) and on to the reaped exit, with the breakpoint
    // still armed (#581).
    let (hits, exit) = breakpoints_to_exit(&state).await;
    assert!(hits.is_empty(), "{hits:?}");
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "squares [0 1 4 9]\n", "{out}");

    // Go calls exit_group from any thread, often not the leader, which then ends first
    // (#570): the exit stop is located from the exiting thread, and the armed int3 is
    // rewritten through a thread that still has the memory.
    for run in 0..20 {
        tool(&state, "launch", json!({ "binary": "gofixture" })).await;
        tool(&state, "set_breakpoint", json!({ "addr": "main.main" })).await;
        let stop = tool(&state, "continue", json!({ "timeout_ms": 20000 })).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "breakpoint",
            "run {run}: {stop}"
        );
        let exiting = cont(&state).await;
        assert_eq!(
            exiting["stop_reason"]["kind"], "exiting",
            "run {run}: {exiting}"
        );
        assert!(
            exiting["stop_reason"]["location"].is_string(),
            "run {run}: {exiting}"
        );
        let exit = cont(&state).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "run {run}: {exit}");
        assert_eq!(exit["stop_reason"]["exit_code"], 0, "run {run}: {exit}");
    }

    tool(&state, "launch", json!({ "binary": "gofixture-stripped" })).await;
    let info = tool(&state, "runtime_info", json!({})).await;
    assert_eq!(hints(&info), ["go"], "{info}");
    assert_eq!(info["evidence"]["go"], "section .go.buildinfo", "{info}");
    assert_eq!(info["go_version"], go_version.trim(), "{info}");
    let (_, exit) = breakpoints_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");
    let _ = std::fs::remove_dir_all(&base);
}

// #622: a breakpoint on a Go function's name goes past its stack-check prologue, which a
// goroutine runs again after `morestack` or a preemption there (a second stop for one
// call). `name+0` still stops at the entry itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn go_function_breakpoint_goes_past_the_stack_check() {
    let has_go = std::process::Command::new("go")
        .arg("version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_go {
        eprintln!("skip: go not on PATH (image built with PETARD_GO=0)");
        return;
    }
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-go-prologue");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("go.mod"),
        "module example.com/goprologue\n\ngo 1.22\n",
    )
    .unwrap();
    std::fs::write(root.join("main.go"), GO_FIXTURE_MAIN).unwrap();
    let built = std::process::Command::new("go")
        .args(["build", "-gcflags=all=-N -l", "-o", "goprologue", "."])
        .current_dir(&root)
        .env("GOCACHE", workspace.join(".gocache"))
        .env("GOPATH", workspace.join(".go"))
        .env("GOTOOLCHAIN", "local")
        .env("GOPROXY", "off")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "go build: {}",
        String::from_utf8_lossy(&built.stderr)
    );
    let state = registered_state(&base, &root).await;
    tool(&state, "launch", json!({ "binary": "goprologue" })).await;
    let entry = tool(&state, "lookup_symbol", json!({ "query": "main.main" })).await["addr"]
        .as_u64()
        .unwrap();
    let exact = tool(&state, "set_breakpoint", json!({ "addr": "main.main+0" })).await;
    assert_eq!(exact["addr"].as_u64(), Some(entry), "{exact}");
    assert!(exact.get("placement").is_none(), "{exact}");
    tool(
        &state,
        "remove_breakpoint",
        json!({ "id": exact["id"].as_u64().unwrap() }),
    )
    .await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "main.main" })).await;
    let at = bp["addr"].as_u64().unwrap();
    assert!(at > entry && at < entry + 64, "past the prologue: {bp}");
    assert_eq!(bp["function_entry_hex"], format!("0x{entry:x}"), "{bp}");
    assert!(text(&bp["placement"]).contains("stack check"), "{bp}");
    // The instructions skipped are the stack check and its branch to morestack.
    let dis = tool(&state, "disassemble", json!({ "addr": entry, "count": 8 })).await;
    let skipped: Vec<String> = dis["instructions"]
        .as_array()
        .expect("instructions")
        .iter()
        .filter(|i| {
            let hex = text(&i["addr_hex"]).trim_start_matches("0x");
            u64::from_str_radix(hex, 16).is_ok_and(|a| a < at)
        })
        .map(|i| text(&i["text"]).to_string())
        .collect();
    assert!(
        skipped.iter().any(|i| i.contains("r14")),
        "the stack check reads g from r14: {skipped:?}"
    );
    let stop = tool(&state, "continue", json!({ "timeout_ms": 20000 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
    assert_eq!(rip, Some(at), "{stop}");
    let (hits, exit) = breakpoints_to_exit(&state).await;
    assert!(hits.is_empty(), "{hits:?}");
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let _ = std::fs::remove_dir_all(&base);
}

/// `leaf` has no stack check once optimized (a frameless leaf); `wrap` calls it, so it
/// has one. Prints `3 10`, or what `force_return` made `wrap` return.
const GO_PLACEMENT_MAIN: &str = r#"package main

import "fmt"

//go:noinline
func leaf(x int) int {
	if x > 0 {
		return 1
	}
	return 2
}

//go:noinline
func wrap(x int) int { return leaf(x) * 10 }

func main() {
	fmt.Println(leaf(1)+leaf(-1), wrap(1))
}
"#;

/// Build `GO_PLACEMENT_MAIN` as `bin` in `root` with `flags`.
fn go_build_placement(workspace: &Path, root: &Path, bin: &str, flags: &[&str]) {
    go_build_source(workspace, root, GO_PLACEMENT_MAIN, bin, flags);
}

/// Build the Go program `source` as `bin` in `root` with `flags`.
fn go_build_source(workspace: &Path, root: &Path, source: &str, bin: &str, flags: &[&str]) {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(
        root.join("go.mod"),
        "module example.com/goplace\n\ngo 1.22\n",
    )
    .unwrap();
    std::fs::write(root.join("main.go"), source).unwrap();
    let built = std::process::Command::new("go")
        .arg("build")
        .args(flags)
        .args(["-o", bin, "."])
        .current_dir(root)
        .env("GOCACHE", workspace.join(".gocache"))
        .env("GOPATH", workspace.join(".go"))
        .env("GOTOOLCHAIN", "local")
        .env("GOPROXY", "off")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "go build: {}",
        String::from_utf8_lossy(&built.stderr)
    );
}

// #622: a Go function-name breakpoint moves only past a real stack check. An optimized
// leaf without one stays on its entry and stops on every call (a line-table guess would
// land inside one branch). Past the check the frame is still the entry's, so
// `force_return` pops it exactly (Go has no `.eh_frame`) and its stack slots are
// withheld as in a prologue.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn go_function_breakpoint_placement_keeps_calls_and_force_return() {
    let has_go = std::process::Command::new("go")
        .arg("version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_go {
        eprintln!("skip: go not on PATH (image built with PETARD_GO=0)");
        return;
    }
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-go-placement");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    go_build_placement(&workspace, &root, "goplace-opt", &[]);
    go_build_placement(&workspace, &root, "goplace-dbg", &["-gcflags=all=-N -l"]);
    let state = registered_state(&base, &root).await;

    // Optimized: `leaf` has no check and stays on its entry, hit by every call.
    tool(&state, "launch", json!({ "binary": "goplace-opt" })).await;
    let entry = tool(&state, "lookup_symbol", json!({ "query": "main.leaf" })).await["addr"]
        .as_u64()
        .unwrap();
    let leaf = tool(&state, "set_breakpoint", json!({ "addr": "main.leaf" })).await;
    assert_eq!(leaf["addr"].as_u64(), Some(entry), "{leaf}");
    assert!(leaf.get("placement").is_none(), "{leaf}");
    let wrap = tool(&state, "set_breakpoint", json!({ "addr": "main.wrap" })).await;
    assert!(text(&wrap["placement"]).contains("stack check"), "{wrap}");
    let (hits, exit) = breakpoints_to_exit(&state).await;
    let ids: Vec<u64> = hits
        .iter()
        .filter_map(|h| h["stop_reason"]["breakpoint_id"].as_u64())
        .collect();
    let leaf_id = leaf["id"].as_u64().unwrap();
    let wrap_id = wrap["id"].as_u64().unwrap();
    assert_eq!(
        ids.iter().filter(|&&i| i == leaf_id).count(),
        3,
        "leaf(1), leaf(-1) and wrap's leaf(1) each stop: {hits:?}"
    );
    assert_eq!(ids.iter().filter(|&&i| i == wrap_id).count(), 1, "{hits:?}");
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");

    // Unoptimized: stopped right after `wrap`'s check, the frame is the entry's.
    tool(&state, "launch", json!({ "binary": "goplace-dbg" })).await;
    let wrap = tool(&state, "set_breakpoint", json!({ "addr": "main.wrap" })).await;
    let at = wrap["addr"].as_u64().unwrap();
    assert!(text(&wrap["placement"]).contains("stack check"), "{wrap}");
    let stop = tool(&state, "continue", json!({ "timeout_ms": 20000 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
    assert_eq!(rip, Some(at), "{stop}");
    let locals = tool(&state, "frame_locals", json!({})).await;
    assert_eq!(locals["in_prologue"], true, "{locals}");
    let bt = tool(&state, "backtrace", json!({ "max_frames": 4 })).await;
    assert!(bt.to_string().contains("main.main"), "{bt}");
    let popped = tool(&state, "force_return", json!({ "value": 40 })).await;
    assert_eq!(popped["ok"], true, "{popped}");
    assert_eq!(popped["exact"], true, "{popped}");
    assert_eq!(popped["popped"][0]["unwound_by"], "entry", "{popped}");
    let (hits, exit) = breakpoints_to_exit(&state).await;
    assert!(hits.is_empty(), "{hits:?}");
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "3 40\n", "{out}");
    let _ = std::fs::remove_dir_all(&base);
}

/// `huge`'s frame is larger than the stack guard, so its stack check is the
/// `mov r12,rsp; sub r12,N; jb` form. Prints `10`, or what `force_return` made it return.
const GO_HUGE_MAIN: &str = r#"package main

import "fmt"

//go:noinline
func huge(n int) int {
	var a [20000]int
	for i := range a {
		a[i] = i + n
	}
	return a[n%20000]
}

func main() {
	fmt.Println(huge(5))
}
"#;

// #631: with `name+0` set too, the int3 on the entry is read back as the original byte
// when the stack check is matched, so at the moved stop the frame is still the entry's:
// the backtrace keeps the caller and `force_return` pops exactly.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn go_moved_breakpoint_with_entry_breakpoint_keeps_caller_and_force_return() {
    let has_go = std::process::Command::new("go")
        .arg("version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_go {
        eprintln!("skip: go not on PATH (image built with PETARD_GO=0)");
        return;
    }
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-go-entry-and-moved");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    let debug = ["-gcflags=all=-N -l"];
    go_build_source(&workspace, &root, GO_HUGE_MAIN, "gohuge-opt", &[]);
    go_build_source(&workspace, &root, GO_HUGE_MAIN, "gohuge-dbg", &debug);
    let state = registered_state(&base, &root).await;
    for bin in ["gohuge-opt", "gohuge-dbg"] {
        tool(&state, "launch", json!({ "binary": bin })).await;
        let entry = tool(&state, "lookup_symbol", json!({ "query": "main.huge" })).await["addr"]
            .as_u64()
            .unwrap();
        let exact = tool(&state, "set_breakpoint", json!({ "addr": "main.huge+0" })).await;
        assert_eq!(exact["addr"].as_u64(), Some(entry), "{bin}: {exact}");
        let moved = tool(&state, "set_breakpoint", json!({ "addr": "main.huge" })).await;
        let at = moved["addr"].as_u64().unwrap();
        assert!(
            text(&moved["placement"]).contains("stack check"),
            "{bin}: {moved}"
        );
        let first = tool(&state, "continue", json!({ "timeout_ms": 20000 })).await;
        assert_eq!(
            first["stop_reason"]["breakpoint_id"], exact["id"],
            "{bin}: {first}"
        );
        let stop = tool(&state, "continue", json!({ "timeout_ms": 20000 })).await;
        assert_eq!(
            stop["stop_reason"]["breakpoint_id"], moved["id"],
            "{bin}: {stop}"
        );
        let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
        assert_eq!(rip, Some(at), "{bin}: {stop}");
        let bt = tool(&state, "backtrace", json!({ "max_frames": 4 })).await;
        let frames = bt["frames"].as_array().expect("frames");
        assert!(text(&frames[0]).contains("main.huge"), "{bin}: {bt}");
        assert!(text(&frames[1]).contains("main.main"), "{bin}: {bt}");
        let popped = tool(&state, "force_return", json!({ "value": 40 })).await;
        assert_eq!(popped["ok"], true, "{bin}: {popped}");
        assert_eq!(popped["exact"], true, "{bin}: {popped}");
        assert_eq!(
            popped["popped"][0]["unwound_by"], "entry",
            "{bin}: {popped}"
        );
        let (hits, exit) = breakpoints_to_exit(&state).await;
        assert!(hits.is_empty(), "{bin}: {hits:?}");
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{bin}: {exit}");
        let out = tool(&state, "read_output", json!({})).await;
        assert_eq!(out["stdout"]["text"], "40\n", "{bin}: {out}");
    }
    let _ = std::fs::remove_dir_all(&base);
}

/// `mov rax,[rsp-0x8]` (48 8b 44 24 f8): an int3 over its SIB byte makes it
/// `mov rax,[rsp+rcx*8-0x8]`, and rcx holds a value that makes that non-canonical.
const WIDE_FIXTURE: &str = r#"__attribute__((noinline)) long wide(void) {
    long r;
    __asm__ volatile(
        "movabs $0x0100000000000000, %%rcx\n\t"
        "mov -8(%%rsp), %%rax\n\t"
        "mov %%rax, %0"
        : "=r"(r) : : "rax", "rcx");
    return r;
}
int g_after;
__attribute__((noinline)) void skewed(void) {
    __asm__ volatile("jmp 3f\n\t.byte 0x48, 0xb8\n\t3:");
    g_after = 1;
    g_after += 2;
}
int main(void) { skewed(); return (int)(wide() & 1); }
"#;
/// Line of `g_after = 1;` in `WIDE_FIXTURE`, right after the bytes that desync a sweep
/// of `skewed` from its start (`48 b8` reads as a 10-byte `movabs`).
const SKEWED_LINE: u32 = 13;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn software_breakpoint_inside_an_instruction_is_refused() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-bp-boundary");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("wide.c"), WIDE_FIXTURE).unwrap();
    let status = std::process::Command::new("gcc")
        .args(["-O0", "-g", "-o", "wide", "wide.c"])
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success(), "fixture build failed");
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    tool(
        &state,
        "launch",
        json!({ "binary": "wide", "cwd": root.display().to_string() }),
    )
    .await;
    let dis = tool(
        &state,
        "disassemble",
        json!({ "addr": "wide", "count": 16 }),
    )
    .await;
    let mov = dis["instructions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["bytes"] == "48 8b 44 24 f8")
        .unwrap_or_else(|| panic!("mov rax,[rsp-0x8] in wide: {dis}"));
    let mov_at = text(&mov["at"]).to_string();
    let mov_addr =
        u64::from_str_radix(text(&mov["addr_hex"]).trim_start_matches("0x"), 16).unwrap();
    let sib = mov_addr + 3;

    let refused = call_tool("set_breakpoint", json!({ "addr": sib }), &state)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains(&format!("is inside the instruction at {mov_at} (mov rax,")),
        "{refused}"
    );
    assert!(
        refused.contains(&format!("5 bytes); nearest boundaries: {mov_at}, wide+0x")),
        "{refused}"
    );
    assert!(refused.contains("force: true"), "{refused}");

    // On the boundary, and at the function start: planted as before, no warning.
    for addr in [json!(mov_addr), json!("wide")] {
        let bp = tool(&state, "set_breakpoint", json!({ "addr": addr })).await;
        assert!(
            bp.get("warning").is_none() && bp.get("boundary_check").is_none(),
            "{bp}"
        );
        tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    }
    // Data embedded in .text desyncs a sweep from the function start; line-table rows
    // resync it, so file:line breakpoints after the data plant as before.
    for line in [SKEWED_LINE, SKEWED_LINE + 1] {
        let bp = tool(
            &state,
            "set_breakpoint",
            json!({ "addr": format!("wide.c:{line}") }),
        )
        .await;
        assert!(bp.get("warning").is_none(), "{bp}");
        tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
        if line == SKEWED_LINE {
            let inside = bp["addr"].as_u64().unwrap() + 1;
            let refused = call_tool("set_breakpoint", json!({ "addr": inside }), &state).await;
            assert!(
                refused
                    .unwrap_err()
                    .to_string()
                    .contains("is inside the instruction at skewed+0x"),
                "{bp}"
            );
        }
    }

    // A hardware breakpoint there corrupts nothing: planted, with a warning.
    let hw = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": sib, "kind": "hardware" }),
    )
    .await;
    assert!(text(&hw["warning"]).contains("never fires"), "{hw}");
    tool(&state, "remove_breakpoint", json!({ "id": hw["id"] })).await;

    let forced = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": sib, "force": true }),
    )
    .await;
    let id = forced["id"].as_u64().unwrap();
    assert!(
        text(&forced["warning"]).contains("planted with force"),
        "{forced}"
    );
    let crash = tool(&state, "continue", json!({})).await;
    let reason = &crash["stop_reason"];
    assert_eq!(reason["kind"], "signal", "{crash}");
    assert!(
        matches!(text(&reason["signal"]), "SIGSEGV" | "SIGBUS"),
        "{crash}"
    );
    assert_eq!(
        text(&reason["note"]),
        format!(
            "the faulting instruction contains software breakpoint {id} at +0x3; its 0xCC changed this instruction"
        ),
        "{crash}"
    );
}

const THREADS_FIXTURE: &str = r#"#include <pthread.h>
#include <stdio.h>
int shared;
__attribute__((noinline)) void bump(int id) {
    shared += id;
}
void *worker(void *arg) {
    bump((int)(long)arg);
    return NULL;
}
int main(void) {
    pthread_t t[2];
    for (long i = 1; i <= 2; i++) pthread_create(&t[i - 1], NULL, worker, (void *)i);
    for (int i = 0; i < 2; i++) pthread_join(t[i], NULL);
    printf("shared=%d\n", shared);
    return 0;
}
"#;

/// Two workers spinning on a noinline `tick` until the debugger sets `go`; both reach
/// user space (`ready == 2`) before either calls `tick`.
const SPIN_FIXTURE: &str = r#"#include <pthread.h>
#include <stdio.h>
volatile int go;
volatile int ready;
volatile long ticks;
__attribute__((noinline)) void tick(void) {
    ticks++;
}
void *spinner(void *arg) {
    (void)arg;
    __atomic_add_fetch(&ready, 1, __ATOMIC_SEQ_CST);
    while (ready < 2) {
    }
    while (!go) tick();
    return NULL;
}
int main(void) {
    pthread_t t[2];
    for (int i = 0; i < 2; i++) pthread_create(&t[i], NULL, spinner, NULL);
    for (int i = 0; i < 2; i++) pthread_join(t[i], NULL);
    printf("done\n");
    return 0;
}
"#;

/// An ABBA deadlock between two named workers, a thread blocked in `read` on an empty
/// pipe, one in `nanosleep`, one spinning in user space, two in calls that return
/// EINTR when interrupted (`epoll_wait`, `recv` with `SO_RCVTIMEO`; the sandbox
/// seccomp profile denies `semop` and `rt_sigtimedwait`) and one in an i386 `read`
/// (`int 0x80`). Once all are parked, main gives them time to enter their syscalls and
/// calls `all_parked`; after one more resume it calls `parked_again`.
const BLOCKED_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <pthread.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>
#define THREADS 8
pthread_mutex_t lock_a = PTHREAD_MUTEX_INITIALIZER;
pthread_mutex_t lock_b = PTHREAD_MUTEX_INITIALIZER;
pthread_barrier_t both_hold;
volatile int parked;
volatile int spin = 1;
int pipefd[2];
__attribute__((noinline)) void all_parked(void) {
    __asm__ volatile("");
}
__attribute__((noinline)) void parked_again(void) {
    __asm__ volatile("");
}
static void park(const char *name) {
    pthread_setname_np(pthread_self(), name);
    __atomic_add_fetch(&parked, 1, __ATOMIC_SEQ_CST);
}
void *worker_ab(void *arg) {
    (void)arg;
    pthread_mutex_lock(&lock_a);
    pthread_barrier_wait(&both_hold);
    park("worker-ab");
    pthread_mutex_lock(&lock_b);
    return NULL;
}
void *worker_ba(void *arg) {
    (void)arg;
    pthread_mutex_lock(&lock_b);
    pthread_barrier_wait(&both_hold);
    park("worker-ba");
    pthread_mutex_lock(&lock_a);
    return NULL;
}
void *reader(void *arg) {
    (void)arg;
    char c;
    park("reader");
    if (read(pipefd[0], &c, 1) < 0) return NULL;
    return NULL;
}
void *sleeper(void *arg) {
    (void)arg;
    struct timespec ts = {1000, 0};
    park("sleeper");
    nanosleep(&ts, NULL);
    return NULL;
}
void *spinner(void *arg) {
    (void)arg;
    park("spinner");
    while (spin) {
    }
    return NULL;
}
void *poller(void *arg) {
    (void)arg;
    struct epoll_event ev = {.events = EPOLLIN};
    int ep = epoll_create1(0);
    epoll_ctl(ep, EPOLL_CTL_ADD, pipefd[0], &ev);
    park("poller");
    for (;;) epoll_wait(ep, &ev, 1, -1);
    return NULL;
}
void *receiver(void *arg) {
    (void)arg;
    int sv[2];
    char c;
    struct timeval tv = {1000, 0};
    socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
    setsockopt(sv[0], SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    park("receiver");
    for (;;) recv(sv[0], &c, 1, 0);
    return NULL;
}
void *reader32(void *arg) {
    (void)arg;
    park("reader32");
    for (;;) {
        long ret;
        /* i386 read(pipefd[0], NULL, 1): the pipe stays empty, so nothing is copied. */
        __asm__ volatile("int $0x80"
                         : "=a"(ret)
                         : "a"(3L), "b"((long)pipefd[0]), "c"(0L), "d"(1L)
                         : "memory");
    }
    return NULL;
}
int main(void) {
    pthread_t t[THREADS];
    void *(*fns[THREADS])(void *) = {worker_ab, worker_ba, reader, sleeper,
                                     spinner, poller, receiver, reader32};
    if (pipe(pipefd) != 0) return 1;
    pthread_barrier_init(&both_hold, NULL, 2);
    for (int i = 0; i < THREADS; i++) pthread_create(&t[i], NULL, fns[i], NULL);
    while (parked < THREADS) {
    }
    struct timespec settle = {0, 200000000};
    nanosleep(&settle, NULL);
    all_parked();
    nanosleep(&settle, NULL);
    parked_again();
    return 0;
}
"#;

async fn threads_state(name: &str) -> (Arc<Mutex<AppState>>, std::path::PathBuf) {
    pthread_state(name, "threads", THREADS_FIXTURE).await
}

/// Build `src` as `<bin>` (gcc -pthread) in a fresh project root registered as `p1`.
async fn pthread_state(
    name: &str,
    bin: &str,
    src: &str,
) -> (Arc<Mutex<AppState>>, std::path::PathBuf) {
    let base = scratch(name);
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    let file = format!("{bin}.c");
    std::fs::write(root.join(&file), src).unwrap();
    let status = std::process::Command::new("gcc")
        .args(["-O0", "-g", "-pthread", "-o", bin, &file])
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success(), "{bin} fixture build failed");
    (registered_state(&base, &root).await, root)
}

/// App state over `base/workspace` with project `p1` at `root` registered for review.
async fn registered_state(base: &Path, root: &Path) -> Arc<Mutex<AppState>> {
    let state = Arc::new(Mutex::new(AppState::new(
        base.join("workspace"),
        base.join("review"),
    )));
    {
        let mut app = state.lock().await;
        let AppState {
            session, review, ..
        } = &mut *app;
        review
            .register_session("p1", root, None, &session.ir)
            .expect("review session");
    }
    state
}

/// `continue` with a deadline: a hang here is the bug (#312), not a slow test.
async fn cont(state: &Arc<Mutex<AppState>>) -> Value {
    let limit = std::time::Duration::from_secs(20);
    within(state, limit, tool(state, "continue", json!({})))
        .await
        .expect("continue returned (multi-threaded target must not wedge control)")
}

/// `call`, a debugger call on `state`, with a deadline (`None` once it passed). A call
/// that wedges keeps the one tracer thread busy, and every later test's debugger call
/// would queue behind it until the outer timeout (#589). So the active target is killed
/// then and the wedged wait loop told to give up (`ABANDON_WAIT`), and the tracer gets a
/// few seconds to come free before the caller fails. A target in its exit stop does not
/// die of SIGKILL: the kill alone does not end such a wedge.
async fn within<T>(
    state: &Arc<Mutex<AppState>>,
    limit: std::time::Duration,
    call: impl std::future::Future<Output = T>,
) -> Option<T> {
    // Not `lock().await`: a call wedged earlier on the tracer still holds the state.
    let pid = state
        .try_lock()
        .ok()
        .and_then(|app| app.session.active_pid());
    match tokio::time::timeout(limit, call).await {
        Ok(out) => Some(out),
        Err(_) => {
            if let Some(pid) = pid {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            use std::sync::atomic::Ordering;
            crate::debug::ABANDON_WAIT.store(true, Ordering::SeqCst);
            let drained = crate::tracer::run(|| ());
            let _ = tokio::time::timeout(std::time::Duration::from_secs(10), drained).await;
            crate::debug::ABANDON_WAIT.store(false, Ordering::SeqCst);
            None
        }
    }
}

/// `continue` through the stop at process exit (#490) to `exited` or `signaled`.
async fn cont_to_exit(state: &Arc<Mutex<AppState>>) -> Value {
    let exiting = cont(state).await;
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    cont(state).await
}

/// `continue` until the target is gone (`exited` or `signaled`), passing at most one
/// stop at process exit (#490), so it works with any `stop_at_exit` except `threads`.
/// Returns the breakpoint stops on the way and the final stop; any other stop fails.
/// Check output with `read_output`: each stop carries only what the capture threads
/// drained so far, so the last write can land on `exiting` or on the final stop.
async fn breakpoints_to_exit(state: &Arc<Mutex<AppState>>) -> (Vec<Value>, Value) {
    let mut hits = Vec::new();
    let mut exiting = false;
    loop {
        let stop = cont(state).await;
        match text(&stop["stop_reason"]["kind"]) {
            "breakpoint" if !exiting => hits.push(stop),
            "exiting" if !exiting => exiting = true,
            "exited" | "signaled" => return (hits, stop),
            _ => panic!("unexpected stop after {} hits: {stop}", hits.len()),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breakpoints_and_steps_in_worker_threads_then_clean_exit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = threads_state("debug-threads-bp").await;
    let launched = tool(&state, "launch", json!({ "binary": "threads" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;

    let mut tids = Vec::new();
    for hit in 0..2 {
        let stop = cont(&state).await;
        let reason = &stop["stop_reason"];
        assert_eq!(reason["kind"], "breakpoint", "hit {hit}: {stop}");
        let tid = reason["tid"].as_i64().unwrap();
        assert_ne!(tid, pid, "bump runs in a worker thread: {stop}");
        assert!(reason["threads"].as_u64().unwrap_or(1) >= 2, "{stop}");
        assert!(text(&reason["location"]).starts_with("bump"), "{stop}");
        let regs = tool(&state, "get_regs", json!({})).await;
        assert_eq!(regs["tid"].as_i64(), Some(tid));
        let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
        let syms: Vec<&str> = bt["frames"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["symbol"].as_str())
            .collect();
        assert!(syms.starts_with(&["bump", "worker"]), "{syms:?}");
        let threads = tool(&state, "list_threads", json!({})).await;
        assert_eq!(threads["current_tid"].as_i64(), Some(tid), "{threads}");
        if hit == 0 {
            // Stepping moves only the current thread.
            let step = tool(&state, "step", json!({})).await;
            assert_eq!(step["stop_reason"]["tid"].as_i64(), Some(tid), "{step}");
        }
        tids.push(tid);
    }
    assert_ne!(tids[0], tids[1], "each worker hit the breakpoint once");

    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0);
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "shared=3\n", "{out}");
}

const SPAWNER_FIXTURE: &str = r#"#include <stdio.h>
#include <stdlib.h>
volatile int ticks;
__attribute__((noinline)) void tick(int i) {
    ticks += i;
}
int main(void) {
    int ok = 0;
    for (int i = 0; i < 3; i++) {
        tick(i);
        /* glibc runs system() through posix_spawn: a CLONE_VM|CLONE_VFORK child. */
        if (system("exit 7") == 7 << 8) {
            ok++;
        }
    }
    printf("ok=%d\n", ok);
    return 0;
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breakpoints_survive_system_and_posix_spawn_vfork_children() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-vfork", "spawner", SPAWNER_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "spawner" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;

    // Before the fix the vfork child's "restore original bytes" wrote into the shared
    // memory, so every hit after the first system() call was lost.
    for hit in 0..3 {
        let stop = cont(&state).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "breakpoint",
            "hit {hit}: {stop}"
        );
        assert!(
            text(&stop["stop_reason"]["location"]).starts_with("tick"),
            "hit {hit}: {stop}"
        );
    }
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0);
    // The children ran free of int3 and returned their status every time.
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "ok=3\n", "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_to_a_running_descendant_then_detach_leaves_it_running() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("debug-attach", "spawner", SPAWNER_FIXTURE).await;
    // A descendant of this process, so Yama ptrace_scope=1 allows the attach.
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .current_dir(&root)
        .spawn()
        .expect("spawn sleep");
    let pid = child.id() as i64;
    let attached = tool(&state, "attach", json!({ "pid": pid })).await;
    assert_eq!(attached["pid"].as_i64(), Some(pid), "{attached}");
    let threads = tool(&state, "list_threads", json!({})).await;
    assert_eq!(threads["current_tid"].as_i64(), Some(pid), "{threads}");
    tool(&state, "detach", json!({})).await;
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "detach must leave the process running"
    );
    let _ = child.kill();
    let _ = child.wait();

    // pid 1 is never a descendant: the refusal names the cause and the remedy.
    let refused = call_tool("attach", json!({ "pid": 1 }), &state).await;
    let err = format!("{:#}", refused.expect_err("attach to pid 1 must fail"));
    assert!(
        !err.contains("EPERM")
            || (err.contains("ptrace attach 1:")
                && err.contains("ptrace_scope=")
                && err.contains("launch")),
        "EPERM must explain Yama and point to launch: {err}"
    );
}

/// The main thread `pthread_exit`s and stays a zombie while a ticking worker and a
/// sleeping one run on (#593). `go_exit` set non-zero makes the worker `exit(go_exit)`;
/// `go_exec` makes it exec the program again as `zl execd`, a single thread ticking.
const ZOMBIE_LEADER_FIXTURE: &str = r#"#include <pthread.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

volatile int marker = 0x5a17;
volatile int go_exit;
volatile int go_exec;
volatile unsigned long ticks;

__attribute__((noinline)) void tick(void) {
    ticks++;
}

static void *ticker(void *arg) {
    (void)arg;
    for (;;) {
        if (go_exec) {
            char *argv[] = {"zl", "execd", 0};
            execv("/proc/thread-self/exe", argv);
            _exit(99);
        }
        tick();
        if (go_exit)
            exit(go_exit);
        usleep(2000);
    }
}

static void *sleeper(void *arg) {
    (void)arg;
    for (;;)
        pause();
}

int main(int argc, char **argv) {
    pthread_t t;
    if (argc > 1 && !strcmp(argv[1], "execd")) {
        for (;;) {
            tick();
            usleep(2000);
        }
    }
    pthread_create(&t, 0, ticker, 0);
    pthread_create(&t, 0, sleeper, 0);
    pthread_exit(NULL);
}
"#;

/// A spawned child, killed and reaped when dropped, a failed assertion included: one
/// left running would outlive the test run. The reap is bounded: a child whose threads
/// a failed test left traced cannot be reaped until the session lets them go.
struct KilledOnDrop(std::process::Child);

impl Drop for KilledOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while matches!(self.0.try_wait(), Ok(None)) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

/// Start `bin` in `root` as a child of this process (so Yama `ptrace_scope=1` allows
/// the attach) and wait until its main thread is a zombie.
fn spawn_with_zombie_leader(root: &Path, bin: &str) -> KilledOnDrop {
    let child = std::process::Command::new(root.join(bin))
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn {bin}: {e}"));
    let child = KilledOnDrop(child);
    let stat = format!("/proc/{}/stat", child.0.id());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !std::fs::read_to_string(&stat).is_ok_and(|s| s.contains(") Z ")) {
        assert!(
            std::time::Instant::now() < deadline,
            "main thread of {bin} never became a zombie"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    child
}

/// State letter of thread `tid` of `pid` (`None` once it is gone).
fn thread_state(pid: u32, tid: i64) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/stat")).ok()?;
    stat.rsplit_once(')')?.1.trim_start().chars().next()
}

/// #593: the kernel refuses PTRACE_ATTACH on an exited thread-group leader. Attaching
/// by pid goes through the live threads instead, and the session works on them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_by_pid_after_the_leader_pthread_exit_works_through_the_workers() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("attach-zombie-leader", "zl", ZOMBIE_LEADER_FIXTURE).await;
    let mut child = spawn_with_zombie_leader(&root, "zl");
    let pid = child.0.id() as i64;

    let attached = tool(&state, "attach", json!({ "pid": pid })).await;
    assert_eq!(attached["pid"].as_i64(), Some(pid), "{attached}");
    assert_eq!(attached["leader_exited"], true, "{attached}");
    let current = attached["current_tid"].as_i64().expect("current_tid");
    assert_ne!(current, pid, "{attached}");
    assert!(text(&attached["binary"]).ends_with("/zl"), "{attached}");
    // The human memory view has the worker's registers from the attach on.
    let view = state.lock().await.session.memory_view();
    let (status, view_regs) = view_get(
        &view,
        "/api/memory/regs",
        &[("target", format!("pid:{pid}"))],
    );
    assert_eq!(status, 200, "{view_regs}");
    assert_eq!(view_regs["tid"].as_i64(), Some(current), "{view_regs}");

    let threads = tool(&state, "list_threads", json!({})).await;
    assert_eq!(threads["current_tid"].as_i64(), Some(current), "{threads}");
    let rows = threads["threads"].as_array().unwrap();
    let leader = rows.iter().find(|t| t["tid"] == pid).expect("leader row");
    assert_eq!(leader["traced"], false, "{threads}");
    let traced = rows.iter().filter(|t| t["traced"] == true).count();
    assert_eq!(traced, 2, "both workers traced: {threads}");

    let read = tool(&state, "read_memory", json!({ "addr": "marker", "len": 4 })).await;
    assert_eq!(read["data_hex"], "175a0000", "{read}");
    let bt = tool(&state, "backtrace", json!({})).await;
    assert!(
        !bt["frames"].as_array().unwrap().is_empty(),
        "backtrace of the current worker: {bt}"
    );

    let bp = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let hit = cont(&state).await;
    let reason = &hit["stop_reason"];
    assert_eq!(reason["kind"], "breakpoint", "{hit}");
    assert_ne!(reason["tid"].as_i64(), Some(pid), "{hit}");
    assert!(text(&reason["location"]).starts_with("tick"), "{hit}");
    let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
    assert_eq!(bt["frames"][0]["symbol"], "tick", "{bt}");
    assert_eq!(bt["frames"][1]["symbol"], "ticker", "{bt}");
    let again = cont(&state).await;
    assert_eq!(again["stop_reason"]["kind"], "breakpoint", "{again}");
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;

    let detached = tool(&state, "detach", json!({})).await;
    assert_eq!(detached["ok"], true, "{detached}");
    let before = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(
        child.0.try_wait().expect("try_wait").is_none(),
        "detach must leave the process running"
    );
    for tid in [current, reason["tid"].as_i64().unwrap()] {
        let s = thread_state(child.0.id(), tid);
        assert!(
            matches!(s, Some('S' | 'R')),
            "thread {tid} runs after detach, not stopped: {s:?}"
        );
    }
    assert!(before.contains(") Z "), "{before}");
    // Detached cleanly: it can be attached again.
    let reattached = tool(&state, "attach", json!({ "pid": pid })).await;
    assert_eq!(reattached["leader_exited"], true, "{reattached}");
    tool(&state, "detach", json!({})).await;
}

/// TracerPid of `pid` (`None` once it is gone).
fn tracer_of(pid: u32) -> Option<i64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|l| l.strip_prefix("TracerPid:"))
        .and_then(|v| v.trim().parse().ok())
}

/// A worker's `execve` under a zombie leader (#593) hands it the leader's pid. The
/// session takes it in as the traced leader, as for any worker's exec: the breakpoint
/// is planted again in the new image and hit there, and `detach` lets it run untraced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_by_pid_after_the_leader_pthread_exit_follows_a_worker_exec() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("attach-zombie-exec", "zl", ZOMBIE_LEADER_FIXTURE).await;
    let child = spawn_with_zombie_leader(&root, "zl");
    let pid = child.0.id() as i64;
    let attached = tool(&state, "attach", json!({ "pid": pid })).await;
    assert_eq!(attached["leader_exited"], true, "{attached}");
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let wrote = tool(
        &state,
        "write_memory",
        json!({ "addr": "go_exec", "data": "01000000" }),
    )
    .await;
    assert_eq!(wrote["ok"], true, "{wrote}");

    let hit = cont(&state).await;
    let reason = &hit["stop_reason"];
    assert_eq!(reason["kind"], "breakpoint", "{hit}");
    assert_eq!(
        reason["tid"].as_i64(),
        Some(pid),
        "the exec'd thread has the pid: {hit}"
    );
    assert!(text(&reason["location"]).starts_with("tick"), "{hit}");
    assert!(hit.to_string().contains("breakpoints_reresolved"), "{hit}");
    let threads = tool(&state, "list_threads", json!({})).await;
    let rows = threads["threads"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{threads}");
    assert_eq!(rows[0]["traced"], true, "{threads}");
    let again = cont(&state).await;
    assert_eq!(again["stop_reason"]["kind"], "breakpoint", "{again}");

    let detached = tool(&state, "detach", json!({})).await;
    assert_eq!(detached["ok"], true, "{detached}");
    std::thread::sleep(std::time::Duration::from_millis(200));
    let s = thread_state(child.0.id(), pid);
    assert!(matches!(s, Some('S' | 'R')), "runs after detach: {s:?}");
    assert_eq!(tracer_of(child.0.id()), Some(0), "untraced after detach");
}

/// Attached through the workers of a zombie leader (#593), the process's own end is
/// reported with its status under either `stop_at_exit` mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_by_pid_after_the_leader_pthread_exit_reports_the_exit_code() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("attach-zombie-exit", "zl", ZOMBIE_LEADER_FIXTURE).await;
    for mode in ["never", "process"] {
        let mut child = spawn_with_zombie_leader(&root, "zl");
        let pid = child.0.id() as i64;
        let attached = tool(
            &state,
            "attach",
            json!({ "pid": pid, "stop_at_exit": mode }),
        )
        .await;
        assert_eq!(attached["leader_exited"], true, "{mode}: {attached}");
        let wrote = tool(
            &state,
            "write_memory",
            json!({ "addr": "go_exit", "data": "07000000" }),
        )
        .await;
        assert_eq!(wrote["ok"], true, "{mode}: {wrote}");
        let mut stop = cont(&state).await;
        if mode == "process" {
            assert_eq!(stop["stop_reason"]["kind"], "exiting", "{mode}: {stop}");
            assert_eq!(stop["stop_reason"]["exit_code"], 7, "{mode}: {stop}");
            stop = cont(&state).await;
        }
        assert_eq!(stop["stop_reason"]["kind"], "exited", "{mode}: {stop}");
        assert_eq!(stop["stop_reason"]["exit_code"], 7, "{mode}: {stop}");
        let listed = tool(&state, "list_targets", json!({})).await;
        assert_eq!(listed["targets"], json!([]), "{mode}: {listed}");
        let status = child.0.wait().expect("wait");
        assert_eq!(status.code(), Some(7), "{mode}");
    }
}

/// A process that has fully exited (a zombie nobody reaped) cannot be attached: the
/// error says so instead of blaming Yama (#593).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_to_an_exited_process_names_the_zombie_not_yama() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("attach-zombie-process", "zl", ZOMBIE_LEADER_FIXTURE).await;
    let mut child = std::process::Command::new("true")
        .spawn()
        .expect("spawn true");
    let stat = format!("/proc/{}/stat", child.id());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !std::fs::read_to_string(&stat).is_ok_and(|s| s.contains(") Z ")) {
        assert!(std::time::Instant::now() < deadline, "true never exited");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let refused = call_tool("attach", json!({ "pid": child.id() }), &state).await;
    let err = format!("{:#}", refused.expect_err("attach to a zombie must fail"));
    let _ = child.wait();
    assert!(err.contains("has exited"), "{err}");
    assert!(!err.contains("ptrace_scope"), "{err}");
}

/// `parent <wait_us> <fds>` forks the target and reports on stdout `pid <pid>`, then
/// `exit <code>` or `signal <sig>` once it has reaped it, so a test sees what the
/// target's real parent gets. The target runs two raw `clone` threads (no CLONE_FILES:
/// its leader keeps a file table of its own) ticking and sleeping, holds `<fds>` more
/// descriptors, waits `<wait_us>`, says `ready`, and ends its leader alone with
/// SYS_exit. Closing that table keeps the leader inside its exit, past where it could
/// take a signal, for milliseconds: a PTRACE_ATTACH landing then sees its SIGSTOP never
/// taken (#609). `go_exit` makes the ticking thread `exit_group(go_exit)`.
const LEADER_EXIT_RACE_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

volatile int marker = 0x5a17;
volatile int go_exit;
volatile unsigned long ticks;
static char stacks[2][65536] __attribute__((aligned(16)));

__attribute__((noinline)) void tick(void) { ticks++; }

static void nap_ms(long ms) {
    struct timespec ts = {ms / 1000, (ms % 1000) * 1000000};
    syscall(SYS_nanosleep, &ts, 0);
}

static int ticker(void *arg) {
    (void)arg;
    for (;;) {
        tick();
        if (go_exit)
            syscall(SYS_exit_group, go_exit);
        nap_ms(2);
    }
}

static int sleeper(void *arg) {
    (void)arg;
    for (;;)
        nap_ms(1000);
}

static void say(const char *line) {
    if (write(1, line, strlen(line)) < 0)
        _exit(2);
}

static void target(long wait_us, long fds) {
    int flags = CLONE_VM | CLONE_SIGHAND | CLONE_THREAD | CLONE_SYSVSEM;
    if (clone(ticker, stacks[0] + sizeof stacks[0], flags, 0) < 0 ||
        clone(sleeper, stacks[1] + sizeof stacks[1], flags, 0) < 0)
        _exit(3);
    struct rlimit lim;
    getrlimit(RLIMIT_NOFILE, &lim);
    if (lim.rlim_max != RLIM_INFINITY && (rlim_t)fds + 64 > lim.rlim_max)
        fds = (long)lim.rlim_max - 64;
    lim.rlim_cur = lim.rlim_max;
    setrlimit(RLIMIT_NOFILE, &lim);
    long held = 0;
    while (held < fds && dup(0) >= 0)
        held++;
    usleep(wait_us);
    char line[32];
    snprintf(line, sizeof line, "ready %ld\n", held);
    say(line);
    syscall(SYS_exit, 0);
}

int main(int argc, char **argv) {
    if (argc < 4 || strcmp(argv[1], "parent"))
        return 1;
    int pid = fork();
    if (pid == 0)
        target(atol(argv[2]), atol(argv[3]));
    char line[64];
    snprintf(line, sizeof line, "pid %d\n", pid);
    say(line);
    int st;
    while (waitpid(pid, &st, 0) != pid)
        ;
    if (WIFEXITED(st))
        snprintf(line, sizeof line, "exit %d\n", WEXITSTATUS(st));
    else
        snprintf(line, sizeof line, "signal %d\n", WTERMSIG(st));
    say(line);
    return 0;
}
"#;

/// The `parent` of `LEADER_EXIT_RACE_FIXTURE` and its target, both SIGKILLed when
/// dropped (a failed assertion included), with the lines the parent writes.
struct RaceTarget {
    parent: std::process::Child,
    pid: i32,
    lines: std::sync::mpsc::Receiver<String>,
}

impl RaceTarget {
    fn spawn(root: &Path, wait_us: u32, fds: u32) -> RaceTarget {
        use std::io::BufRead;
        let mut parent = std::process::Command::new(root.join("race"))
            .args(["parent", &wait_us.to_string(), &fds.to_string()])
            .current_dir(root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn race");
        let out = std::io::BufReader::new(parent.stdout.take().unwrap());
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        let mut target = RaceTarget {
            parent,
            pid: 0,
            lines,
        };
        let first = target.line("pid");
        target.pid = first["pid ".len()..].parse().expect("pid line");
        target
    }

    /// The parent's next line, which must start with `word` (a `ready` line not asked
    /// for is skipped).
    fn line(&self, word: &str) -> String {
        loop {
            let line = self
                .lines
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap_or_else(|e| panic!("no `{word}` line from race {}: {e}", self.pid));
            if word != "ready" && line.starts_with("ready") {
                continue;
            }
            assert!(line.starts_with(word), "expected `{word}`, got `{line}`");
            return line;
        }
    }
}

impl Drop for RaceTarget {
    fn drop(&mut self) {
        if self.pid > 0 {
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
        }
        let _ = self.parent.kill();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while matches!(self.parent.try_wait(), Ok(None)) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

/// `(tid, state, TracerPid)` of every thread of `pid` still in /proc.
fn thread_rows(pid: i32) -> Vec<(i64, char, i64)> {
    let Ok(dir) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    let mut rows: Vec<(i64, char, i64)> = dir
        .flatten()
        .filter_map(|t| {
            let tid: i64 = t.file_name().to_str()?.parse().ok()?;
            let state = thread_state(pid as u32, tid)?;
            let status = std::fs::read_to_string(t.path().join("status")).ok()?;
            let tracer = status
                .lines()
                .find_map(|l| l.strip_prefix("TracerPid:"))?
                .trim()
                .parse()
                .ok()?;
            Some((tid, state, tracer))
        })
        .collect();
    rows.sort_unstable();
    rows
}

/// A debugger call that must return within 20 s (a wedged tracer fails the test
/// instead of hanging it) and succeed.
async fn bounded(state: &Arc<Mutex<AppState>>, name: &str, args: Value, pid: i32) -> Value {
    let limit = std::time::Duration::from_secs(20);
    within(state, limit, call_tool(name, args.clone(), state))
        .await
        .unwrap_or_else(|| panic!("{name} {args} wedged: threads {:?}", thread_rows(pid)))
        .unwrap_or_else(|e| panic!("{name} {args}: {e:#} threads {:?}", thread_rows(pid)))
}

/// #609: a leader that ends (SYS_exit, as `pthread_exit` does) 0-4 ms after the
/// target starts, against attaches at varied times. Half the targets close a large file
/// table on the way out, so the attach often lands while the leader is inside its exit:
/// PTRACE_ATTACH succeeds, its SIGSTOP is never taken, and the leader becomes a traced
/// zombie that no blocking wait reports while the other threads live. Every attach
/// returns in bounded time, normally or through the live threads (`leader_exited`); a
/// worker's breakpoint hits; detach leaves no live thread stopped or traced and the
/// target running; and the end, in the session or after the detach, reaches the real
/// parent with its status.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_while_the_leader_exits_never_wedges_the_tracer() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) =
        pthread_state("attach-leader-exit-race", "race", LEADER_EXIT_RACE_FIXTURE).await;
    let (mut normal, mut untraced_leader, mut traced_leader) = (0, 0, 0);
    let mut wide_windows = 0;
    for i in 0..96u32 {
        let wide = i % 2 == 1;
        let wait_us = (i * 397) % 4000;
        let target = RaceTarget::spawn(&root, wait_us, if wide { 1_000_000 } else { 0 });
        let pid = target.pid;
        if wide {
            let ready = target.line("ready");
            if ready["ready ".len()..].parse::<u32>().unwrap_or(0) >= 100_000 {
                wide_windows += 1;
            }
            std::thread::sleep(std::time::Duration::from_micros(u64::from((i * 37) % 400)));
        } else {
            std::thread::sleep(std::time::Duration::from_micros(u64::from(
                (i * 131) % 3000,
            )));
        }
        let started = std::time::Instant::now();
        let attached = bounded(&state, "attach", json!({ "pid": pid }), pid).await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "attach {i} took {:?}: {attached}",
            started.elapsed()
        );
        if attached["leader_exited"] == true {
            let leader_tracer = thread_rows(pid)
                .iter()
                .find(|r| r.0 == i64::from(pid))
                .map(|r| r.2);
            if leader_tracer.is_some_and(|t| t != 0) {
                traced_leader += 1;
            } else {
                untraced_leader += 1;
            }
            assert_ne!(
                attached["current_tid"].as_i64(),
                Some(i64::from(pid)),
                "{attached}"
            );
        } else {
            normal += 1;
        }
        let read = bounded(
            &state,
            "read_memory",
            json!({ "addr": "marker", "len": 4 }),
            pid,
        )
        .await;
        assert_eq!(read["data_hex"], "175a0000", "{i}: {read} after {attached}");
        let bp = bounded(&state, "set_breakpoint", json!({ "addr": "tick" }), pid).await;
        let hit = bounded(&state, "continue", json!({}), pid).await;
        let reason = &hit["stop_reason"];
        assert_eq!(reason["kind"], "breakpoint", "{i}: {hit} after {attached}");
        assert_ne!(reason["tid"].as_i64(), Some(i64::from(pid)), "{i}: {hit}");
        bounded(&state, "remove_breakpoint", json!({ "id": bp["id"] }), pid).await;

        if i % 3 == 2 {
            // The process ends in the session: reported with its code, and its real
            // parent reaps it with the same.
            let wrote = bounded(
                &state,
                "write_memory",
                json!({ "addr": "go_exit", "data": "07000000" }),
                pid,
            )
            .await;
            assert_eq!(wrote["ok"], true, "{wrote}");
            let mut stops = Vec::new();
            let end = loop {
                let stop = bounded(&state, "continue", json!({}), pid).await;
                let kind = text(&stop["stop_reason"]["kind"]).to_string();
                stops.push(stop.clone());
                if kind != "exiting" || stops.len() > 3 {
                    break stop;
                }
            };
            assert_eq!(
                end["stop_reason"]["kind"], "exited",
                "{i}: {stops:?} after {attached}"
            );
            assert_eq!(end["stop_reason"]["exit_code"], 7, "{i}: {stops:?}");
            assert_eq!(target.line("exit"), "exit 7", "{i}");
            continue;
        }

        let detached = bounded(&state, "detach", json!({}), pid).await;
        assert_eq!(detached["ok"], true, "{detached}");
        std::thread::sleep(std::time::Duration::from_millis(30));
        let rows = thread_rows(pid);
        let live: Vec<_> = rows.iter().filter(|r| !matches!(r.1, 'Z' | 'X')).collect();
        assert_eq!(
            live.len(),
            2,
            "{i}: both threads run on after detach: {rows:?}"
        );
        for (tid, s, tracer) in live {
            assert!(
                matches!(s, 'S' | 'R') && *tracer == 0,
                "{i}: thread {tid} runs untraced after detach: {rows:?} (attach {attached})"
            );
        }
        // The process's end reaches its real parent, a traced exited leader included.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        assert_eq!(target.line("signal"), "signal 15", "{i} after {attached}");
    }
    eprintln!(
        "attach race: normal={normal} untraced_leader={untraced_leader} traced_leader={traced_leader} wide_windows={wide_windows}"
    );
    if wide_windows > 0 {
        assert!(traced_leader > 0, "no attach landed inside a leader's exit");
    }
}

/// A `LEADER_EXIT_RACE_FIXTURE` target attached while its leader was inside its exit,
/// so the leader stays traced as a zombie (#609), then detached: the leftover poller
/// holds the leader for reaping. Retried until an attach lands in that window.
async fn detached_traced_zombie_leader(state: &Arc<Mutex<AppState>>, root: &Path) -> RaceTarget {
    for _ in 0..10 {
        let target = RaceTarget::spawn(root, 0, 1_000_000);
        let pid = target.pid;
        target.line("ready");
        let attached = bounded(state, "attach", json!({ "pid": pid }), pid).await;
        let traced = leader_tracer(pid).is_some_and(|t| t != 0);
        bounded(state, "detach", json!({}), pid).await;
        if attached["leader_exited"] == true && traced {
            return target;
        }
    }
    panic!("no attach landed inside a leader's exit in 10 tries");
}

/// TracerPid of the thread-group leader `pid` (the tracing thread's tid).
fn leader_tracer(pid: i32) -> Option<i64> {
    thread_rows(pid)
        .into_iter()
        .find(|r| r.0 == i64::from(pid))
        .map(|r| r.2)
}

/// The parent's one report of its target's end, and nothing after it.
fn reported_once(target: &RaceTarget, want: &str) {
    assert_eq!(target.line(want.split(' ').next().unwrap()), want);
    let more = target
        .lines
        .recv_timeout(std::time::Duration::from_millis(300));
    assert!(more.is_err(), "a second report: {more:?}");
}

/// A session attaching again to a process whose exited leader an earlier session
/// traced and detached from (#609, #612) owns that leader again: the process's end,
/// in the session, by `reset`, or after another detach, reaches the real parent once,
/// with its status.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reattach_owns_a_traced_exited_leader_and_reaps_it() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) =
        pthread_state("reattach-zombie-leader", "race", LEADER_EXIT_RACE_FIXTURE).await;
    for end in ["exit", "reset", "detach"] {
        let target = detached_traced_zombie_leader(&state, &root).await;
        let pid = target.pid;
        let attached = bounded(&state, "attach", json!({ "pid": pid }), pid).await;
        assert_eq!(attached["leader_exited"], true, "{end}: {attached}");
        assert!(
            leader_tracer(pid).is_some_and(|t| t != 0),
            "{end}: {:?}",
            thread_rows(pid)
        );
        let bp = bounded(&state, "set_breakpoint", json!({ "addr": "tick" }), pid).await;
        let hit = bounded(&state, "continue", json!({}), pid).await;
        assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{end}: {hit}");
        bounded(&state, "remove_breakpoint", json!({ "id": bp["id"] }), pid).await;
        match end {
            "exit" => {
                bounded(
                    &state,
                    "write_memory",
                    json!({ "addr": "go_exit", "data": "07000000" }),
                    pid,
                )
                .await;
                let mut stop = bounded(&state, "continue", json!({}), pid).await;
                if stop["stop_reason"]["kind"] == "exiting" {
                    stop = bounded(&state, "continue", json!({}), pid).await;
                }
                assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");
                assert_eq!(stop["stop_reason"]["exit_code"], 7, "{stop}");
                reported_once(&target, "exit 7");
            }
            "reset" => {
                bounded(&state, "reset", json!({}), pid).await;
                reported_once(&target, "signal 9");
            }
            _ => {
                bounded(&state, "detach", json!({}), pid).await;
                unsafe { libc::kill(pid, libc::SIGTERM) };
                reported_once(&target, "signal 15");
            }
        }
    }
}

/// A worker sits in `vfork` (uninterruptible) for 14 s while the leader ticks; once
/// its child exits, the worker ticks `tick2`.
const WORKER_VFORK_FIXTURE: &str = r#"#include <pthread.h>
#include <unistd.h>

volatile unsigned long ticks, ticks2;
__attribute__((noinline)) void tick(void) { ticks++; }
__attribute__((noinline)) void tick2(void) { ticks2++; }

static void *worker(void *arg) {
    (void)arg;
    if (vfork() == 0) {
        sleep(14);
        _exit(0);
    }
    for (;;) {
        tick2();
        usleep(2000);
    }
}

int main(void) {
    pthread_t t;
    pthread_create(&t, 0, worker, 0);
    for (;;) {
        tick();
        usleep(2000);
    }
}
"#;

/// #612: a worker in uninterruptible sleep takes its attach SIGSTOP only when the sleep
/// ends. Attach waits for it rather than leave it untraced: an untraced thread would
/// die of the first int3 it meets, and the target with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_waits_for_a_worker_in_a_long_vfork() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("attach-worker-vfork", "wv", WORKER_VFORK_FIXTURE).await;
    let mut child = KilledOnDrop(
        std::process::Command::new(root.join("wv"))
            .current_dir(&root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn wv"),
    );
    let pid = child.0.id() as i32;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !thread_rows(pid)
        .iter()
        .any(|r| r.0 != i64::from(pid) && r.1 == 'D')
    {
        assert!(
            std::time::Instant::now() < deadline,
            "worker never in vfork"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let attached = bounded(&state, "attach", json!({ "pid": pid }), pid).await;
    let rows = thread_rows(pid);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(
        rows.iter().all(|r| r.2 != 0),
        "every thread traced: {rows:?} after {attached}"
    );
    bounded(&state, "set_breakpoint", json!({ "addr": "tick2" }), pid).await;
    for _ in 0..3 {
        let hit = bounded(&state, "continue", json!({}), pid).await;
        let reason = &hit["stop_reason"];
        assert_eq!(reason["kind"], "breakpoint", "{hit}");
        assert_ne!(reason["tid"].as_i64(), Some(i64::from(pid)), "{hit}");
    }
    assert!(
        child.0.try_wait().expect("try_wait").is_none(),
        "target alive"
    );
    bounded(&state, "detach", json!({}), pid).await;
}

/// A worker parks in `vfork` (a killable sleep) until its child reads one byte from
/// stdin; then it prints `back`, and `usr1` whenever its SIGUSR1 handler has run. The
/// leader ticks.
const WORKER_VFORK_STDIN_FIXTURE: &str = r#"#include <pthread.h>
#include <signal.h>
#include <unistd.h>

static volatile sig_atomic_t got;
static void on_usr1(int sig) { (void)sig; got = 1; }

static void *worker(void *arg) {
    char c;
    (void)arg;
    if (vfork() == 0) {
        if (read(0, &c, 1) != 1) _exit(1);
        _exit(0);
    }
    if (write(1, "back\n", 5) != 5) return 0;
    for (;;) {
        if (got) {
            got = 0;
            if (write(1, "usr1\n", 5) != 5) return 0;
        }
        usleep(2000);
    }
}

int main(void) {
    pthread_t t;
    signal(SIGUSR1, on_usr1);
    pthread_create(&t, 0, worker, 0);
    for (;;)
        usleep(2000);
}
"#;

/// `bin` in `root`, a child of this process (so Yama allows the attach and the test is
/// its real parent), with its stdout lines on a channel and its stdin kept open.
struct PipedTarget {
    child: KilledOnDrop,
    stdin: Option<std::process::ChildStdin>,
    lines: std::sync::mpsc::Receiver<String>,
}

impl PipedTarget {
    fn spawn(root: &Path, bin: &str) -> PipedTarget {
        use std::io::BufRead;
        let mut child = std::process::Command::new(root.join(bin))
            .current_dir(root)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("spawn {bin}: {e}"));
        let stdin = child.stdin.take();
        let out = std::io::BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        PipedTarget {
            child: KilledOnDrop(child),
            stdin,
            lines,
        }
    }

    fn pid(&self) -> i32 {
        self.child.0.id() as i32
    }

    /// Every line of `want`, in any order, within 10 s.
    fn expect_lines(&self, want: &[&str]) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut missing: Vec<&str> = want.to_vec();
        let mut seen = Vec::new();
        while !missing.is_empty() {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let line = self.lines.recv_timeout(left).unwrap_or_else(|e| {
                panic!(
                    "no {missing:?} from {} ({e}); saw {seen:?}, threads {:?}",
                    self.pid(),
                    thread_rows(self.pid())
                )
            });
            missing.retain(|w| *w != line);
            seen.push(line);
        }
    }

    /// Let a `WORKER_VFORK_STDIN_FIXTURE` vfork child exit.
    fn release(&mut self) {
        use std::io::Write;
        self.stdin
            .take()
            .expect("released once")
            .write_all(b"g")
            .expect("write stdin");
    }

    /// The status the real parent sees once the target ends, within 10 s.
    fn ended(&mut self) -> std::process::ExitStatus {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.0.try_wait().expect("try_wait") {
                return status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{} still running: {:?}",
                self.pid(),
                thread_rows(self.pid())
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Every thread untraced and out of any stop, the process alive, and its threads
    /// still running a moment later.
    fn runs_untraced(&mut self) {
        let pid = self.pid();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let rows = thread_rows(pid);
            if !rows.is_empty() && rows.iter().all(|r| r.2 == 0 && !matches!(r.1, 't' | 'T')) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "a thread still traced or stopped: {rows:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let switches = |pid: i32| -> Vec<u64> {
            thread_rows(pid)
                .iter()
                .map(|r| {
                    std::fs::read_to_string(format!("/proc/{pid}/task/{}/status", r.0))
                        .unwrap_or_default()
                        .lines()
                        .find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"))
                        .and_then(|v| v.trim().parse().ok())
                        .unwrap_or(0)
                })
                .collect()
        };
        let before = switches(pid);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let after = switches(pid);
        assert_eq!(before.len(), after.len(), "{before:?} {after:?}");
        assert!(
            before.iter().zip(&after).all(|(b, a)| a > b),
            "every thread runs on: {before:?} then {after:?}"
        );
        assert!(
            self.child.0.try_wait().expect("try_wait").is_none(),
            "target alive"
        );
    }
}

/// The non-leader thread of `pid` once it sleeps in `vfork` (state `D`).
fn worker_in_vfork(pid: i32) -> i64 {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(r) = thread_rows(pid)
            .into_iter()
            .find(|r| r.0 != i64::from(pid) && r.1 == 'D')
        {
            return r.0;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "worker never in vfork"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// #604: a thread whose attach stop does not come in time makes attach fail. A killable
/// sleep holds its SIGSTOP, so it is still traced then; it must not stay that way with
/// nobody acting on it: it is detached at its next stop and runs on, and a signal sent
/// to it meanwhile still reaches its handler. The limit is lowered for this target.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_timeout_detaches_the_late_thread_at_its_next_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state(
        "attach-timeout-late-thread",
        "wvs",
        WORKER_VFORK_STDIN_FIXTURE,
    )
    .await;
    let mut target = PipedTarget::spawn(&root, "wvs");
    let pid = target.pid();
    let worker = worker_in_vfork(pid);
    *crate::debug::ATTACH_STOP_LIMIT_FOR
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some((pid, std::time::Duration::from_millis(300)));
    let attached = within(
        &state,
        std::time::Duration::from_secs(20),
        call_tool("attach", json!({ "pid": pid }), &state),
    )
    .await;
    *crate::debug::ATTACH_STOP_LIMIT_FOR
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    let err = attached
        .expect("attach returned")
        .expect_err("attach gives up on the worker in vfork");
    assert!(
        format!("{err:#}").contains(&format!("thread {worker} did not take its attach stop")),
        "{err:#}"
    );
    let rows = thread_rows(pid);
    assert!(
        rows.iter().any(|r| r.0 == i64::from(pid) && r.2 == 0),
        "leader let go at once: {rows:?}"
    );
    assert!(
        rows.iter().any(|r| r.0 == worker && r.2 != 0),
        "worker still traced in vfork: {rows:?}"
    );
    unsafe { libc::syscall(libc::SYS_tgkill, pid, worker as i32, libc::SIGUSR1) };
    target.release();
    target.expect_lines(&["back", "usr1"]);
    target.runs_untraced();
}

/// #604: a signal a worker takes before its attach SIGSTOP is reported with its tid,
/// not only the leader's, and goes with the detach.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_reports_a_workers_held_signal_with_its_tid() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state(
        "attach-worker-held-signal",
        "wvs",
        WORKER_VFORK_STDIN_FIXTURE,
    )
    .await;
    let mut target = PipedTarget::spawn(&root, "wvs");
    let pid = target.pid();
    let worker = worker_in_vfork(pid);
    // attach waits for the worker's SIGSTOP, which comes once the vfork child is gone.
    let attach = tokio::spawn({
        let state = state.clone();
        async move { call_tool("attach", json!({ "pid": pid }), &state).await }
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !thread_rows(pid).iter().any(|r| r.0 == worker && r.2 != 0) {
        assert!(std::time::Instant::now() < deadline, "worker never traced");
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    // Lower-numbered than SIGSTOP: dequeued first, once the vfork returns.
    unsafe { libc::syscall(libc::SYS_tgkill, pid, worker as i32, libc::SIGUSR1) };
    target.release();
    let attached = tokio::time::timeout(std::time::Duration::from_secs(20), attach)
        .await
        .expect("attach returned once the vfork child exited")
        .unwrap()
        .expect("attach");
    assert_eq!(
        attached["signals_on_resume"],
        json!(["SIGUSR1"]),
        "{attached}"
    );
    assert_eq!(
        attached["signals_on_resume_by_thread"],
        json!([{ "tid": worker, "signals": ["SIGUSR1"] }]),
        "{attached}"
    );
    bounded(&state, "detach", json!({}), pid).await;
    target.expect_lines(&["back", "usr1"]);
    target.runs_untraced();
}

/// Main spins until `go`, then stores through NULL (SIGSEGV) and, if it survives,
/// prints `survived` and runs on. A worker prints `usr1` once its SIGUSR1 handler ran.
const DETACH_SIGNAL_FIXTURE: &str = r#"#include <pthread.h>
#include <signal.h>
#include <unistd.h>

volatile int go;
static volatile sig_atomic_t got;
static void on_usr1(int sig) { (void)sig; got = 1; }

static void *worker(void *arg) {
    (void)arg;
    for (;;) {
        if (got) {
            got = 0;
            if (write(1, "usr1\n", 5) != 5) return 0;
        }
        usleep(2000);
    }
}

int main(void) {
    pthread_t t;
    signal(SIGUSR1, on_usr1);
    pthread_create(&t, 0, worker, 0);
    if (write(1, "ready\n", 6) != 6) return 1;
    while (!go)
        ;
    *(volatile int *)16 = 0;
    if (write(1, "survived\n", 9) != 9) return 1;
    for (;;)
        usleep(2000);
}
"#;

/// A `DETACH_SIGNAL_FIXTURE` target attached and stopped with two held signals: its
/// worker's SIGUSR1 (a reported stop) and main's SIGSEGV, the current thread's. Then
/// `detach` with `args`; `skip_fault` first moves rip past the faulting store.
async fn detach_at_a_fault(name: &str, args: Value, skip_fault: bool) -> (PipedTarget, Value, i32) {
    let (state, root) = pthread_state(name, "dsig", DETACH_SIGNAL_FIXTURE).await;
    let target = PipedTarget::spawn(&root, "dsig");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    let worker = thread_rows(pid)
        .into_iter()
        .find(|r| r.0 != i64::from(pid))
        .expect("worker thread")
        .0;
    bounded(&state, "attach", json!({ "pid": pid }), pid).await;
    unsafe { libc::syscall(libc::SYS_tgkill, pid, worker as i32, libc::SIGUSR1) };
    let stop = bounded(&state, "continue", json!({ "timeout_ms": 10000 }), pid).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "signal", "{stop}");
    assert_eq!(reason["signal"], "SIGUSR1", "{stop}");
    assert_eq!(reason["tid"], worker, "{stop}");
    bounded(
        &state,
        "write_memory",
        json!({ "addr": "go", "data": "01000000" }),
        pid,
    )
    .await;
    bounded(&state, "select_thread", json!({ "tid": pid }), pid).await;
    let mut steps = 0;
    let fault = loop {
        let step = bounded(&state, "step", json!({}), pid).await;
        let reason = &step["stop_reason"];
        if reason["kind"] == "signal" && reason["signal"] != "SIGTRAP" {
            break step;
        }
        steps += 1;
        assert!(steps < 500, "main never reached the fault: {step}");
    };
    assert_eq!(fault["stop_reason"]["signal"], "SIGSEGV", "{fault}");
    assert_eq!(fault["stop_reason"]["tid"], pid, "{fault}");
    if skip_fault {
        let next = next_insn(&state).await;
        bounded(&state, "set_regs", json!({ "regs": { "rip": next } }), pid).await;
    }
    let detached = bounded(&state, "detach", args, pid).await;
    (target, detached, pid)
}

/// #604: `detach {signal: "suppress"}` at a SIGSEGV stop, with rip moved past the
/// fault, drops the SIGSEGV: the process lives on, untraced. Only the current thread's
/// signal is dropped: the worker still gets its held SIGUSR1.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_with_suppress_at_a_fault_keeps_the_process_alive() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (mut target, detached, pid) = detach_at_a_fault(
        "detach-suppress-fault",
        json!({ "signal": "suppress" }),
        true,
    )
    .await;
    let action = &detached["signal_action"];
    assert_eq!(action["kind"], "signal_suppressed", "{detached}");
    assert_eq!(action["signal"], "SIGSEGV", "{detached}");
    assert_eq!(action["tid"], pid, "{detached}");
    target.expect_lines(&["survived", "usr1"]);
    target.runs_untraced();
}

/// #604: a plain `detach` at a SIGSEGV stop delivers the SIGSEGV, as `continue` would:
/// the real parent sees signal 11. A named signal replaces it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_at_a_fault_delivers_the_held_signal_or_its_replacement() {
    use std::os::unix::process::ExitStatusExt;
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (mut target, detached, _) =
        detach_at_a_fault("detach-deliver-fault", json!({}), true).await;
    assert!(detached.get("signal_action").is_none(), "{detached}");
    let status = target.ended();
    assert_eq!(status.signal(), Some(libc::SIGSEGV), "{status:?}");

    let (mut target, detached, _) = detach_at_a_fault(
        "detach-replace-fault",
        json!({ "signal": "SIGTERM" }),
        false,
    )
    .await;
    assert_eq!(
        detached["signal_action"]["kind"], "signal_replaced",
        "{detached}"
    );
    assert_eq!(
        detached["signal_action"]["replacement"], "SIGTERM",
        "{detached}"
    );
    let status = target.ended();
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
}

/// Three workers sleep; main prints `count N` whenever the SIGUSR1 handler count moves.
/// Any process may trace it (`PR_SET_PTRACER_ANY`), so a test can give a worker another
/// tracer.
const MULTI_WORKER_FIXTURE: &str = r#"#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <sys/prctl.h>
#include <unistd.h>

static atomic_int count;
static void on_usr1(int sig) { (void)sig; atomic_fetch_add(&count, 1); }
static void *worker(void *arg) { (void)arg; for (;;) usleep(1000); }

int main(void) {
    pthread_t t;
    struct sigaction sa = {0};
    prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY, 0, 0, 0);
    sa.sa_handler = on_usr1;
    sigaction(SIGUSR1, &sa, 0);
    for (int i = 0; i < 3; i++)
        pthread_create(&t, 0, worker, 0);
    setvbuf(stdout, 0, _IOLBF, 0);
    printf("ready\n");
    int last = 0;
    for (;;) {
        int c = atomic_load(&count);
        if (c != last) {
            last = c;
            printf("count %d\n", c);
        }
        usleep(1000);
    }
}
"#;

/// #613: each worker gets a SIGUSR1 while stopped; a `continue` reports one of those
/// signal stops and holds the others unreported (a second `continue` reports another
/// without resuming). `detach` delivers every one of them exactly once: the reported
/// ones held for the next resume and the unreported held stops alike. With `suppress`
/// only the current thread's is dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_delivers_every_threads_held_signal_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("detach-held-stops", "mw", MULTI_WORKER_FIXTURE).await;
    let mut target = PipedTarget::spawn(&root, "mw");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let workers = loop {
        let workers: Vec<i64> = thread_rows(pid)
            .into_iter()
            .map(|r| r.0)
            .filter(|t| *t != i64::from(pid))
            .collect();
        if workers.len() == 3 {
            break workers;
        }
        assert!(std::time::Instant::now() < deadline, "{workers:?}");
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    let mut expected = 0;
    for cycle in 0..6 {
        bounded(&state, "attach", json!({ "pid": pid }), pid).await;
        for w in &workers {
            unsafe { libc::syscall(libc::SYS_tgkill, pid, *w as i32, libc::SIGUSR1) };
        }
        for _ in 0..(1 + cycle % 2) {
            let stop = bounded(&state, "continue", json!({ "timeout_ms": 3000 }), pid).await;
            assert_eq!(
                stop["stop_reason"]["signal"], "SIGUSR1",
                "cycle {cycle}: {stop}"
            );
        }
        let args = if cycle == 5 {
            json!({ "signal": "suppress" })
        } else {
            json!({})
        };
        bounded(&state, "detach", args, pid).await;
        expected += if cycle == 5 { 2 } else { 3 };
        let want = format!("count {expected}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut seen = Vec::new();
        while seen.last() != Some(&want) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let line = target
                .lines
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("cycle {cycle}: no `{want}`; saw {seen:?}"));
            seen.push(line);
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        if let Ok(line) = target.lines.try_recv() {
            panic!("cycle {cycle}: a signal delivered twice: {line} after {want}");
        }
        let rows = thread_rows(pid);
        assert!(
            rows.iter().all(|r| r.2 == 0 && !matches!(r.1, 't' | 'T')),
            "cycle {cycle}: {rows:?}"
        );
    }
    target.runs_untraced();
}

/// #613: an attach gives up on a worker in `vfork`, which stays queued to be detached
/// at its next stop. A second attach takes it over instead of leaving it untraced
/// (it would die of the session's first int3): every thread is traced, and the
/// worker's breakpoint hits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reattach_takes_over_a_thread_an_attach_gave_up_on() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) =
        pthread_state("reattach-late-thread", "wvs", WORKER_VFORK_STDIN_FIXTURE).await;
    let mut target = PipedTarget::spawn(&root, "wvs");
    let pid = target.pid();
    let worker = worker_in_vfork(pid);
    *crate::debug::ATTACH_STOP_LIMIT_FOR
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some((pid, std::time::Duration::from_millis(300)));
    let first = within(
        &state,
        std::time::Duration::from_secs(20),
        call_tool("attach", json!({ "pid": pid }), &state),
    )
    .await;
    *crate::debug::ATTACH_STOP_LIMIT_FOR
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    let err = first
        .expect("attach returned")
        .expect_err("first attach gives up");
    assert!(format!("{err:#}").contains("within 300ms"), "{err:#}");
    assert!(
        thread_rows(pid).iter().any(|r| r.0 == worker && r.2 != 0),
        "worker queued, still traced: {:?}",
        thread_rows(pid)
    );
    // The second attach waits for the worker's stop, which comes once its vfork ends.
    let attach = tokio::spawn({
        let state = state.clone();
        async move { call_tool("attach", json!({ "pid": pid }), &state).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    target.release();
    let attached = tokio::time::timeout(std::time::Duration::from_secs(20), attach)
        .await
        .expect("attach returned once the vfork child exited")
        .unwrap()
        .expect("second attach");
    let rows = thread_rows(pid);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(
        rows.iter().all(|r| r.2 != 0),
        "every thread traced: {rows:?} after {attached}"
    );
    let listed = bounded(&state, "list_threads", json!({}), pid).await;
    for t in listed["threads"].as_array().expect("threads") {
        assert_ne!(t["traced"], false, "{listed}");
    }
    bounded(&state, "set_breakpoint", json!({ "addr": "on_usr1" }), pid).await;
    unsafe { libc::syscall(libc::SYS_tgkill, pid, worker as i32, libc::SIGUSR1) };
    let mut stops = Vec::new();
    loop {
        let stop = bounded(&state, "continue", json!({ "timeout_ms": 5000 }), pid).await;
        let reason = stop["stop_reason"].clone();
        stops.push(reason.to_string());
        match text(&reason["kind"]) {
            "breakpoint" => {
                assert_eq!(reason["tid"], worker, "{stops:?}");
                break;
            }
            "signal" | "timeout" if stops.len() < 4 => {}
            _ => panic!("worker's breakpoint never hit: {stops:?}"),
        }
    }
    bounded(&state, "detach", json!({}), pid).await;
    target.expect_lines(&["back", "usr1"]);
    target.runs_untraced();
}

/// A forked helper process, SIGKILLed and reaped when dropped (a failed assertion
/// included).
struct KilledPid(libc::pid_t);

impl Drop for KilledPid {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.0, libc::SIGKILL);
            libc::waitpid(self.0, std::ptr::null_mut(), 0);
        }
    }
}

/// #613: a worker another tracer holds cannot be traced: attach fails as a whole and
/// lets go of the threads it did trace, rather than return a session with that worker
/// untraced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_fails_when_a_worker_cannot_be_traced() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("attach-worker-refused", "mw", MULTI_WORKER_FIXTURE).await;
    let mut target = PipedTarget::spawn(&root, "mw");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    let worker = thread_rows(pid)
        .into_iter()
        .map(|r| r.0)
        .find(|t| *t != i64::from(pid))
        .expect("a worker");
    // Another tracer: a child that seizes the worker (no stop) and waits to be killed.
    let other = unsafe { libc::fork() };
    assert!(other >= 0, "fork");
    if other == 0 {
        unsafe {
            if libc::ptrace(libc::PTRACE_SEIZE, worker as libc::pid_t, 0, 0) != 0 {
                libc::_exit(1);
            }
            loop {
                libc::pause();
            }
        }
    }
    let other = KilledPid(other);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !thread_rows(pid)
        .iter()
        .any(|r| r.0 == worker && r.2 == i64::from(other.0))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "worker never seized: {:?}",
            thread_rows(pid)
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let out = within(
        &state,
        std::time::Duration::from_secs(20),
        call_tool("attach", json!({ "pid": pid }), &state),
    )
    .await
    .expect("attach returned");
    let rows = thread_rows(pid);
    drop(other);
    let err = out.expect_err("attach must fail with a worker it cannot trace");
    assert!(
        format!("{err:#}").contains(&format!("thread {worker} cannot be traced")),
        "{err:#}"
    );
    assert!(
        rows.iter().all(|r| r.0 == worker || r.2 == 0),
        "every other thread let go: {rows:?}"
    );
    target.runs_untraced();
}

/// Main waits for `go`, parks in `vfork` until its child reads a byte from stdin, then
/// prints `back` and bumps `counter` every 2 ms.
const LEADER_VFORK_COUNTER_FIXTURE: &str = r#"#include <stdio.h>
#include <unistd.h>

volatile int go;
volatile int counter;

int main(void) {
    char c;
    setvbuf(stdout, 0, _IOLBF, 0);
    printf("ready\n");
    while (!go)
        usleep(1000);
    if (vfork() == 0) {
        if (read(0, &c, 1) != 1) _exit(1);
        _exit(0);
    }
    printf("back\n");
    for (;;) {
        counter++;
        usleep(2000);
    }
}
"#;

/// A `LEADER_VFORK_COUNTER_FIXTURE` target attached with a write watchpoint on
/// `counter`, then detached while a timed-out `continue` left the leader in `vfork`:
/// the leader is still traced, its DR7 armed, queued to be detached at its next stop.
async fn detached_in_vfork_with_a_watchpoint(
    name: &str,
) -> (Arc<Mutex<AppState>>, PipedTarget, i32) {
    let (state, root) = pthread_state(name, "lvc", LEADER_VFORK_COUNTER_FIXTURE).await;
    let target = PipedTarget::spawn(&root, "lvc");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    bounded(&state, "attach", json!({ "pid": pid }), pid).await;
    bounded(
        &state,
        "set_breakpoint",
        json!({ "addr": "counter", "kind": "watch_write", "len": 4 }),
        pid,
    )
    .await;
    bounded(
        &state,
        "write_memory",
        json!({ "addr": "go", "data": "01000000" }),
        pid,
    )
    .await;
    let stop = bounded(&state, "continue", json!({ "timeout_ms": 500 }), pid).await;
    assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");
    let detached = bounded(&state, "detach", json!({}), pid).await;
    assert_eq!(detached["detach_pending_tids"], json!([pid]), "{detached}");
    (state, target, pid)
}

/// #613: a thread left traced by a detach (its `continue` timed out in `vfork`) is
/// detached at its next stop with its session's watchpoint disarmed: once the vfork
/// returns it runs on untraced, writing the watched word, and no SIGTRAP kills it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_pending_thread_is_let_go_with_its_watchpoints_disarmed() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (_state, mut target, _) = detached_in_vfork_with_a_watchpoint("detach-pending-dr7").await;
    target.release();
    target.expect_lines(&["back"]);
    target.runs_untraced();
    std::thread::sleep(std::time::Duration::from_millis(300));
    target.runs_untraced();
}

/// #613: a re-attach takes over the leader still queued from that detach. The old
/// session's watchpoint must not fire in the new one, nor kill the target after the
/// next detach.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adopted_leader_keeps_no_stale_watchpoint() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, mut target, pid) = detached_in_vfork_with_a_watchpoint("adopted-leader-dr7").await;
    let attach = tokio::spawn({
        let state = state.clone();
        async move { call_tool("attach", json!({ "pid": pid }), &state).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    target.release();
    tokio::time::timeout(std::time::Duration::from_secs(20), attach)
        .await
        .expect("attach returned once the vfork child exited")
        .unwrap()
        .expect("re-attach");
    assert!(
        thread_rows(pid).iter().all(|r| r.2 != 0),
        "{:?}",
        thread_rows(pid)
    );
    for _ in 0..3 {
        let stop = bounded(&state, "continue", json!({ "timeout_ms": 300 }), pid).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "timeout",
            "the old watchpoint fired: {stop}"
        );
    }
    bounded(&state, "detach", json!({}), pid).await;
    target.expect_lines(&["back"]);
    target.runs_untraced();
}

/// #613: a user's SIGSTOP (sent by another process) that a `continue` stops on is the
/// target's, not Petard's: `detach` delivers it, and the process stays stopped until
/// the user's SIGCONT.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_keeps_a_users_sigstop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("detach-user-sigstop", "mw", MULTI_WORKER_FIXTURE).await;
    let mut target = PipedTarget::spawn(&root, "mw");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    bounded(&state, "attach", json!({ "pid": pid }), pid).await;
    let cont = tokio::spawn({
        let state = state.clone();
        async move { call_tool("continue", json!({ "timeout_ms": 5000 }), &state).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // From another process: SIGSTOPs from this one are Petard's own.
    let sender = unsafe { libc::fork() };
    assert!(sender >= 0, "fork");
    if sender == 0 {
        unsafe { libc::_exit(libc::kill(pid, libc::SIGSTOP)) };
    }
    let mut sent = -1;
    unsafe { libc::waitpid(sender, &mut sent, 0) };
    assert_eq!(sent, 0, "kill -STOP from the helper");
    let stop = cont.await.unwrap().expect("continue");
    assert_eq!(stop["stop_reason"]["signal"], "SIGSTOP", "{stop}");
    bounded(&state, "detach", json!({}), pid).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let rows = thread_rows(pid);
        if rows.iter().all(|r| r.1 == 'T' && r.2 == 0) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the user's stop was lost: {rows:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    unsafe { libc::kill(pid, libc::SIGCONT) };
    target.runs_untraced();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_threads_reports_blocking_syscalls_in_a_deadlock() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-threads-blocked", "blocked", BLOCKED_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "blocked" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "all_parked" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");

    let listed = tool(&state, "list_threads", json!({})).await;
    let threads = listed["threads"].as_array().unwrap();
    let named = |name: &str| {
        threads
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("thread named {name}: {listed}"))
    };
    for t in threads {
        for key in ["cpu", "utime_ms", "stime_ms", "voluntary_ctxt_switches"] {
            assert!(t[key].is_u64(), "{key}: {t}");
        }
        assert!(text(&t["sig_blocked"]).starts_with("0x"), "{t}");
        assert!(t.get("unavailable").is_none(), "{t}");
    }

    // Main is on the breakpoint, not in a syscall.
    let main = threads.iter().find(|t| t["tid"] == pid).unwrap();
    assert!(main["syscall"].is_null(), "{main}");

    // Each deadlocked worker waits on the mutex the other holds.
    for (name, waits_on) in [("worker-ab", "lock_b"), ("worker-ba", "lock_a")] {
        let t = named(name);
        let sc = &t["syscall"];
        assert_eq!(sc["name"], "futex", "{t}");
        assert_eq!(sc["interrupted"], true, "{t}");
        assert_eq!(sc["futex"]["op_name"], "FUTEX_WAIT_PRIVATE", "{t}");
        assert!(
            text(&sc["futex"]["uaddr_location"]).starts_with(waits_on),
            "{t}"
        );
        let wchan = &t["wchan_before_stop"];
        assert!(wchan.is_null() || text(wchan).contains("futex"), "{t}");
    }

    let reader = named("reader");
    assert_eq!(reader["syscall"]["name"], "read", "{reader}");
    assert_eq!(reader["syscall"]["interrupted"], true, "{reader}");
    assert!(
        text(&reader["syscall"]["fd"]["target"]).starts_with("pipe:"),
        "{reader}"
    );
    let sleeper = named("sleeper");
    assert_eq!(sleeper["syscall"]["name"], "clock_nanosleep", "{sleeper}");
    assert_eq!(
        sleeper["syscall"]["restart"], "ERESTART_RESTARTBLOCK",
        "{sleeper}"
    );
    assert_eq!(sleeper["syscall"]["restarted"], false, "{sleeper}");
    let spinner = named("spinner");
    assert!(spinner["syscall"].is_null(), "{spinner}");

    // epoll_wait and recv with SO_RCVTIMEO return EINTR to the program instead of
    // restarting.
    let poller = named("poller");
    let sc = &poller["syscall"];
    assert!(text(&sc["name"]).starts_with("epoll_"), "{poller}");
    assert_eq!(sc["interrupted"], true, "{poller}");
    assert!(sc["restart"].is_null(), "{poller}");
    assert!(
        text(&sc["fd"]["target"]).starts_with("anon_inode:"),
        "{poller}"
    );
    let wchan = &poller["wchan_before_stop"];
    // The kernel symbol is `ep_poll` (fs/eventpoll.c); kernels that hide wchan give null.
    assert!(
        wchan.is_null() || ["epoll", "ep_poll"].iter().any(|s| text(wchan).contains(s)),
        "{poller}"
    );
    let receiver = named("receiver");
    let sc = &receiver["syscall"];
    assert_eq!(sc["name"], "recvfrom", "{receiver}");
    assert_eq!(sc["interrupted"], true, "{receiver}");
    assert!(sc["restart"].is_null(), "{receiver}");
    assert!(
        text(&sc["fd"]["target"]).starts_with("socket:"),
        "{receiver}"
    );

    // int 0x80 from a 64-bit thread: i386 numbers and registers.
    let reader32 = named("reader32");
    let sc = &reader32["syscall"];
    assert_eq!(sc["abi"], "i386", "{reader32}");
    assert_eq!(sc["nr"], 3, "{reader32}");
    assert_eq!(sc["name"], "read", "{reader32}");
    assert_eq!(sc["args"][2], 1, "{reader32}");
    assert!(text(&sc["fd"]["target"]).starts_with("pipe:"), "{reader32}");
    assert_eq!(reader["syscall"]["abi"], "x86_64", "{reader}");

    // After a resume the sleeper is in restart_syscall; it still reports its nanosleep.
    let first_sleep = sleeper["syscall"].clone();
    tool(&state, "set_breakpoint", json!({ "addr": "parked_again" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let listed = tool(&state, "list_threads", json!({})).await;
    let threads = listed["threads"].as_array().unwrap();
    let named = |name: &str| {
        threads
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("thread named {name}: {listed}"))
    };
    let sleeper = named("sleeper");
    let sc = &sleeper["syscall"];
    assert_eq!(sc["name"], "clock_nanosleep", "{sleeper}");
    assert_eq!(sc["nr"], first_sleep["nr"], "{sleeper}");
    assert_eq!(sc["args"], first_sleep["args"], "{sleeper}");
    assert_eq!(sc["restarted"], true, "{sleeper}");
    assert_eq!(sc["restart"], "ERESTART_RESTARTBLOCK", "{sleeper}");
    assert_eq!(named("worker-ab")["syscall"]["name"], "futex", "{listed}");
    assert!(named("poller")["syscall"]["restart"].is_null(), "{listed}");
    assert_eq!(named("reader32")["syscall"]["abi"], "i386", "{listed}");

    let reset = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        tool(&state, "reset", json!({})),
    )
    .await
    .expect("reset returned");
    assert_eq!(reset["ok"], true, "{reset}");
}

/// pc of every traced thread, and the threads holding an unreported stop.
async fn thread_pcs(state: &Arc<Mutex<AppState>>) -> (Vec<(i64, u64)>, Vec<(i64, u64, String)>) {
    let threads = tool(state, "list_threads", json!({})).await;
    let mut pcs = Vec::new();
    let mut held = Vec::new();
    for t in threads["threads"].as_array().unwrap() {
        let tid = t["tid"].as_i64().unwrap();
        let pc = t["pc"].as_u64().unwrap_or(0);
        pcs.push((tid, pc));
        if let Some(h) = t["held_stop"].as_str() {
            held.push((tid, pc, h.to_string()));
        }
    }
    (pcs, held)
}

/// Launch `spin` and leave one worker holding the trap of a breakpoint on `tick` (one
/// byte into it) while the other was reported. Returns state, leader, the holding tid,
/// `tick` and the breakpoint id.
async fn hold_a_tick_trap(name: &str) -> (Arc<Mutex<AppState>>, i64, i64, u64, Value) {
    let (state, _root) = pthread_state(name, "spin", SPIN_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "spin" })).await;
    let leader = launched["pid"].as_i64().unwrap();

    // First hit: one worker (x) stops on `tick`, rewound onto it.
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let x = stop["stop_reason"]["tid"].as_i64().unwrap();
    let tick = tool(&state, "get_regs", json!({})).await["regs"]["rip"]
        .as_u64()
        .unwrap();
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;

    // Walk the other worker (y) onto `tick` too, so both sit on it when it is re-planted.
    let (pcs, _) = thread_pcs(&state).await;
    let y = pcs
        .iter()
        .map(|(tid, _)| *tid)
        .find(|tid| *tid != x && *tid != leader)
        .expect("second worker is traced");
    tool(&state, "select_thread", json!({ "tid": y })).await;
    for _ in 0..500 {
        let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"]
            .as_u64()
            .unwrap();
        if rip == tick {
            break;
        }
        tool(&state, "step", json!({})).await;
    }
    let (pcs, _) = thread_pcs(&state).await;
    assert!(
        pcs.contains(&(x, tick)) && pcs.contains(&(y, tick)),
        "{pcs:?}"
    );

    // Re-plant: both execute the int3 at once. One is reported, the other holds its
    // SIGTRAP one byte into `tick`. (Rarely the second thread is stopped before its
    // int3; then keep going until a run leaves one held.)
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let mut held = Vec::new();
    for _ in 0..50 {
        let stop = cont(&state).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
        held = thread_pcs(&state).await.1;
        if !held.is_empty() {
            break;
        }
    }
    assert_eq!(
        held.len(),
        1,
        "one thread holds the breakpoint's trap: {held:?}"
    );
    let (h, pc, status) = held[0].clone();
    assert_eq!(pc, tick + 1, "{held:?}");
    assert!(status.contains("SIGTRAP"), "{status}");
    (state, leader, h, tick, bp["id"].clone())
}

/// Release the workers: the next stop is a clean exit, never a bare SIGTRAP.
async fn release_and_exit(state: &Arc<Mutex<AppState>>) {
    tool(
        state,
        "write_memory",
        json!({ "addr": "go", "data": "01000000" }),
    )
    .await;
    let exit = cont_to_exit(state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");
    let out = tool(state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "done\n", "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_breakpoint_rewinds_threads_holding_its_trap() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _, h, tick, bp) = hold_a_tick_trap("debug-threads-held-trap").await;

    // Removing the breakpoint rewinds the held thread and drops its stale trap.
    let removed = tool(&state, "remove_breakpoint", json!({ "id": bp })).await;
    assert_eq!(removed["rewound_threads"], json!([h]), "{removed}");
    let (pcs, held) = thread_pcs(&state).await;
    assert!(held.is_empty(), "{held:?}");
    assert!(pcs.contains(&(h, tick)), "{pcs:?}");
    release_and_exit(&state).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_on_a_thread_holding_a_trap_reports_that_hit_first() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _, h, tick, bp) = hold_a_tick_trap("debug-threads-held-step").await;

    // Stepping the holding thread reports its pending hit, rewound onto `tick`, instead
    // of single-stepping from one byte into the instruction.
    tool(&state, "select_thread", json!({ "tid": h })).await;
    let step = tool(&state, "step", json!({})).await;
    assert_eq!(step["stop_reason"]["kind"], "breakpoint", "{step}");
    assert_eq!(step["stop_reason"]["tid"].as_i64(), Some(h), "{step}");
    assert_eq!(step["stop_reason"]["breakpoint_id"], bp, "{step}");
    let (pcs, held) = thread_pcs(&state).await;
    assert!(held.is_empty(), "{held:?}");
    assert!(pcs.contains(&(h, tick)), "{pcs:?}");

    tool(&state, "remove_breakpoint", json!({ "id": bp })).await;
    release_and_exit(&state).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_rewinds_threads_holding_a_trap() {
    use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
    use nix::unistd::Pid;
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, leader, _, _, _) = hold_a_tick_trap("debug-threads-held-detach").await;

    // Release the workers, then let the target run free: the holding thread must
    // resume on `tick`, not one byte into it (which skips `push rbp` and crashes).
    tool(
        &state,
        "write_memory",
        json!({ "addr": "go", "data": "01000000" }),
    )
    .await;
    assert_eq!(tool(&state, "detach", json!({})).await["ok"], true);
    let pid = Pid::from_raw(leader as i32);
    let mut status = WaitStatus::StillAlive;
    for _ in 0..200 {
        status = waitpid(pid, Some(WaitPidFlag::WNOHANG)).expect("detached child");
        if status != WaitStatus::StillAlive {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(status, WaitStatus::Exited(pid, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_sent_during_breakpoint_step_off_is_reported() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = threads_state("debug-step-off-signal").await;
    let launched = tool(&state, "launch", json!({ "binary": "threads" })).await;
    let pid = launched["pid"].as_i64().unwrap() as i32;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let tid = hit["stop_reason"]["tid"].as_i64().unwrap() as i32;

    // Queued while the thread sits on the breakpoint, the signal is taken on the very
    // next resume: the single step that moves it off the restored `bump` instruction.
    let r = unsafe { libc::syscall(libc::SYS_tgkill, pid, tid, libc::SIGUSR1) };
    assert_eq!(r, 0, "tgkill");
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(
        reason["kind"], "signal",
        "reported, not delivered silently: {stop}"
    );
    assert_eq!(reason["signal"], "SIGUSR1", "{stop}");
    assert_eq!(reason["tid"].as_i64(), Some(tid as i64), "{stop}");
    // Held across the step-off retry: the siginfo is the one read when the stop was seen.
    assert_eq!(reason["siginfo"]["code_name"], "SI_TKILL", "{stop}");
    assert_eq!(
        reason["siginfo"]["sender_pid"].as_i64(),
        Some(std::process::id() as i64),
        "{stop}"
    );
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"]
        .as_u64()
        .unwrap();
    assert_ne!(
        Some(rip),
        bp["addr"].as_u64(),
        "the step-off finished, so this thread does not hit the breakpoint again"
    );

    // Continuing delivers it: SIGUSR1's default action ends the target (the other
    // worker may still hit `bump` first).
    let mut gone = cont(&state).await;
    if gone["stop_reason"]["kind"] == "breakpoint" {
        assert_ne!(
            gone["stop_reason"]["tid"].as_i64(),
            Some(tid as i64),
            "{gone}"
        );
        gone = cont(&state).await;
    }
    assert_eq!(gone["stop_reason"]["kind"], "exiting", "{gone}");
    assert_eq!(gone["stop_reason"]["signal"], "SIGUSR1", "{gone}");
    let gone = cont(&state).await;
    assert_eq!(gone["stop_reason"]["kind"], "signaled", "{gone}");
    assert_eq!(gone["stop_reason"]["signal"], "SIGUSR1", "{gone}");
}

// A pass-through signal (SIGCHLD) taken by the step-off must not leave the thread on the
// breakpoint with int3 re-armed: it would hit the same breakpoint again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pass_through_signal_during_step_off_does_not_repeat_the_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = threads_state("debug-step-off-sigchld").await;
    let launched = tool(&state, "launch", json!({ "binary": "threads" })).await;
    let pid = launched["pid"].as_i64().unwrap() as i32;
    tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let tid = hit["stop_reason"]["tid"].as_i64().unwrap() as i32;

    let r = unsafe { libc::syscall(libc::SYS_tgkill, pid, tid, libc::SIGCHLD) };
    assert_eq!(r, 0, "tgkill");
    let mut hits_by_tid = 0;
    let mut stop = cont(&state).await;
    while stop["stop_reason"]["kind"] == "breakpoint" {
        if stop["stop_reason"]["tid"].as_i64() == Some(tid as i64) {
            hits_by_tid += 1;
        }
        stop = cont(&state).await;
    }
    assert_eq!(hits_by_tid, 0, "the same hit was reported twice");
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");
}

/// The leader calls `bump` `ROUNDS` times while a worker keeps sending it bursts of
/// pass-through signals (handled, so they do not end it), the way the Go runtime's
/// SIGURG preemption does to a cgo program (#561). A short pause between bursts lets
/// the leader make progress under ptrace, where each signal is a stop.
/// `hits` counts the real calls; `handled` the handler runs (SIGUSR1 and SIGUSR2 too).
const STEP_OFF_STORM_FIXTURE: &str = r#"#include <pthread.h>
#include <signal.h>
#include <sys/syscall.h>
#include <unistd.h>
#define ROUNDS 200
volatile unsigned long hits;
volatile unsigned long handled;
volatile int leader;
volatile int done;
static void on_signal(int sig) {
    (void)sig;
    __atomic_add_fetch(&handled, 1, __ATOMIC_SEQ_CST);
}
__attribute__((noinline)) void bump(void) { hits += 1; }
static void *storm(void *arg) {
    static const int sigs[] = {SIGURG, SIGCHLD, SIGWINCH, SIGALRM};
    (void)arg;
    while (!done) {
        for (int i = 0; i < 4; i++) syscall(SYS_tgkill, getpid(), leader, sigs[i]);
        usleep(2000);
    }
    return NULL;
}
int main(void) {
    static const int sigs[] = {SIGURG, SIGCHLD, SIGWINCH, SIGALRM, SIGUSR1, SIGUSR2};
    struct sigaction sa = {0};
    pthread_t t;
    sa.sa_handler = on_signal;
    sa.sa_flags = SA_RESTART;
    for (int i = 0; i < 6; i++) sigaction(sigs[i], &sa, NULL);
    leader = (int)syscall(SYS_gettid);
    pthread_create(&t, NULL, storm, NULL);
    while (!handled) {
    }
    for (int i = 0; i < ROUNDS; i++) bump();
    done = 1;
    pthread_join(t, NULL);
    return 0;
}
"#;

// #561: pass-through signals taken by the step-off one after another (more than one
// pending at the stop) must not leave the thread on the breakpoint with int3 re-armed:
// the next `continue` would report the same hit again without `bump` having run. Each
// stop also gets two different ones queued for certain, besides the worker's bursts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_storm_during_step_off_never_repeats_a_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-step-off-storm", "storm", STEP_OFF_STORM_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "storm" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let (mut reported, mut handled) = (0u64, 0u64);
    let mut stop = cont(&state).await;
    while stop["stop_reason"]["kind"] == "breakpoint" {
        assert_eq!(stop["stop_reason"]["tid"].as_i64(), Some(pid), "{stop}");
        // Stopped on entry to `bump`: every earlier report was a call that ran.
        let hits = read_u64_at(&state, "hits").await;
        assert_eq!(
            hits, reported,
            "report {reported} repeats a hit: bump ran {hits} times; {stop}"
        );
        reported += 1;
        handled = read_u64_at(&state, "handled").await;
        for sig in [libc::SIGURG, libc::SIGCHLD] {
            let r = unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, sig) };
            assert_eq!(r, 0, "tgkill");
        }
        stop = cont(&state).await;
    }
    assert_eq!(reported, 200, "{stop}");
    assert!(handled > 200, "the signals ran their handler: {handled}");
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");
    assert_eq!(stop["stop_reason"]["exit_code"], 0, "{stop}");
}

// #561: two signals to report, both pending when the step-off starts. The first is
// held and reported; the second is not left to end the step-off on the breakpoint (int3
// back under the thread) but queued again and reported by the next `continue`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_reported_signal_during_step_off_does_not_repeat_the_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-off-two", "storm", STEP_OFF_STORM_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "storm" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    for sig in [libc::SIGUSR1, libc::SIGUSR2] {
        let r = unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, sig) };
        assert_eq!(r, 0, "tgkill");
    }
    let mut seen = Vec::new();
    let mut stop = cont(&state).await;
    while stop["stop_reason"]["kind"] == "signal" {
        assert_eq!(stop["stop_reason"]["tid"].as_i64(), Some(pid), "{stop}");
        let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
        assert_ne!(rip, bp["addr"].as_u64(), "the step-off finished: {stop}");
        seen.push(stop["stop_reason"]["signal"].as_str().unwrap().to_string());
        stop = cont(&state).await;
    }
    seen.sort();
    assert_eq!(seen, ["SIGUSR1", "SIGUSR2"], "both reported: {stop}");
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(
        read_u64_at(&state, "hits").await,
        1,
        "a new call, not the same hit: {stop}"
    );
    assert!(read_u64_at(&state, "handled").await > 0);
}

/// `bump` under an ITIMER_REAL of `argv[2]` µs (`timer`), the faulting `crash` caught by
/// a SIGSEGV handler that `siglongjmp`s back (`fault`), or plain calls of `bump`. Each
/// handled signal has its own counter.
const STEP_OFF_622_FIXTURE: &str = r#"#include <setjmp.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/time.h>
volatile unsigned long hits, c_usr1, c_urg, c_chld, c_segv, c_alrm;
static sigjmp_buf env;
static void on_sig(int sig) {
    switch (sig) {
    case SIGUSR1: c_usr1++; break;
    case SIGURG: c_urg++; break;
    case SIGCHLD: c_chld++; break;
    case SIGALRM: c_alrm++; break;
    case SIGSEGV: c_segv++; siglongjmp(env, 1);
    }
}
__attribute__((noinline)) void bump(void) { hits += 1; }
void crash(void);
__asm__(".text\n.globl crash\n.type crash,@function\ncrash:\n movl $1, 0\n ret\n.size crash,.-crash\n");
int main(int argc, char **argv) {
    static const int sigs[] = {SIGUSR1, SIGURG, SIGCHLD, SIGALRM, SIGSEGV};
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_sig;
    sa.sa_flags = SA_RESTART;
    for (int i = 0; i < 5; i++) sigaction(sigs[i], &sa, NULL);
    const char *mode = argc > 1 ? argv[1] : "plain";
    if (!strcmp(mode, "timer")) {
        long us = argc > 2 ? atol(argv[2]) : 100;
        struct itimerval it = {{0, us}, {0, us}};
        setitimer(ITIMER_REAL, &it, NULL);
        for (int i = 0; i < 20; i++) bump();
        struct itimerval off = {{0, 0}, {0, 0}};
        setitimer(ITIMER_REAL, &off, NULL);
        return 0;
    }
    if (!strcmp(mode, "fault")) {
        if (!sigsetjmp(env, 1)) crash();
        bump();
        return 0;
    }
    for (int i = 0; i < 3; i++) bump();
    return 0;
}
"#;

/// `SigBlk` of thread `tid` in `/proc`.
fn blocked_mask(tid: i64) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{tid}/status")).unwrap();
    let line = status
        .lines()
        .find_map(|l| l.strip_prefix("SigBlk:"))
        .expect("SigBlk");
    u64::from_str_radix(line.trim(), 16).unwrap()
}

// #622: an ITIMER_REAL faster than a step round trip refills the pending set on every
// step-off retry. Each step-off still runs `bump`'s first instruction (no hit reported
// twice), SIGALRM still reaches its handler, and the mask the retries block with is
// gone again at every stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timer_storm_never_exhausts_the_step_off() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-off-timer", "t622", STEP_OFF_622_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "t622", "args": ["timer", "50"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let mut reported = 0u64;
    let mut stop = cont(&state).await;
    while stop["stop_reason"]["kind"] == "breakpoint" {
        let hits = read_u64_at(&state, "hits").await;
        assert_eq!(
            hits, reported,
            "report {reported} repeats a hit: bump ran {hits} times; {stop}"
        );
        assert_eq!(
            blocked_mask(pid),
            0,
            "the step-off's block is undone: {stop}"
        );
        reported += 1;
        stop = cont(&state).await;
    }
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(reported, 20, "{stop}");
    assert!(read_u64_at(&state, "c_alrm").await > 0);
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");
    assert_eq!(stop["stop_reason"]["exit_code"], 0, "{stop}");
}

// #622: a SIGSTOP another process sends while the target sits on a breakpoint is taken
// by the step-off. It is reported once, as someone else's stop, and the step-off still
// runs the instruction: the next `continue` does not report the same hit again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreign_sigstop_during_step_off_does_not_repeat_the_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-off-fstop", "t622", STEP_OFF_622_FIXTURE).await;
    let pid = tool(&state, "launch", json!({ "binary": "t622" })).await["pid"]
        .as_i64()
        .unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let sent = std::process::Command::new("kill")
        .args(["-STOP", &pid.to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "signal", "{stop}");
    assert_eq!(stop["stop_reason"]["signal"], "SIGSTOP", "{stop}");
    assert_ne!(
        stop["stop_reason"]["siginfo"]["sender_pid"].as_i64(),
        Some(std::process::id() as i64),
        "someone else's: {stop}"
    );
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
    assert_ne!(rip, bp["addr"].as_u64(), "the step-off finished: {stop}");
    let mut reported = 1u64;
    let mut stop = cont(&state).await;
    while stop["stop_reason"]["kind"] == "breakpoint" {
        let hits = read_u64_at(&state, "hits").await;
        assert_eq!(hits, reported, "report {reported} repeats a hit: {stop}");
        reported += 1;
        stop = cont(&state).await;
    }
    assert_eq!(reported, 3, "{stop}");
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
}

// #622: the instruction under the breakpoint faults (caught, `siglongjmp`) while SIGUSR1
// and two pass-through signals are pending at the stop. The step-off holds SIGUSR1 and
// reports the fault; the fault keeps its own siginfo, SIGUSR1 is reported once with its
// sender and its handler runs exactly once, as do the others'.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fault_in_the_step_off_keeps_a_held_signal() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-off-fault", "t622", STEP_OFF_622_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "t622", "args": ["fault"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    let crash = tool(&state, "set_breakpoint", json!({ "addr": "crash" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    for sig in [libc::SIGUSR1, libc::SIGURG, libc::SIGCHLD] {
        let r = unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, sig) };
        assert_eq!(r, 0, "tgkill");
    }
    let mut seen = Vec::new();
    let mut stop = cont(&state).await;
    while stop["stop_reason"]["kind"] == "signal" {
        let reason = &stop["stop_reason"];
        let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
        match reason["signal"].as_str() {
            Some("SIGSEGV") => {
                assert_eq!(rip, crash["addr"].as_u64(), "{stop}");
                assert_eq!(reason["siginfo"]["code_name"], "SEGV_MAPERR", "{stop}");
                assert_eq!(reason["siginfo"]["addr"], 0, "{stop}");
            }
            Some("SIGUSR1") => {
                assert_eq!(
                    reason["siginfo"]["sender_pid"].as_i64(),
                    Some(std::process::id() as i64),
                    "{stop}"
                );
            }
            _ => panic!("{stop}"),
        }
        seen.push(reason["signal"].as_str().unwrap().to_string());
        stop = cont(&state).await;
    }
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{seen:?} {stop}");
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
    assert_ne!(
        rip,
        crash["addr"].as_u64(),
        "crash hit again: {seen:?} {stop}"
    );
    seen.sort();
    assert_eq!(seen, ["SIGSEGV", "SIGUSR1"], "{stop}");
    for counter in ["c_segv", "c_usr1", "c_urg", "c_chld"] {
        assert_eq!(read_u64_at(&state, counter).await, 1, "{counter}: {seen:?}");
    }
    assert_eq!(read_u64_at(&state, "hits").await, 0);
}

/// System call instructions under a breakpoint (#631): `do_getpid` (`syscall` at +5)
/// 30 times under a 50 µs ITIMER_REAL (`storm`, SA_RESTART), or one blocking `read` of
/// an empty pipe by `do_read` (`syscall` at +2) that only a signal ends, with a one-shot
/// 200 ms SIGALRM (`alarm`) or without (`read`). The handlers have no SA_RESTART
/// otherwise, so an interrupted `read` returns -EINTR into `read_ret`.
const STEP_OFF_631_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <signal.h>
#include <string.h>
#include <sys/time.h>
#include <unistd.h>
volatile unsigned long calls, c_usr1, c_alrm, read_ret, usr1_code, usr1_pid;
long do_getpid(void);
long do_read(int fd, void *buf, long n);
__asm__(".text\n.globl do_getpid\n.type do_getpid,@function\ndo_getpid:\n mov $39, %eax\n syscall\n ret\n.size do_getpid,.-do_getpid\n");
__asm__(".text\n.globl do_read\n.type do_read,@function\ndo_read:\n xor %eax, %eax\n syscall\n ret\n.size do_read,.-do_read\n");
static void on_sig(int sig, siginfo_t *si, void *uc) {
    (void)uc;
    if (sig == SIGALRM) c_alrm++;
    if (sig == SIGUSR1) {
        c_usr1++;
        usr1_code = (unsigned long)(long)si->si_code;
        usr1_pid = (unsigned long)si->si_pid;
    }
}
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "read";
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_sig;
    sa.sa_flags = SA_SIGINFO;
    if (!strcmp(mode, "storm")) sa.sa_flags |= SA_RESTART;
    sigaction(SIGUSR1, &sa, NULL);
    sigaction(SIGALRM, &sa, NULL);
    if (!strcmp(mode, "storm")) {
        struct itimerval it = {{0, 50}, {0, 50}};
        setitimer(ITIMER_REAL, &it, NULL);
        for (int i = 0; i < 30; i++) {
            do_getpid();
            calls++;
        }
        struct itimerval off = {{0, 0}, {0, 0}};
        setitimer(ITIMER_REAL, &off, NULL);
        return 0;
    }
    int p[2];
    char c;
    if (pipe(p)) return 9;
    if (!strcmp(mode, "alarm")) {
        struct itimerval once = {{0, 0}, {0, 200000}};
        setitimer(ITIMER_REAL, &once, NULL);
    }
    read_ret = (unsigned long)do_read(p[0], &c, 1);
    return 0;
}
"#;

/// -EINTR as `read_ret` holds it.
const EINTR_RET: u64 = (-(libc::EINTR as i64)) as u64;

// #631: a one-shot SIGALRM is pending at the stop on a blocking `read`'s `syscall`. The
// step-off takes it, gives it back to the kernel and runs the instruction only up to
// its syscall-entry stop, so `continue` does not wait in the step-off: the alarm then
// interrupts the `read` (EINTR) and its handler runs once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn syscall_step_off_keeps_a_pending_alarm_for_the_call() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-off-alarm", "t631", STEP_OFF_631_FIXTURE).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "t631", "args": ["alarm"] }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "do_read+2" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    // The alarm fires while the thread sits on the breakpoint.
    std::thread::sleep(std::time::Duration::from_millis(500));
    let stop = within(
        &state,
        std::time::Duration::from_secs(20),
        tool(&state, "continue", json!({ "timeout_ms": 10000 })),
    )
    .await
    .expect("continue returned");
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(read_u64_at(&state, "read_ret").await, EINTR_RET, "{stop}");
    assert_eq!(read_u64_at(&state, "c_alrm").await, 1, "{stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");
}

// #631: a signal to report is pending at the stop on a blocking `read`'s `syscall`. It
// is reported once, from its own stop after the call entered, with the siginfo it was
// sent with (`tgkill`: SI_TKILL, this process); its handler runs once and the `read`
// it interrupted returns EINTR. The hit is not reported again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn syscall_step_off_reports_a_pending_signal_once_with_its_siginfo() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-step-off-sysusr1", "t631", STEP_OFF_631_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "t631", "args": ["read"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "do_read+2" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let r = unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, libc::SIGUSR1) };
    assert_eq!(r, 0, "tgkill");
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "signal", "{stop}");
    assert_eq!(reason["signal"], "SIGUSR1", "{stop}");
    assert_eq!(reason["siginfo"]["code_name"], "SI_TKILL", "{stop}");
    assert_eq!(
        reason["siginfo"]["sender_pid"].as_i64(),
        Some(std::process::id() as i64),
        "{stop}"
    );
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
    assert_eq!(
        rip,
        bp["addr"].as_u64().map(|a| a + 2),
        "in the call: {stop}"
    );
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(read_u64_at(&state, "read_ret").await, EINTR_RET, "{stop}");
    assert_eq!(read_u64_at(&state, "c_usr1").await, 1);
    assert_eq!(
        read_u64_at(&state, "usr1_code").await,
        libc::SI_TKILL as i64 as u64
    );
    assert_eq!(
        read_u64_at(&state, "usr1_pid").await,
        u64::from(std::process::id())
    );
}

// #631: `step` from that stop instead. The step-off enters the call and the step goes on
// through it: the pending signal interrupts the `read`, the step ends past the
// `syscall`, and the signal is reported once, with its siginfo, on the next resume.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_over_a_syscall_breakpoint_with_a_pending_signal_enters_the_call() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-sysusr1", "t631", STEP_OFF_631_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "t631", "args": ["read"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "do_read+2" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let r = unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, libc::SIGUSR1) };
    assert_eq!(r, 0, "tgkill");
    let stop = within(
        &state,
        std::time::Duration::from_secs(20),
        tool(&state, "step", json!({})),
    )
    .await
    .expect("step returned");
    // A plain step past the call, which the pending signal interrupted (#636: a step).
    assert_eq!(stop["stop_reason"]["kind"], "step", "{stop}");
    assert_eq!(stop["stop_reason"]["signal"], "SIGTRAP", "{stop}");
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
    assert_eq!(rip, bp["addr"].as_u64().map(|a| a + 2), "{stop}");
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "signal", "{stop}");
    assert_eq!(reason["signal"], "SIGUSR1", "{stop}");
    assert_eq!(reason["siginfo"]["code_name"], "SI_TKILL", "{stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(read_u64_at(&state, "read_ret").await, EINTR_RET, "{stop}");
    assert_eq!(read_u64_at(&state, "c_usr1").await, 1);
}

// #631: a `syscall` under a breakpoint and a 50 µs ITIMER_REAL. Each step-off enters the
// call even though a signal is pending on every attempt, so each of the 30 calls is
// reported once (not once per retry bound), SIGALRM reaches its handler, and the
// block is gone again at every stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn syscall_step_off_under_a_timer_storm_reports_each_call_once() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-step-off-sysstorm", "t631", STEP_OFF_631_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "t631", "args": ["storm"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "do_getpid+5" })).await;
    let mut reported = 0u64;
    let mut stop = cont(&state).await;
    while stop["stop_reason"]["kind"] == "breakpoint" {
        let calls = read_u64_at(&state, "calls").await;
        assert_eq!(calls, reported, "report {reported} repeats a call: {stop}");
        assert_eq!(
            blocked_mask(pid),
            0,
            "the step-off's block is undone: {stop}"
        );
        reported += 1;
        stop = cont(&state).await;
    }
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(reported, 30, "{stop}");
    assert!(read_u64_at(&state, "c_alrm").await > 0);
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");
    assert_eq!(stop["stop_reason"]["exit_code"], 0, "{stop}");
}

/// Ends by `exit(3)` from `finish` (through a pointer, so the call is not the last
/// instruction of `finish` and its return address stays inside it), or as `argv[1]`
/// says: `abort`, `segv`, a raw `exit_group(5)`, `exit(300)`, `exit(3)` with two
/// parked workers (`threads`) or two workers blocked in `read` and `nanosleep`
/// (`mid_syscall`), a leader `pthread_exit` before a worker's `exit(9)`
/// (`leader_pthread_exit`, or `leader_gone_bump`: the worker calls `bump` first) or
/// the worker's own `pthread_exit` (`last_thread`), an
/// `execve` of `exit_group` from a worker (`exec_worker`), a forked child's `_exit(7)`
/// (`fork`), a vfork child that execs `sleep` (`vfork`, still running at the exit),
/// two workers ending together (`threads_exit_together`), the leader's `exit_group(5)`
/// through the ia32 `int 0x80` ABI (252) with a parked worker (`int80_exit_group`), or
/// `sleep` (1 s, then 3).
const EXIT_FIXTURE: &str = r#"#include <pthread.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
int last_words;
volatile int parked;
int fds[2];
pthread_barrier_t together;
void *park(void *arg) {
    (void)arg;
    __atomic_add_fetch(&parked, 1, __ATOMIC_SEQ_CST);
    for (;;) pause();
    return NULL;
}
void *block_read(void *arg) {
    char c;
    (void)arg;
    __atomic_add_fetch(&parked, 1, __ATOMIC_SEQ_CST);
    read(fds[0], &c, 1);
    return NULL;
}
void *block_sleep(void *arg) {
    struct timespec ts = {60, 0};
    (void)arg;
    __atomic_add_fetch(&parked, 1, __ATOMIC_SEQ_CST);
    nanosleep(&ts, NULL);
    return NULL;
}
void *exit_later(void *arg) {
    (void)arg;
    usleep(100000);
    exit(9);
}
__attribute__((noinline)) void bump(void) { last_words += 1; }
void *bump_then_exit(void *arg) {
    (void)arg;
    usleep(100000);
    bump();
    exit(9);
}
void *bump_then_return(void *arg) {
    (void)arg;
    usleep(100000);
    bump();
    return NULL;
}
void *bump_then_exec(void *arg) {
    (void)arg;
    usleep(100000);
    bump();
    execl("/proc/thread-self/exe", "exits", "exit", (char *)NULL);
    return NULL;
}
void *end_quietly(void *arg) {
    (void)arg;
    usleep(100000);
    pthread_exit(NULL);
}
void *exec_self(void *arg) {
    (void)arg;
    usleep(50000);
    execl("/proc/self/exe", "exits", "exit_group", (char *)NULL);
    return NULL;
}
void *exit_together(void *arg) {
    (void)arg;
    pthread_barrier_wait(&together);
    pthread_exit(NULL);
}
void (*volatile quit)(int) = exit;
__attribute__((noinline)) void finish(int code) {
    last_words = 0x600d;
    quit(code);
    last_words = 0;
}
int main(int argc, char **argv) {
    const char *how = argc > 1 ? argv[1] : "exit";
    pthread_t t[2];
    if (!strcmp(how, "abort")) abort();
    if (!strcmp(how, "segv")) *(volatile int *)0 = 0;
    if (!strcmp(how, "exit_group")) syscall(SYS_exit_group, 5);
    if (!strcmp(how, "exit300")) finish(300);
    if (!strcmp(how, "sleep")) sleep(1);
    if (!strcmp(how, "threads")) {
        for (int i = 0; i < 2; i++) pthread_create(&t[i], NULL, park, NULL);
        while (parked < 2) {
        }
    }
    if (!strcmp(how, "mid_syscall")) {
        pipe(fds);
        pthread_create(&t[0], NULL, block_read, NULL);
        pthread_create(&t[1], NULL, block_sleep, NULL);
        while (parked < 2) {
        }
        usleep(50000);
    }
    if (!strcmp(how, "leader_pthread_exit")) {
        pthread_create(&t[0], NULL, exit_later, NULL);
        pthread_exit(NULL);
    }
    if (!strcmp(how, "leader_gone_bump")) {
        pthread_create(&t[0], NULL, bump_then_exit, NULL);
        pthread_exit(NULL);
    }
    if (!strcmp(how, "join_bump")) {
        pthread_create(&t[0], NULL, bump_then_return, NULL);
        pthread_join(t[0], NULL);
        usleep(1500000);
    }
    if (!strcmp(how, "leader_gone_bump_exec")) {
        pthread_create(&t[0], NULL, bump_then_exec, NULL);
        pthread_exit(NULL);
    }
    if (!strcmp(how, "last_thread")) {
        pthread_create(&t[0], NULL, end_quietly, NULL);
        pthread_exit(NULL);
    }
    if (!strcmp(how, "exec_worker")) {
        pthread_create(&t[0], NULL, exec_self, NULL);
        pthread_join(t[0], NULL);
    }
    if (!strcmp(how, "fork")) {
        int st = 0;
        pid_t c = fork();
        if (c == 0) _exit(7);
        waitpid(c, &st, 0);
        finish(WIFEXITED(st) && WEXITSTATUS(st) == 7 ? 3 : 1);
    }
    if (!strcmp(how, "vfork")) {
        pid_t c = vfork();
        if (c == 0) {
            execl("/proc/self/exe", "exits", "sleep", (char *)NULL);
            _exit(127);
        }
    }
    if (!strcmp(how, "int80_exit_group")) {
        pthread_create(&t[0], NULL, park, NULL);
        while (parked < 1) {
        }
        __asm__ volatile("int $0x80" : : "a"(252), "b"(5) : "memory");
    }
    if (!strcmp(how, "threads_exit_together")) {
        pthread_barrier_init(&together, NULL, 2);
        for (int i = 0; i < 2; i++) pthread_create(&t[i], NULL, exit_together, NULL);
        for (int i = 0; i < 2; i++) pthread_join(t[i], NULL);
    }
    finish(3);
}
"#;

async fn launch_exits(state: &Arc<Mutex<AppState>>, how: &str, stop_at_exit: &str) -> i64 {
    let launched = tool(
        state,
        "launch",
        json!({ "binary": "exits", "args": [how], "stop_at_exit": stop_at_exit }),
    )
    .await;
    assert_eq!(launched["stop_at_exit"], stop_at_exit, "{launched}");
    launched["pid"].as_i64().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_at_exit_keeps_state_readable() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-stop-at-exit", "exits", EXIT_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "exits" })).await;
    assert_eq!(
        launched["stop_at_exit"], "process",
        "launch default: {launched}"
    );
    let pid = launched["pid"].as_i64().unwrap();

    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "exiting", "{stop}");
    assert_eq!(reason["exit_code"], 3, "{stop}");
    assert_eq!(reason["tid"].as_i64(), Some(pid), "{stop}");
    let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
    let syms: Vec<&str> = bt["frames"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["symbol"].as_str())
        .collect();
    let finish = syms
        .iter()
        .position(|s| *s == "finish")
        .unwrap_or_else(|| panic!("finish frame: {bt}"));
    assert_eq!(syms.get(finish + 1), Some(&"main"), "{syms:?}");
    assert!(
        syms[..finish]
            .iter()
            .any(|s| s.to_ascii_lowercase().contains("exit")),
        "exit above finish: {syms:?}"
    );
    let global = tool(
        &state,
        "read_memory",
        json!({ "addr": "last_words", "len": 4 }),
    )
    .await;
    assert_eq!(global["data_hex"], "0d600000", "{global}");
    {
        let app = state.lock().await;
        let node = app
            .session
            .ir
            .nodes
            .values()
            .find(|n| n.props.get("pid").and_then(Value::as_i64) == Some(pid))
            .expect("process node");
        let final_state = &node.props["final_state"];
        assert_eq!(final_state["exit_code"], 3, "{final_state}");
        assert_eq!(final_state["tid"].as_i64(), Some(pid), "{final_state}");
        assert!(final_state["pc"].is_u64(), "{final_state}");
    }

    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 3, "{exit}");

    // A fatal signal: first the signal stop, then the exit stop naming it.
    launch_exits(&state, "abort", "process").await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "signal", "{stop}");
    assert_eq!(stop["stop_reason"]["signal"], "SIGABRT", "{stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(stop["stop_reason"]["signal"], "SIGABRT", "{stop}");
    assert!(stop["stop_reason"]["exit_code"].is_null(), "{stop}");
    let gone = cont(&state).await;
    assert_eq!(gone["stop_reason"]["kind"], "signaled", "{gone}");
    assert_eq!(gone["stop_reason"]["signal"], "SIGABRT", "{gone}");

    // A raw exit_group never passes through libc's exit.
    launch_exits(&state, "exit_group", "process").await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(stop["stop_reason"]["exit_code"], 5, "{stop}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 5, "{exit}");

    let bad = call_tool(
        "launch",
        json!({ "binary": "exits", "stop_at_exit": "sometimes" }),
        &state,
    )
    .await;
    assert!(bad.unwrap_err().to_string().contains("stop_at_exit"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_at_exit_of_a_threaded_process_names_the_leader_once() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-stop-at-exit-threads", "exits", EXIT_FIXTURE).await;

    // The workers' own exit events never stop `continue`, and stepping the exiting
    // leader (reported only after every thread is reaped) does not hang.
    for finish_with in ["continue", "step"] {
        let pid = launch_exits(&state, "threads", "process").await;
        let stop = cont(&state).await;
        let reason = &stop["stop_reason"];
        assert_eq!(reason["kind"], "exiting", "{stop}");
        assert_eq!(reason["tid"].as_i64(), Some(pid), "{stop}");
        let exit = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            tool(&state, finish_with, json!({})),
        )
        .await
        .expect("returned");
        assert_eq!(
            exit["stop_reason"]["kind"], "exited",
            "{finish_with}: {exit}"
        );
        assert_eq!(exit["stop_reason"]["exit_code"], 3, "{exit}");
    }

    // `threads`: worker exits may stop too, but the process stop comes exactly once.
    let pid = launch_exits(&state, "threads", "threads").await;
    let mut kinds = Vec::new();
    while kinds.last().is_none_or(|k| k != "exited") && kinds.len() < 6 {
        let stop = cont(&state).await;
        if stop["stop_reason"]["kind"] == "thread_exiting" {
            assert_ne!(stop["stop_reason"]["tid"].as_i64(), Some(pid), "{stop}");
        }
        kinds.push(stop["stop_reason"]["kind"].as_str().unwrap().to_string());
    }
    let (last, before) = kinds.split_last().unwrap();
    assert_eq!(last, "exited", "{kinds:?}");
    assert_eq!(
        before.iter().filter(|k| *k == "exiting").count(),
        1,
        "{kinds:?}"
    );
    assert!(
        before
            .iter()
            .all(|k| k == "exiting" || k == "thread_exiting"),
        "{kinds:?}"
    );
}

/// The `kind`s `continue` reports until the process is gone (at most `max` stops),
/// with the tid and exit code of each.
async fn kinds_to_exit(state: &Arc<Mutex<AppState>>, max: usize) -> Vec<(String, i64, Value)> {
    let mut stops = Vec::new();
    while stops.len() < max {
        let stop = cont(state).await;
        let reason = &stop["stop_reason"];
        let kind = reason["kind"].as_str().unwrap_or_default().to_string();
        let done = kind == "exited" || kind == "signaled";
        stops.push((
            kind,
            reason["tid"].as_i64().unwrap_or(0),
            reason["exit_code"].clone(),
        ));
        if done {
            break;
        }
    }
    stops
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_at_the_exiting_stop_returns_and_launch_still_works() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-stop-at-exit-reset", "exits", EXIT_FIXTURE).await;
    // The process is already exiting, so the kernel drops reset's SIGKILL: every task
    // parked at its exit stop must be resumed, not waited on.
    for (mode, how) in [
        ("process", "mid_syscall"),
        ("threads", "mid_syscall"),
        ("process", "exit"),
    ] {
        let pid = launch_exits(&state, how, mode).await;
        let stop = cont(&state).await;
        assert_eq!(stop["stop_reason"]["kind"], "exiting", "{mode}: {stop}");
        assert_eq!(stop["stop_reason"]["tid"].as_i64(), Some(pid), "{stop}");
        let started = std::time::Instant::now();
        let reset = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tool(&state, "reset", json!({})),
        )
        .await
        .expect("reset at the exiting stop returned");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(4),
            "{mode}: reset took {:?}",
            started.elapsed()
        );
        assert_eq!(reset["killed"], json!([pid]), "{reset}");
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "{mode}: {pid} reaped"
        );
    }
    launch_exits(&state, "exit", "process").await;
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 3, "{exit}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_at_exit_names_the_thread_that_ends_the_process() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-stop-at-exit-who", "exits", EXIT_FIXTURE).await;

    // The leader's pthread_exit ends one thread, not the process: the only exit stop
    // is the worker's exit(9).
    let pid = launch_exits(&state, "leader_pthread_exit", "process").await;
    let stops = kinds_to_exit(&state, 4).await;
    assert_eq!(stops.len(), 2, "{stops:?}");
    assert_eq!(stops[0].0, "exiting", "{stops:?}");
    assert_ne!(stops[0].1, pid, "the worker ends the process: {stops:?}");
    assert_eq!(stops[0].2, 9, "{stops:?}");
    assert_eq!((stops[1].0.as_str(), &stops[1].2), ("exited", &json!(9)));

    // `threads`: the leader's own end is a thread_exiting stop, then the worker's.
    let pid = launch_exits(&state, "leader_pthread_exit", "threads").await;
    let stops = kinds_to_exit(&state, 5).await;
    let kinds: Vec<&str> = stops.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(kinds, ["thread_exiting", "exiting", "exited"], "{stops:?}");
    assert_eq!((stops[0].1, &stops[0].2), (pid, &json!(0)), "{stops:?}");
    assert_ne!(stops[1].1, pid, "{stops:?}");
    assert_eq!(stops[1].2, 9, "{stops:?}");

    // The last thread leaving ends the process too.
    let pid = launch_exits(&state, "last_thread", "process").await;
    let stops = kinds_to_exit(&state, 4).await;
    let kinds: Vec<&str> = stops.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(kinds, ["exiting", "exited"], "{stops:?}");
    assert_ne!(stops[0].1, pid, "{stops:?}");
    assert_eq!(stops[0].2, 0, "{stops:?}");

    // Two workers ending at the same moment: an exit stop seen while the other thread
    // is being stopped is held and reported, never lost.
    let pid = launch_exits(&state, "threads_exit_together", "threads").await;
    let stops = kinds_to_exit(&state, 6).await;
    let kinds: Vec<&str> = stops.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(
        kinds,
        ["thread_exiting", "thread_exiting", "exiting", "exited"],
        "{stops:?}"
    );
    assert!(stops[0].1 != pid && stops[1].1 != pid && stops[0].1 != stops[1].1);
    assert_eq!((stops[2].1, &stops[2].2), (pid, &json!(3)), "{stops:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_at_exit_through_exec_fork_vfork_and_odd_statuses() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-stop-at-exit-cases", "exits", EXIT_FIXTURE).await;

    // A worker execs: the threads execve kills are no process exit; the new image's
    // exit_group(5) is.
    let pid = launch_exits(&state, "exec_worker", "process").await;
    let stops = kinds_to_exit(&state, 4).await;
    let kinds: Vec<&str> = stops.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(kinds, ["exiting", "exited"], "{stops:?}");
    assert_eq!((stops[0].1, &stops[0].2), (pid, &json!(5)), "{stops:?}");
    assert_eq!(stops[1].2, 5, "{stops:?}");

    // A forked child's exit and a still-running vfork child are not this process.
    for how in ["fork", "vfork"] {
        let pid = launch_exits(&state, how, "process").await;
        let stops = kinds_to_exit(&state, 4).await;
        let kinds: Vec<&str> = stops.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(kinds, ["exiting", "exited"], "{how}: {stops:?}");
        assert_eq!(
            (stops[0].1, &stops[0].2),
            (pid, &json!(3)),
            "{how}: {stops:?}"
        );
        assert_eq!(stops[1].2, 3, "{how}: {stops:?}");
    }

    // exit(300) is reported as the kernel keeps it: 300 & 0xff.
    launch_exits(&state, "exit300", "process").await;
    let stops = kinds_to_exit(&state, 4).await;
    assert_eq!(stops[0].0, "exiting", "{stops:?}");
    assert_eq!(stops[0].2, 44, "{stops:?}");
    assert_eq!((stops[1].0.as_str(), &stops[1].2), ("exited", &json!(44)));

    // A core-dumping signal.
    launch_exits(&state, "segv", "process").await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGSEGV", "{stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(stop["stop_reason"]["signal"], "SIGSEGV", "{stop}");
    let gone = cont(&state).await;
    assert_eq!(gone["stop_reason"]["kind"], "signaled", "{gone}");
    assert_eq!(gone["stop_reason"]["signal"], "SIGSEGV", "{gone}");
}

/// Wait until `pid` (just spawned) sits in its `sleep`. `Command::spawn` returns once
/// the child's execve is past the point of no return, not once it is done. An attach
/// that lands mid-exec gets the legacy post-exec SIGTRAP (PTRACE_O_TRACEEXEC is not
/// set yet) as its first stop, so the attach's own SIGSTOP stays pending and is
/// reported later as an extra `signal` stop in the loader.
async fn wait_until_sleeping(pid: i32) {
    let sleeping = [libc::SYS_clock_nanosleep, libc::SYS_nanosleep].map(|n| n.to_string());
    let started = std::time::Instant::now();
    loop {
        let syscall = std::fs::read_to_string(format!("/proc/{pid}/syscall")).unwrap_or_default();
        let nr = syscall.split_whitespace().next().unwrap_or_default();
        if sleeping.iter().any(|s| s == nr) {
            return;
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "pid {pid} never reached its sleep: {syscall:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_detach_and_attach_around_the_exiting_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("debug-stop-at-exit-step", "exits", EXIT_FIXTURE).await;

    // step / step_over at the exit stop finish the exit, from the leader or a worker.
    for (how, tool_name, code) in [
        ("exit", "step", 3),
        ("exit", "step_over", 3),
        ("leader_pthread_exit", "step", 9),
    ] {
        launch_exits(&state, how, "process").await;
        let stop = cont(&state).await;
        assert_eq!(stop["stop_reason"]["kind"], "exiting", "{how}: {stop}");
        let exit = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            tool(&state, tool_name, json!({})),
        )
        .await
        .expect("returned");
        assert_eq!(
            exit["stop_reason"]["kind"], "exited",
            "{how} {tool_name}: {exit}"
        );
        assert_eq!(exit["stop_reason"]["exit_code"], code, "{exit}");
    }

    // Detached at the exit stop, the process ends with its own status for its parent.
    let pid = launch_exits(&state, "exit", "process").await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    tool(&state, "detach", json!({})).await;
    let started = std::time::Instant::now();
    let mut status = 0;
    loop {
        let r = unsafe { libc::waitpid(pid as i32, &mut status, libc::WNOHANG) };
        if r == pid as i32 {
            break;
        }
        assert!(r == 0, "waitpid {pid}: {r}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "detached process never ended"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 3,
        "{status:#x}"
    );

    // attach defaults to never; asked, it stops at the exit as launch does.
    for (asked, kinds) in [
        (None, vec!["exited"]),
        (Some("process"), vec!["exiting", "exited"]),
    ] {
        let mut child = std::process::Command::new(root.join("exits"))
            .arg("sleep")
            .current_dir(&root)
            .spawn()
            .expect("spawn exits");
        wait_until_sleeping(child.id() as i32).await;
        let mut args = json!({ "pid": child.id() as i64 });
        if let Some(mode) = asked {
            args["stop_at_exit"] = json!(mode);
        }
        let attached = tool(&state, "attach", args).await;
        assert_eq!(
            attached["stop_at_exit"],
            asked.unwrap_or("never"),
            "{attached}"
        );
        let stops = kinds_to_exit(&state, 4).await;
        let got: Vec<&str> = stops.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(got, kinds, "{asked:?}: {stops:?}");
        assert_eq!(stops.last().unwrap().2, 3, "{stops:?}");
        // Already reaped by the tracer: this only settles the handle.
        let _ = child.wait();
    }
}

/// Targets that never stop by themselves: `spin` busy-loops, `deadlock` parks two
/// threads in an ABBA mutex deadlock, `waitpid` blocks the parent on a child that
/// stopped itself (printing the child pid first). In uninterruptible sleep (`D`) for
/// `argv[2]` seconds, while a `vfork` child sleeps: the single-threaded `vfork` parent,
/// which then sleeps, and the worker of `vfork_worker`, whose leader spins.
const HANG_FIXTURE: &str = r#"#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
volatile unsigned long spins;
pthread_mutex_t a = PTHREAD_MUTEX_INITIALIZER, b = PTHREAD_MUTEX_INITIALIZER;
pthread_barrier_t both_hold_one;
__attribute__((noinline)) void spin(void) {
    for (;;) spins++;
}
void *lock_ab(void *arg) {
    (void)arg;
    pthread_mutex_lock(&a);
    pthread_barrier_wait(&both_hold_one);
    pthread_mutex_lock(&b);
    return NULL;
}
void vfork_and_wait(int secs) {
    pid_t child = vfork();
    if (child == 0) {
        sleep(secs);
        _exit(0);
    }
    waitpid(child, NULL, 0);
}
void *vforker(void *arg) {
    vfork_and_wait((int)(long)arg);
    return NULL;
}
void *lock_ba(void *arg) {
    (void)arg;
    pthread_mutex_lock(&b);
    pthread_barrier_wait(&both_hold_one);
    pthread_mutex_lock(&a);
    return NULL;
}
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "spin";
    if (!strcmp(mode, "deadlock")) {
        pthread_t t[2];
        pthread_barrier_init(&both_hold_one, NULL, 2);
        pthread_create(&t[0], NULL, lock_ab, NULL);
        pthread_create(&t[1], NULL, lock_ba, NULL);
        pthread_join(t[0], NULL);
    } else if (!strcmp(mode, "waitpid")) {
        pid_t child = fork();
        if (child == 0) {
            raise(SIGSTOP);
            _exit(0);
        }
        printf("child=%d\n", (int)child);
        fflush(stdout);
        waitpid(child, NULL, 0);
    } else if (!strcmp(mode, "vfork")) {
        vfork_and_wait(atoi(argv[2]));
        for (;;) sleep(1);
    } else if (!strcmp(mode, "vfork_worker")) {
        pthread_t t;
        pthread_create(&t, NULL, vforker, (void *)(long)atoi(argv[2]));
        spin();
    } else {
        spin();
    }
    return 0;
}
"#;

/// Run `name` and return its result and how long it took, in ms.
async fn timed(state: &Arc<Mutex<AppState>>, name: &str, args: Value) -> (Value, u64) {
    let started = std::time::Instant::now();
    let limit = std::time::Duration::from_secs(20);
    let out = within(state, limit, tool(state, name, args))
        .await
        .unwrap_or_else(|| panic!("{name} returned"));
    (out, started.elapsed().as_millis() as u64)
}

/// `continue {timeout_ms}` on a target that never stops by itself.
async fn cont_timeout(state: &Arc<Mutex<AppState>>, timeout_ms: u64) -> Value {
    let (stop, elapsed) = timed(state, "continue", json!({ "timeout_ms": timeout_ms })).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "timeout", "{stop}");
    assert_ne!(reason["stopped"], false, "{stop}");
    assert_eq!(reason["timeout_ms"].as_u64(), Some(timeout_ms), "{stop}");
    assert!(
        elapsed >= timeout_ms && elapsed < timeout_ms + 3000,
        "{elapsed} ms: {stop}"
    );
    stop
}

/// Every thread is in the timeout's `thread_summary`, and every thread is stopped.
async fn assert_all_threads_summarized(state: &Arc<Mutex<AppState>>, stop: &Value) {
    let listed = tool(state, "list_threads", json!({})).await;
    let tids = |v: &Value| -> Vec<i64> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|t| t["tid"].as_i64().unwrap())
            .collect()
    };
    let summary = &stop["stop_reason"]["thread_summary"];
    assert_eq!(tids(summary), tids(&listed["threads"]), "{stop}\n{listed}");
    for t in listed["threads"].as_array().unwrap() {
        assert_eq!(t["state"], "t", "traced stop: {listed}");
    }
}

/// The error a state-changing tool gives at an exit stop (#556).
async fn refused(state: &Arc<Mutex<AppState>>, name: &str, args: Value) -> String {
    let err = call_tool(name, args, state)
        .await
        .expect_err(&format!("{name} refused at the exit stop"));
    format!("{err:#}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_are_refused_at_the_exit_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-stop-at-exit-writes", "exits", EXIT_FIXTURE).await;

    // The process stop: no write can cancel the exit, so every one is refused and the
    // exit status stays 3. Reads still work.
    launch_exits(&state, "exit", "process").await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    let regs = tool(&state, "get_regs", json!({})).await;
    let rip = regs["regs"]["rip"].as_u64().expect("rip");
    for (name, args) in [
        ("force_return", json!({ "value": 0 })),
        ("set_regs", json!({ "regs": { "rax": 7 } })),
        (
            "write_memory",
            json!({ "addr": "last_words", "data": "00000000" }),
        ),
    ] {
        let err = refused(&state, name, args).await;
        assert!(
            err.contains("exiting stop") && err.contains("cannot be cancelled"),
            "{name}: {err}"
        );
    }
    let after = tool(&state, "get_regs", json!({})).await;
    assert_eq!(after["regs"]["rip"].as_u64(), Some(rip), "{after}");
    let global = tool(
        &state,
        "read_memory",
        json!({ "addr": "last_words", "len": 4 }),
    )
    .await;
    assert_eq!(global["data_hex"], "0d600000", "{global}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 3, "{exit}");

    // One thread's stop (`threads`): its registers are refused, but memory is shared
    // with the worker that lives on, so write_memory still works.
    let pid = launch_exits(&state, "leader_pthread_exit", "threads").await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "thread_exiting", "{stop}");
    assert_eq!(stop["stop_reason"]["tid"].as_i64(), Some(pid), "{stop}");
    for (name, args) in [
        ("force_return", json!({ "value": 0 })),
        ("set_regs", json!({ "regs": { "rax": 7 } })),
    ] {
        let err = refused(&state, name, args).await;
        assert!(
            err.contains(&format!("thread {pid} is at its exit stop")),
            "{name}: {err}"
        );
    }
    let wrote = tool(
        &state,
        "write_memory",
        json!({ "addr": "last_words", "data": "01000000" }),
    )
    .await;
    assert_eq!(wrote["ok"], true, "{wrote}");
    let stops = kinds_to_exit(&state, 4).await;
    let kinds: Vec<&str> = stops.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(kinds, ["exiting", "exited"], "{stops:?}");
    assert_eq!(stops[1].2, 9, "{stops:?}");
}

/// The leader's `pthread_exit` leaves it a zombie without memory while the worker runs
/// on (#570): every memory access, symbol lookup and int3 write goes through a thread
/// that still has it, up to the worker's `exit(9)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_stop_after_the_leader_pthread_exit_is_usable() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-leader-gone", "exits", EXIT_FIXTURE).await;
    let pid = launch_exits(&state, "leader_gone_bump", "process").await;
    tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "breakpoint", "{stop}");
    assert_ne!(reason["tid"].as_i64(), Some(pid), "{stop}");
    assert!(text(&reason["location"]).starts_with("bump"), "{stop}");
    let leader = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    assert!(leader.contains(") Z "), "the leader is a zombie: {leader}");

    let found = tool(&state, "lookup_symbol", json!({ "query": "last_words" })).await;
    assert!(found["addr"].is_u64(), "{found}");
    let wrote = tool(
        &state,
        "write_memory",
        json!({ "addr": "last_words", "data": "41000000" }),
    )
    .await;
    assert_eq!(wrote["ok"], true, "{wrote}");
    let read = tool(
        &state,
        "read_memory",
        json!({ "addr": "last_words", "len": 4 }),
    )
    .await;
    assert_eq!(read["data_hex"], "41000000", "{read}");
    let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
    assert_eq!(bt["frames"][0]["symbol"], "bump", "{bt}");
    assert_eq!(bt["frames"][1]["symbol"], "bump_then_exit", "{bt}");
    let info = tool(&state, "addr_info", json!({ "addr": "last_words" })).await;
    assert!(info.to_string().contains("last_words"), "{info}");

    // Popping `bump` reads the frame through the worker; it never increments.
    let popped = tool(&state, "force_return", json!({ "value": 0 })).await;
    assert_eq!(popped["ok"], true, "{popped}");

    let parked = tool(&state, "set_breakpoint", json!({ "addr": "park" })).await;
    let removed = tool(&state, "remove_breakpoint", json!({ "id": parked["id"] })).await;
    assert_eq!(removed["ok"], true, "{removed}");

    // `bump` stays armed: its int3 goes back in through the worker on the way out.
    let exiting = cont(&state).await;
    let reason = &exiting["stop_reason"];
    assert_eq!(reason["kind"], "exiting", "{exiting}");
    assert_ne!(reason["tid"].as_i64(), Some(pid), "{exiting}");
    assert!(reason["location"].is_string(), "{exiting}");
    let read = tool(
        &state,
        "read_memory",
        json!({ "addr": "last_words", "len": 4 }),
    )
    .await;
    assert_eq!(read["data_hex"], "41000000", "bump was popped: {read}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 9, "{exit}");
}

/// The human `/api/memory` view reads through the same live thread as the agent tools
/// once the leader is a zombie (#592): bytes come back without a hole, and the
/// registers are the stopped worker's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_view_reads_through_the_worker_after_the_leader_pthread_exit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-leader-gone-view", "exits", EXIT_FIXTURE).await;
    let pid = launch_exits(&state, "leader_gone_bump", "process").await;
    let bump = tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "breakpoint", "{stop}");
    let worker = reason["tid"].as_i64().expect("stop tid");
    assert_ne!(worker, pid, "{stop}");
    let leader = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    assert!(leader.contains(") Z "), "the leader is a zombie: {leader}");

    let found = tool(&state, "lookup_symbol", json!({ "query": "last_words" })).await;
    let addr = found["addr"].as_u64().expect("last_words addr");
    let wrote = tool(
        &state,
        "write_memory",
        json!({ "addr": "last_words", "data": "5a5aa5a5" }),
    )
    .await;
    assert_eq!(wrote["ok"], true, "{wrote}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["tid"].as_i64(), Some(worker), "{regs}");

    let view = state.lock().await.session.memory_view();
    let target = ("target", format!("pid:{pid}"));
    let (status, read) = view_get(
        &view,
        "/api/memory/read",
        &[
            target.clone(),
            ("addr", format!("0x{addr:x}")),
            ("len", "4".into()),
        ],
    );
    assert_eq!(status, 200, "{read}");
    assert_eq!(read["holes"], json!([]), "{read}");
    assert_eq!(read["bytes_hex"], "5a5aa5a5", "{read}");

    let (status, view_regs) = view_get(&view, "/api/memory/regs", &[target]);
    assert_eq!(status, 200, "{view_regs}");
    assert_eq!(view_regs["tid"].as_i64(), Some(worker), "{view_regs}");
    assert_eq!(view_regs["regs"]["rip"], regs["regs"]["rip"], "{view_regs}");
    assert_eq!(view_regs["regs"]["rsp"], regs["regs"]["rsp"], "{view_regs}");

    tool(&state, "remove_breakpoint", json!({ "id": bump["id"] })).await;
    let exiting = cont(&state).await;
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 9, "{exit}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn threads_mode_gives_no_stop_to_threads_killed_by_exit_group() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-stop-at-exit-killed", "exits", EXIT_FIXTURE).await;
    // The leader's exit_group kills two workers (blocked in a syscall, or parked): the
    // last of them to go is not a thread ending by itself and makes no stop (#556).
    for how in ["mid_syscall", "threads"] {
        let pid = launch_exits(&state, how, "threads").await;
        let stops = kinds_to_exit(&state, 5).await;
        let kinds: Vec<&str> = stops.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(kinds, ["exiting", "exited"], "{how}: {stops:?}");
        assert_eq!(
            (stops[0].1, &stops[0].2),
            (pid, &json!(3)),
            "{how}: {stops:?}"
        );
        assert_eq!(stops[1].2, 3, "{how}: {stops:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_at_exit_sees_the_ia32_exit_group() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-stop-at-exit-ia32", "exits", EXIT_FIXTURE).await;
    // exit_group through `int 0x80` is syscall 252, not 231. The image has no -m32
    // multilib, so a 64-bit leader takes the compat ABI itself; the parked worker keeps
    // it from being the last thread, which would end the process on its own (#556).
    for mode in ["process", "threads"] {
        let pid = launch_exits(&state, "int80_exit_group", mode).await;
        let stops = kinds_to_exit(&state, 4).await;
        let kinds: Vec<&str> = stops.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(kinds, ["exiting", "exited"], "{mode}: {stops:?}");
        assert_eq!(
            (stops[0].1, &stops[0].2),
            (pid, &json!(5)),
            "the leader ends the process: {mode}: {stops:?}"
        );
        assert_eq!(stops[1].2, 5, "{mode}: {stops:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_timeout_stops_a_spinning_and_a_deadlocked_target() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-continue-timeout", "hang", HANG_FIXTURE).await;

    tool(
        &state,
        "launch",
        json!({ "binary": "hang", "args": ["spin"] }),
    )
    .await;
    let refused = call_tool("continue", json!({ "timeout_ms": 5 }), &state).await;
    assert!(refused.is_err(), "timeout_ms below 10 is refused");
    let stop = cont_timeout(&state, 500).await;
    assert!(
        text(&stop["stop_reason"]["location"]).starts_with("spin+"),
        "{stop}"
    );
    assert_all_threads_summarized(&state, &stop).await;
    // The timeout's SIGSTOP was consumed: the next run is not cut short by it.
    let again = cont_timeout(&state, 300).await;
    assert!(
        text(&again["stop_reason"]["location"]).starts_with("spin+"),
        "{again}"
    );
    tool(&state, "reset", json!({})).await;

    tool(
        &state,
        "launch",
        json!({ "binary": "hang", "args": ["deadlock"] }),
    )
    .await;
    let stop = cont_timeout(&state, 500).await;
    assert_eq!(stop["stop_reason"]["threads"].as_u64(), Some(3), "{stop}");
    assert_all_threads_summarized(&state, &stop).await;
    let again = cont_timeout(&state, 200).await;
    assert_all_threads_summarized(&state, &again).await;
    tool(&state, "reset", json!({})).await;
}

// B-27 D2: the parent blocks in `waitpid` on a child that stopped itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_timeout_returns_while_the_parent_waits_on_a_stopped_child() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-continue-timeout-fork", "hang", HANG_FIXTURE).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "hang", "args": ["waitpid"] }),
    )
    .await;
    let stop = cont_timeout(&state, 500).await;
    assert_all_threads_summarized(&state, &stop).await;
    let printed = text(&stop["stop_reason"]["output"]["stdout"]["text"]).to_string();
    let child: i32 = printed
        .trim()
        .strip_prefix("child=")
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("child pid printed: {stop}"));
    tool(&state, "reset", json!({})).await;
    unsafe { libc::kill(child, libc::SIGKILL) };
}

fn proc_status(pid: i64, field: &str) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()?
        .lines()
        .find_map(|l| Some(l.strip_prefix(field)?.trim().to_string()))
}

// All-stop after the timeout SIGSTOP is bounded too: a worker in `D` (vfork parent) is
// reported in `unstopped_tids`, and the next `continue` collects its stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_timeout_is_bounded_by_a_thread_in_uninterruptible_sleep() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-continue-timeout-d", "hang", HANG_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "hang", "args": ["vfork_worker", "6"] }),
    )
    .await;
    let leader = launched["pid"].as_i64().unwrap();
    let (stop, elapsed) = timed(&state, "continue", json!({ "timeout_ms": 500 })).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "timeout", "{stop}");
    assert!(elapsed < 4000, "{elapsed} ms: {stop}");
    let unstopped = reason["unstopped_tids"].as_array().expect("unstopped_tids");
    assert_eq!(unstopped.len(), 1, "{stop}");
    assert_ne!(unstopped[0].as_i64(), Some(leader), "{stop}");
    let worker = reason["thread_summary"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["tid"] == unstopped[0])
        .unwrap_or_else(|| panic!("worker summarized: {stop}"));
    assert_eq!(worker["state"], "D", "{stop}");

    let (stop, elapsed) = timed(&state, "continue", json!({ "timeout_ms": 15000 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");
    assert!(
        stop["stop_reason"].get("unstopped_tids").is_none(),
        "{stop}"
    );
    assert!(
        elapsed < 10000,
        "collected once the vfork child exits: {elapsed} ms"
    );
    assert_all_threads_summarized(&state, &stop).await;
    tool(&state, "reset", json!({})).await;
}

// A target that never took the timeout SIGSTOP (`stopped: false`): `stop` gives up after
// the grace period, and `detach` leaves it running untraced once it leaves `D`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_after_an_unanswered_timeout_leaves_the_target_running_untraced() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-continue-timeout-detach", "hang", HANG_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "hang", "args": ["vfork", "9"] }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    let (stop, _) = timed(&state, "continue", json!({ "timeout_ms": 100 })).await;
    assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");
    assert_eq!(stop["stop_reason"]["stopped"], false, "{stop}");

    let (stopped, elapsed) = timed(&state, "stop", json!({})).await;
    assert!(elapsed < 4000, "stop is bounded: {elapsed} ms");
    assert_eq!(stopped["stop_reason"]["stopped"], false, "{stopped}");

    let detached = tool(&state, "detach", json!({})).await;
    assert_eq!(detached["detach_pending_tids"], json!([pid]), "{detached}");
    let started = std::time::Instant::now();
    loop {
        let tracer = proc_status(pid, "TracerPid:");
        let run_state = proc_status(pid, "State:").unwrap_or_default();
        if tracer.as_deref() == Some("0") && run_state.starts_with('S') {
            break;
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(15),
            "target still traced or stopped: TracerPid {tracer:?}, State {run_state}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
        libc::waitpid(pid as i32, std::ptr::null_mut(), 0);
    }
}

const NULL_DEREF_FIXTURE: &str = r#"__attribute__((noinline)) int deref(int *p) {
    return *p;
}
int main(void) { return deref(0); }
"#;

/// `NULL_DEREF_FIXTURE` in a worker thread while the main thread waits in `pthread_join`.
const WORKER_NULL_DEREF_FIXTURE: &str = r#"#include <pthread.h>
__attribute__((noinline)) int deref(int *p) {
    return *p;
}
void *worker(void *arg) { return (void *)(long)deref(arg); }
int main(void) {
    pthread_t t;
    pthread_create(&t, NULL, worker, NULL);
    pthread_join(t, NULL);
    return 0;
}
"#;

/// `NULL_DEREF_FIXTURE` with handlers: exit code 7 once SIGCHLD was delivered before
/// the SIGSEGV handler ran to its end, 8 otherwise.
const HANDLED_NULL_DEREF_FIXTURE: &str = r#"#include <signal.h>
#include <unistd.h>
static volatile sig_atomic_t got_chld;
static void on_chld(int s) { (void)s; got_chld = 1; }
static void on_segv(int s) { (void)s; _exit(got_chld ? 7 : 8); }
__attribute__((noinline)) int deref(int *p) {
    return *p;
}
int main(void) {
    signal(SIGCHLD, on_chld);
    signal(SIGSEGV, on_segv);
    return deref(0);
}
"#;

/// Build `src` as `nullderef`, launch it with a breakpoint on the faulting
/// `mov eax,[rax]` in `deref` and continue to that breakpoint. Returns the state, the
/// pid, the breakpoint address and the hit.
async fn null_deref_at_breakpoint(
    name: &str,
    src: &str,
) -> (Arc<Mutex<AppState>>, i32, u64, Value) {
    let (state, _root) = pthread_state(name, "nullderef", src).await;
    let launched = tool(&state, "launch", json!({ "binary": "nullderef" })).await;
    let pid = launched["pid"].as_i64().unwrap() as i32;
    let dis = tool(
        &state,
        "disassemble",
        json!({ "addr": "deref", "count": 12 }),
    )
    .await;
    let load = dis["instructions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["bytes"] == "8b 00")
        .unwrap_or_else(|| panic!("mov eax,[rax] in deref: {dis}"));
    let addr = u64::from_str_radix(text(&load["addr_hex"]).trim_start_matches("0x"), 16).unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": addr })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    (state, pid, addr, hit)
}

async fn assert_fault_stop_at(state: &Arc<Mutex<AppState>>, stop: &Value, addr: u64) {
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "signal", "reported, not delivered: {stop}");
    assert_eq!(reason["signal"], "SIGSEGV", "{stop}");
    let regs = tool(state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rip"].as_u64(), Some(addr), "{regs}");
    assert_eq!(regs["regs"]["rax"].as_u64(), Some(0), "{regs}");
}

/// The delivered fault ends the process: its exit stop (#490), then `signaled`.
async fn assert_killed_by_sigsegv(state: &Arc<Mutex<AppState>>, resume: &str) {
    let exiting = tool(state, resume, json!({})).await;
    assert_eq!(
        exiting["stop_reason"]["kind"], "exiting",
        "{resume}: {exiting}"
    );
    assert_eq!(exiting["stop_reason"]["signal"], "SIGSEGV", "{exiting}");
    let gone = tool(state, resume, json!({})).await;
    assert_eq!(gone["stop_reason"]["kind"], "signaled", "{gone}");
    assert_eq!(gone["stop_reason"]["signal"], "SIGSEGV", "{gone}");
}

// A fault in the instruction under a breakpoint, raised while stepping off it, is a stop
// at that instruction; the following resume delivers it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fault_while_stepping_off_a_breakpoint_is_reported() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for resume in ["continue", "step"] {
        let (state, _, addr, _) = null_deref_at_breakpoint(
            &format!("debug-step-off-fault-{resume}"),
            NULL_DEREF_FIXTURE,
        )
        .await;
        let fault = tool(&state, resume, json!({})).await;
        assert_fault_stop_at(&state, &fault, addr).await;
        assert_killed_by_sigsegv(&state, resume).await;
    }
}

// The same fault in a worker thread: delivering it ends the whole process, which is
// reported as such instead of failing to re-plant int3 in a dead process.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fault_while_stepping_off_a_breakpoint_in_a_worker_ends_the_process() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for resume in ["continue", "step"] {
        let (state, pid, addr, hit) = null_deref_at_breakpoint(
            &format!("debug-step-off-fault-worker-{resume}"),
            WORKER_NULL_DEREF_FIXTURE,
        )
        .await;
        let worker = hit["stop_reason"]["tid"].as_i64();
        assert_ne!(worker, Some(pid as i64), "{hit}");
        let fault = tool(&state, resume, json!({})).await;
        assert_eq!(fault["stop_reason"]["tid"].as_i64(), worker, "{fault}");
        assert_fault_stop_at(&state, &fault, addr).await;
        assert_killed_by_sigsegv(&state, resume).await;
    }
}

// A pass-through signal taken by the faulting step-off is delivered after the fault,
// not dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pass_through_signal_survives_a_fault_while_stepping_off() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid, addr, _) =
        null_deref_at_breakpoint("debug-step-off-fault-sigchld", HANDLED_NULL_DEREF_FIXTURE).await;
    let r = unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, libc::SIGCHLD) };
    assert_eq!(r, 0, "tgkill");
    let fault = cont(&state).await;
    assert_fault_stop_at(&state, &fault, addr).await;
    let end = cont_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
    assert_eq!(
        end["stop_reason"]["exit_code"], 7,
        "SIGCHLD delivered: {end}"
    );
}

/// One target per signal source, picked by `argv[1]`. `replace` reports which signal
/// its handler saw, with that signal's `si_code` and `si_pid`.
const SIGINFO_FIXTURE: &str = r#"#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
struct node { long pad[2]; int value; };
const int ro_value = 5;
static volatile sig_atomic_t seen, seen_code, seen_pid;
static void on_sig(int s, siginfo_t *si, void *ctx) {
    (void)ctx;
    seen = s;
    seen_code = si->si_code;
    seen_pid = si->si_pid;
}
__attribute__((noinline)) int read_field(struct node *n) { return n->value; }
__attribute__((noinline)) void write_ro(int *p) { *p = 1; }
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "";
    setvbuf(stdout, NULL, _IONBF, 0);
    if (!strcmp(mode, "null")) {
        int v = read_field(0);
        printf("survived %d\n", v != 12345);
        return 0;
    }
    if (!strcmp(mode, "rodata")) {
        write_ro((int *)&ro_value);
        return 0;
    }
    if (!strcmp(mode, "noncanon")) {
        *(volatile long *)0xdead000000000000UL = 1;
        return 0;
    }
    if (!strcmp(mode, "int3")) {
        __asm__ volatile("int3");
        printf("after int3\n");
        return 0;
    }
    if (!strcmp(mode, "handler")) {
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_sigaction = on_sig;
        sa.sa_flags = SA_SIGINFO;
        sigaction(SIGUSR1, &sa, NULL);
        raise(SIGUSR1);
        return 0;
    }
    if (!strcmp(mode, "tkill")) {
        pthread_kill(pthread_self(), SIGUSR1);
        return 0;
    }
    if (!strcmp(mode, "replace")) {
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_sigaction = on_sig;
        sa.sa_flags = SA_SIGINFO;
        sigaction(SIGUSR1, &sa, NULL);
        sigaction(SIGTERM, &sa, NULL);
        raise(SIGUSR1);
        printf("handled %s code=%d pid=%d\n",
               seen == SIGTERM ? "SIGTERM" : seen == SIGUSR1 ? "SIGUSR1" : "none",
               (int)seen_code, (int)seen_pid);
        return 0;
    }
    printf("idle\n");
    return 0;
}
"#;

/// Launch `sig` with `mode` in a fresh project and continue to its first stop.
async fn siginfo_stop(name: &str, mode: &str) -> (Arc<Mutex<AppState>>, i64, Value) {
    let (state, _root) = pthread_state(name, "sig", SIGINFO_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "sig", "args": [mode] })).await;
    let pid = launched["pid"].as_i64().unwrap();
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "signal", "{stop}");
    (state, pid, stop)
}

/// Address of the instruction after the one at rip.
async fn next_insn(state: &Arc<Mutex<AppState>>) -> u64 {
    let dis = tool(state, "disassemble", json!({ "addr": "$rip", "count": 2 })).await;
    let second = &dis["instructions"][1]["addr_hex"];
    u64::from_str_radix(text(second).trim_start_matches("0x"), 16)
        .unwrap_or_else(|_| panic!("second instruction: {dis}"))
}

// #488: a signal stop says who raised it and why; `continue {signal}` can drop a fault
// after the agent repaired it in memory, or hand the target a different signal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_stops_carry_siginfo_and_can_be_suppressed() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let me = std::process::id() as i64;

    // NULL->value: an unmapped address, the field offset.
    let (state, pid, stop) = siginfo_stop("debug-siginfo-null", "null").await;
    let si = &stop["stop_reason"]["siginfo"];
    assert_eq!(si["name"], "SIGSEGV", "{stop}");
    assert_eq!(si["code_name"], "SEGV_MAPERR", "{stop}");
    assert_eq!(si["addr"], 0x10, "{stop}");
    assert_eq!(si["addr_hex"], "0x10", "{stop}");
    assert!(si.get("sender_pid").is_none(), "{stop}");
    // Delivered as before when nothing else is asked.
    assert_killed_by_sigsegv(&state, "continue").await;

    // Repair in memory: skip the faulting load, drop the SIGSEGV, run to a clean exit.
    let (state, pid2, stop) = siginfo_stop("debug-siginfo-repair", "null").await;
    assert_ne!(pid, pid2);
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"]
        .as_u64()
        .unwrap();
    let next = next_insn(&state).await;
    assert!(next > rip, "{stop}");
    tool(&state, "set_regs", json!({ "regs": { "rip": next } })).await;
    let end = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        tool(&state, "continue", json!({ "signal": "suppress" })),
    )
    .await
    .expect("continue returned");
    // The repaired run ends: its exit stop (#490) carries the signal_action.
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    assert_eq!(end["stop_reason"]["exit_code"], 0, "{end}");
    assert_eq!(
        end["stop_reason"]["output"]["stdout"]["text"], "survived 1\n",
        "{end}"
    );
    let action = &end["signal_action"];
    assert_eq!(action["kind"], "signal_suppressed", "{end}");
    assert_eq!(action["signal"], "SIGSEGV", "{end}");
    assert_eq!(action["code_name"], "SEGV_MAPERR", "{end}");
    assert_eq!(action["addr"], 0x10, "{end}");
    assert_eq!(action["fault_pc"].as_u64(), Some(rip), "{end}");
    assert_eq!(action["pc"].as_u64(), Some(next), "{end}");
    {
        let app = state.lock().await;
        let id = crate::ir::IrGraph::stable_id(crate::ir::NodeKind::Process, &pid2.to_string());
        let node = app.session.ir.nodes.get(&id).expect("process node");
        let events = node.props.get("signal_events").cloned().unwrap_or_default();
        assert_eq!(events[0]["kind"], "signal_suppressed", "{events}");
        assert_eq!(events[0]["signo"], libc::SIGSEGV, "{events}");
    }
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");

    // A write to .rodata: mapped, but not writable.
    let (state, _, stop) = siginfo_stop("debug-siginfo-rodata", "rodata").await;
    let si = &stop["stop_reason"]["siginfo"];
    assert_eq!(si["code_name"], "SEGV_ACCERR", "{stop}");
    let ro = symbol_addr(&state, "ro_value").await;
    assert_eq!(si["addr"].as_u64(), Some(ro), "{stop}");
    tool(&state, "reset", json!({})).await;

    // kill() from another process: SI_USER with that process as the sender.
    let (state, _root) = pthread_state("debug-siginfo-kill", "sig", SIGINFO_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "sig" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGUSR1) }, 0, "kill");
    let stop = cont(&state).await;
    let si = &stop["stop_reason"]["siginfo"];
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    assert_eq!(si["code_name"], "SI_USER", "{stop}");
    assert_eq!(si["sender_pid"].as_i64(), Some(me), "{stop}");
    assert_eq!(
        si["sender_uid"].as_u64(),
        Some(unsafe { libc::getuid() } as u64),
        "{stop}"
    );
    assert!(si.get("addr").is_none(), "{stop}");
    // Dropped, SIGUSR1's default action (terminate) never runs.
    let end = tool(&state, "continue", json!({ "signal": "suppress" })).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    assert_eq!(end["stop_reason"]["output"]["stdout"]["text"], "idle\n");
    assert_eq!(end["signal_action"]["kind"], "signal_suppressed", "{end}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");

    // pthread_kill: tgkill from the target itself.
    let (state, pid, stop) = siginfo_stop("debug-siginfo-tkill", "tkill").await;
    let si = &stop["stop_reason"]["siginfo"];
    assert_eq!(si["code_name"], "SI_TKILL", "{stop}");
    assert_eq!(si["sender_pid"].as_i64(), Some(pid), "{stop}");
    // Dropped: the target runs on to its exit.
    let end = tool(&state, "continue", json!({ "signal": "suppress" })).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");

    // Replace: the target's handler sees SIGTERM, sent by Petard, instead of SIGUSR1.
    let (state, _, stop) = siginfo_stop("debug-siginfo-replace", "replace").await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    let end = tool(&state, "continue", json!({ "signal": "SIGTERM" })).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    assert_eq!(
        end["stop_reason"]["output"]["stdout"]["text"],
        format!("handled SIGTERM code={} pid={me}\n", libc::SI_USER),
        "{end}"
    );
    assert_eq!(end["signal_action"]["kind"], "signal_replaced", "{end}");
    assert_eq!(end["signal_action"]["replacement"], "SIGTERM", "{end}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
}

// SI_KERNEL faults and traps leave si_addr 0, and a ptrace notification holds a pid
// there: none of them report an `addr` that would read as a NULL dereference.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn siginfo_reports_no_addr_for_si_kernel_and_ptrace_notifications() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;

    // #GP from a non-canonical pointer: SIGSEGV SI_KERNEL.
    let (state, _, stop) = siginfo_stop("debug-siginfo-noncanon", "noncanon").await;
    let si = &stop["stop_reason"]["siginfo"];
    assert_eq!(si["name"], "SIGSEGV", "{stop}");
    assert_eq!(si["code_name"], "SI_KERNEL", "{stop}");
    assert!(si.get("addr").is_none(), "{stop}");
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"]
        .as_u64()
        .unwrap();
    let next = next_insn(&state).await;
    tool(&state, "set_regs", json!({ "regs": { "rip": next } })).await;
    let end = tool(&state, "continue", json!({ "signal": "suppress" })).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    let action = &end["signal_action"];
    assert_eq!(action["code_name"], "SI_KERNEL", "{end}");
    assert!(action["addr"].is_null(), "{end}");
    assert_eq!(action["fault_pc"].as_u64(), Some(rip), "{end}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");

    // The program's own int3: SIGTRAP SI_KERNEL, never pending, so `signal` is refused.
    let (state, _, stop) = siginfo_stop("debug-siginfo-int3", "int3").await;
    let si = &stop["stop_reason"]["siginfo"];
    assert_eq!(stop["stop_reason"]["signal"], "SIGTRAP", "{stop}");
    assert_eq!(si["code_name"], "SI_KERNEL", "{stop}");
    assert!(si.get("addr").is_none(), "{stop}");
    let err = call_tool("continue", json!({ "signal": "suppress" }), &state)
        .await
        .expect_err("nothing pending at a SIGTRAP stop");
    assert!(format!("{err:#}").contains("SIGTRAP"), "{err:#}");
    let end = cont(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    assert_eq!(
        end["stop_reason"]["output"]["stdout"]["text"],
        "after int3\n"
    );
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");

    // `step` from a signal stop into its handler: the kernel's ptrace notification.
    let (state, pid, stop) = siginfo_stop("debug-siginfo-handler", "handler").await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    let step = tool(&state, "step", json!({})).await;
    let si = &step["stop_reason"]["siginfo"];
    assert_eq!(step["stop_reason"]["kind"], "step", "{step}");
    assert_eq!(step["stop_reason"]["signal"], "SIGTRAP", "{step}");
    assert_eq!(si["code_name"], "PTRACE_NOTIFY", "{step}");
    assert_eq!(si["sender_pid"].as_i64(), Some(pid), "{step}");
    assert!(si.get("addr").is_none(), "{step}");
    tool(&state, "reset", json!({})).await;
}

// `signal` is checked before anything resumes: unknown names, the debugger's own
// signals, and a thread with no pending signal are refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_signal_argument_is_validated() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-siginfo-args", "sig", SIGINFO_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "sig" })).await;
    for (args, needle) in [
        (json!({ "signal": "SIGNOPE" }), "signal name"),
        (json!({ "signal": "SIGSTOP" }), "debugger's own"),
        (json!({ "signal": "suppress" }), "no pending signal"),
        (json!({ "signal": "SIGTERM" }), "no pending signal"),
    ] {
        let err = call_tool("continue", args.clone(), &state)
            .await
            .expect_err("refused");
        assert!(format!("{err:#}").contains(needle), "{args}: {err:#}");
    }
    let err = call_tool("step", json!({ "signal": "suppress" }), &state)
        .await
        .expect_err("refused");
    assert!(format!("{err:#}").contains("no pending signal"), "{err:#}");
    // Still stopped at the start: a plain continue runs it to the end.
    let end = cont_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "idle\n", "{out}");
}

/// #489: modes for `signal_policy`, `send_signal` and a SIGTRAP the program raises.
/// Every handler records the last siginfo; `ready` and `bp_site` are breakpoint sites.
const SIGNAL_POLICY_FIXTURE: &str = r#"#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
static volatile sig_atomic_t usr1s, alarms, pipes, traps;
static volatile int seen_code, seen_pid, seen_value;
static void on_sig(int sig, siginfo_t *si, void *ctx) {
    (void)ctx;
    seen_code = si->si_code;
    seen_pid = si->si_pid;
    seen_value = si->si_value.sival_int;
    if (sig == SIGALRM) alarms++;
    else if (sig == SIGPIPE) pipes++;
    else if (sig == SIGTRAP) traps++;
    else usr1s++;
}
static void handle(int sig) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_sig;
    sa.sa_flags = SA_SIGINFO;
    sigaction(sig, &sa, NULL);
}
__attribute__((noinline)) void ready(void) { __asm__ volatile("" ::: "memory"); }
__attribute__((noinline)) void bp_site(void) { __asm__ volatile("" ::: "memory"); }
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "";
    setvbuf(stdout, NULL, _IONBF, 0);
    if (!strcmp(mode, "alarm")) {
        handle(SIGALRM);
        alarm(1);
        while (!alarms)
            pause();
        printf("alarm handled code=%d\n", seen_code);
        return 0;
    }
    if (!strcmp(mode, "pipe")) {
        int fds[2];
        handle(SIGPIPE);
        if (pipe(fds))
            return 1;
        close(fds[0]);
        ssize_t n = write(fds[1], "x", 1);
        printf("write=%d %s handled=%d\n", (int)n,
               n < 0 && errno == EPIPE ? "EPIPE" : "?", (int)pipes);
        return 0;
    }
    if (!strcmp(mode, "usr1")) {
        handle(SIGUSR1);
        for (int want = 1; want <= 2; want++) {
            ready();
            while (usr1s < want)
                usleep(1000);
            printf("usr1 code=%d pid=%d value=%d\n", seen_code, seen_pid, seen_value);
        }
        return 0;
    }
    if (!strcmp(mode, "trap")) {
        handle(SIGTRAP);
        bp_site();
        raise(SIGTRAP);
        printf("trap handled=%d code=%d\n", (int)traps, seen_code);
        bp_site();
        printf("done\n");
        return 0;
    }
    return 0;
}
"#;

/// Launch `SIGNAL_POLICY_FIXTURE` with `mode` in a fresh project.
async fn signal_policy_target(name: &str, mode: &str) -> (Arc<Mutex<AppState>>, i64) {
    let (state, _root) = pthread_state(name, "sigpol", SIGNAL_POLICY_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "sigpol", "args": [mode] }),
    )
    .await;
    (state, launched["pid"].as_i64().unwrap())
}

/// The IR process node of `pid`: its `signal_events` and `signal_policy`.
async fn process_signal_props(state: &Arc<Mutex<AppState>>, pid: i64) -> (Value, Value) {
    let app = state.lock().await;
    let id = crate::ir::IrGraph::stable_id(crate::ir::NodeKind::Process, &pid.to_string());
    let node = app.session.ir.nodes.get(&id).expect("process node");
    (
        node.props.get("signal_events").cloned().unwrap_or_default(),
        node.props.get("signal_policy").cloned().unwrap_or_default(),
    )
}

fn table_row<'a>(out: &'a Value, signal: &str) -> &'a Value {
    out["table"]
        .as_array()
        .and_then(|t| t.iter().find(|r| r["signal"] == signal))
        .unwrap_or_else(|| panic!("{signal} in {out}"))
}

// #489 acceptance: a configurable stop/pass table, a send-signal tool, and delivery of
// a SIGTRAP the program raises itself (with breakpoints still stopping as breakpoints).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_policy_send_signal_and_program_sigtrap() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let me = std::process::id() as i64;

    // SIGALRM passes through by default; with stop=true, alarm(1) stops continue.
    let (state, pid) = signal_policy_target("debug-sigpol-alarm", "alarm").await;
    let read = tool(&state, "signal_policy", json!({})).await;
    assert_eq!(table_row(&read, "SIGALRM")["stop"], false, "{read}");
    assert_eq!(read["changes"], json!({}), "{read}");
    assert!(read.get("changed").is_none(), "{read}");
    let set = tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGALRM"], "stop": true }),
    )
    .await;
    assert_eq!(
        set["changed"],
        json!([{ "signal": "SIGALRM", "signo": libc::SIGALRM, "stop": true, "pass": true }]),
        "{set}"
    );
    let row = table_row(&set, "SIGALRM");
    assert_eq!(
        (row["stop"].clone(), row["default"].clone()),
        (json!(true), json!(false))
    );
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "signal", "{stop}");
    assert_eq!(reason["signal"], "SIGALRM", "{stop}");
    assert_eq!(reason["siginfo"]["code_name"], "SI_KERNEL", "{stop}");
    // Delivered on the next continue: the handler runs.
    let end = cont(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(
        out["stdout"]["text"],
        format!("alarm handled code={}\n", libc::SI_KERNEL),
        "{out}"
    );
    let (events, policy) = process_signal_props(&state, pid).await;
    assert_eq!(policy, json!({ "SIGALRM": { "stop": true, "pass": true } }));
    assert_eq!(
        events,
        json!([{ "kind": "signal_policy", "signals": ["SIGALRM"], "stop": true }])
    );
    tool(&state, "reset", json!({})).await;

    // SIGPIPE stops by default; with stop=false pass=true the handler takes it and
    // write gets EPIPE without a stop. A new launch starts from the default table.
    let (state, _) = signal_policy_target("debug-sigpol-pipe", "pipe").await;
    let read = tool(&state, "signal_policy", json!({})).await;
    assert_eq!(table_row(&read, "SIGALRM")["stop"], false, "{read}");
    assert_eq!(table_row(&read, "SIGPIPE")["stop"], true, "{read}");
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["PIPE"], "stop": false, "pass": true }),
    )
    .await;
    let end = cont(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "write=-1 EPIPE handled=1\n", "{out}");
    tool(&state, "reset", json!({})).await;
    // pass=false too: dropped, the handler never runs, write still fails with EPIPE.
    let (state, _) = signal_policy_target("debug-sigpol-pipe-drop", "pipe").await;
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGPIPE"], "stop": false, "pass": false }),
    )
    .await;
    let end = cont(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "write=-1 EPIPE handled=0\n", "{out}");
    tool(&state, "reset", json!({})).await;

    // send_signal while stopped at a breakpoint: queued; the next continue reports it
    // from Petard's pid, the one after delivers it to the handler.
    let (state, pid) = signal_policy_target("debug-sigpol-send", "usr1").await;
    tool(&state, "set_breakpoint", json!({ "addr": "ready" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let sent = tool(&state, "send_signal", json!({ "signal": "SIGUSR1" })).await;
    assert_eq!(
        sent["status"], "queued; delivered on next continue",
        "{sent}"
    );
    assert_eq!(sent["directed"], "process", "{sent}");
    assert_eq!(sent["code_name"], "SI_USER", "{sent}");
    assert_eq!(sent["sender_pid"].as_i64(), Some(me), "{sent}");
    assert_eq!(sent["blocked"], false, "{sent}");
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "signal", "{stop}");
    assert_eq!(reason["signal"], "SIGUSR1", "{stop}");
    assert_eq!(reason["tid"].as_i64(), Some(pid), "{stop}");
    assert_eq!(reason["siginfo"]["code_name"], "SI_USER", "{stop}");
    assert_eq!(reason["siginfo"]["sender_pid"].as_i64(), Some(me), "{stop}");
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(
        out["stdout"]["text"],
        format!("usr1 code={} pid={me} value=0\n", libc::SI_USER),
        "{out}"
    );
    // To the thread, with a value: SI_QUEUE through rt_tgsigqueueinfo.
    let sent = tool(
        &state,
        "send_signal",
        json!({ "signal": "usr1", "tid": pid, "value": 42 }),
    )
    .await;
    assert_eq!(sent["directed"], "thread", "{sent}");
    assert_eq!(sent["code_name"], "SI_QUEUE", "{sent}");
    let stop = cont(&state).await;
    let si = &stop["stop_reason"]["siginfo"];
    assert_eq!(si["code_name"], "SI_QUEUE", "{stop}");
    assert_eq!(si["value"], 42, "{stop}");
    assert_eq!(si["sender_pid"].as_i64(), Some(me), "{stop}");
    let end = cont(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    let out = tool(&state, "read_output", json!({})).await;
    assert!(
        text(&out["stdout"]["text"])
            .ends_with(&format!("usr1 code={} pid={me} value=42\n", libc::SI_QUEUE)),
        "{out}"
    );
    let (events, _) = process_signal_props(&state, pid).await;
    let sent: Vec<&Value> = events
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "signal_sent")
        .collect();
    assert_eq!(sent.len(), 2, "{events}");
    assert_eq!(sent[0]["signal"], "SIGUSR1", "{events}");
    assert!(sent[0]["tid"].is_null(), "{events}");
    assert_eq!(sent[1]["tid"].as_i64(), Some(pid), "{events}");
    assert_eq!(sent[1]["value"], 42, "{events}");
    tool(&state, "reset", json!({})).await;

    // raise(SIGTRAP) with a handler: reported as a signal and delivered; the int3
    // breakpoints around it still stop as breakpoints.
    let (state, pid) = signal_policy_target("debug-sigpol-trap", "trap").await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "bp_site" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    assert_eq!(hit["stop_reason"]["breakpoint_id"], bp["id"], "{hit}");
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "signal", "{stop}");
    assert_eq!(reason["signal"], "SIGTRAP", "{stop}");
    assert_eq!(reason["siginfo"]["code_name"], "SI_TKILL", "{stop}");
    assert_eq!(
        reason["siginfo"]["sender_pid"].as_i64(),
        Some(pid),
        "{stop}"
    );
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    assert_eq!(hit["stop_reason"]["breakpoint_id"], bp["id"], "{hit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(
        out["stdout"]["text"],
        format!("trap handled=1 code={}\n", libc::SI_TKILL),
        "{out}"
    );
    let end = cont(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exiting", "{end}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert!(text(&out["stdout"]["text"]).ends_with("done\n"), "{out}");
}

// #489: a pass=false signal is dropped on resume; an explicit `continue {signal}` wins.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_policy_pass_false_drops_unless_continue_says_deliver() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid) = signal_policy_target("debug-sigpol-nopass", "usr1").await;
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGUSR1"], "pass": false }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "ready" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let sent = tool(&state, "send_signal", json!({ "signal": "SIGUSR1" })).await;
    assert!(text(&sent["status"]).contains("dropped"), "{sent}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "signal", "{stop}");
    // "deliver" overrides pass=false for this stop: the handler runs.
    let hit = tool(
        &state,
        "continue",
        json!({ "signal": "deliver", "timeout_ms": 20000 }),
    )
    .await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    assert_eq!(hit["signal_action"]["kind"], "signal_delivered", "{hit}");
    assert_eq!(hit["signal_action"]["signal"], "SIGUSR1", "{hit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert!(text(&out["stdout"]["text"]).starts_with("usr1 "), "{out}");
    // Without `signal` the policy drops it: the target waits on, never handling it.
    tool(
        &state,
        "send_signal",
        json!({ "signal": "SIGUSR1", "tid": pid }),
    )
    .await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "signal", "{stop}");
    let waited = tool(&state, "continue", json!({ "timeout_ms": 1500 })).await;
    assert_eq!(waited["stop_reason"]["kind"], "timeout", "{waited}");
    assert!(waited.get("signal_action").is_none(), "{waited}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(
        text(&out["stdout"]["text"]).matches("usr1 ").count(),
        1,
        "{out}"
    );
    let (_, policy) = process_signal_props(&state, pid).await;
    assert_eq!(
        policy,
        json!({ "SIGUSR1": { "stop": true, "pass": false } })
    );
    tool(&state, "reset", json!({})).await;
}

// #489: `signal_policy` and `send_signal` refuse what they cannot do, before anything
// changes or is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_policy_and_send_signal_validate_arguments() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid) = signal_policy_target("debug-sigpol-args", "usr1").await;
    for (name, args, needle) in [
        (
            "signal_policy",
            json!({ "signals": ["SIGKILL"], "stop": true }),
            "SIGKILL",
        ),
        (
            "signal_policy",
            json!({ "signals": ["SIGSTOP"], "pass": true }),
            "SIGSTOP",
        ),
        (
            "signal_policy",
            json!({ "signals": ["SIGTRAP"], "stop": false }),
            "SIGTRAP",
        ),
        (
            "signal_policy",
            json!({ "signals": ["SIGNOPE"], "stop": true }),
            "SIGNOPE",
        ),
        (
            "signal_policy",
            json!({ "signals": ["SIGUSR1"] }),
            "stop and/or pass",
        ),
        (
            "signal_policy",
            json!({ "stop": true }),
            "signals is required",
        ),
        (
            "signal_policy",
            json!({ "signals": ["SIGSEGV"], "stop": false, "pass": false }),
            "forever",
        ),
        ("send_signal", json!({ "signal": "SIGSTOP" }), "stop"),
        ("send_signal", json!({ "signal": "SIGKILL" }), "reset"),
        (
            "send_signal",
            json!({ "signal": "SIGUSR1", "tid": 1 }),
            "list_threads",
        ),
        ("send_signal", json!({}), "signal required"),
    ] {
        let err = call_tool(name, args.clone(), &state)
            .await
            .expect_err("refused");
        assert!(
            format!("{err:#}").contains(needle),
            "{name} {args}: {err:#}"
        );
    }
    // Nothing was changed or recorded.
    let read = tool(&state, "signal_policy", json!({})).await;
    assert_eq!(read["changes"], json!({}), "{read}");
    let (events, _) = process_signal_props(&state, pid).await;
    assert!(events.is_null(), "{events}");
    // Nothing was sent: the target runs to its first `ready` and waits there.
    let waited = tool(&state, "continue", json!({ "timeout_ms": 500 })).await;
    assert_eq!(waited["stop_reason"]["kind"], "timeout", "{waited}");
    tool(&state, "reset", json!({})).await;
}

/// Spins until `go`, then raises SIGTRAP; its handler prints `trap`.
const DETACH_TRAP_FIXTURE: &str = r#"#include <signal.h>
#include <unistd.h>
volatile int go;
static volatile sig_atomic_t traps;
static void on_trap(int sig) { (void)sig; traps++; }
int main(void) {
    signal(SIGTRAP, on_trap);
    if (write(1, "ready\n", 6) != 6) return 1;
    while (!go)
        ;
    raise(SIGTRAP);
    if (traps && write(1, "trap\n", 5) != 5) return 1;
    for (;;)
        usleep(2000);
}
"#;

// #489: a program-raised SIGTRAP pending at `detach` is the target's: it goes with the
// detach (its handler runs), not dropped as the debugger's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_delivers_a_program_raised_sigtrap() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("detach-program-trap", "dtrap", DETACH_TRAP_FIXTURE).await;
    let mut target = PipedTarget::spawn(&root, "dtrap");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    bounded(&state, "attach", json!({ "pid": pid }), pid).await;
    bounded(
        &state,
        "write_memory",
        json!({ "addr": "go", "data": "01000000" }),
        pid,
    )
    .await;
    let stop = bounded(&state, "continue", json!({ "timeout_ms": 10000 }), pid).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "signal", "{stop}");
    assert_eq!(reason["signal"], "SIGTRAP", "{stop}");
    assert_eq!(reason["siginfo"]["code_name"], "SI_TKILL", "{stop}");
    bounded(&state, "detach", json!({}), pid).await;
    target.expect_lines(&["trap"]);
    target.runs_untraced();
}

/// #617 (tester): handlers count SIGUSR1 and SIGCHLD; `ready` is the breakpoint site.
const ADV617B: &str = r#"#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
static volatile sig_atomic_t usr1s, chlds;
static void on_usr1(int s) { (void)s; usr1s++; }
static void on_chld(int s) { (void)s; chlds++; }
__attribute__((noinline)) void ready(void) { __asm__ volatile("" ::: "memory"); }
int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    signal(SIGUSR1, on_usr1);
    signal(SIGCHLD, on_chld);
    ready();
    for (int i = 0; i < 300 && !usr1s; i++) usleep(1000);
    printf("usr1=%d chld=%d\n", (int)usr1s, (int)chlds);
    return 0;
}
"#;

// #617: a stop signal held by a breakpoint step-off while a pass-through signal
// (SIGCHLD) taken by the same step-off waits for the resume. `continue {signal}` acts on
// the reported signal (and `"deliver"` overrides its pass=false), and the pass-through
// signal is never lost: it is queued again. Also with pass=true and no `signal`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t617_deliver_after_step_off_with_quiet_signal_pending() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for (action, pass, want, acted_on) in [
        ("deliver", false, "usr1=1 chld=1", Some("signal_delivered")),
        (
            "suppress",
            false,
            "usr1=0 chld=1",
            Some("signal_suppressed"),
        ),
        ("", true, "usr1=1 chld=1", None),
    ] {
        let name = format!("t617-wh-{action}-{pass}");
        let (state, _root) = pthread_state(&name, "advb", ADV617B).await;
        tool(&state, "launch", json!({ "binary": "advb" })).await;
        tool(
            &state,
            "signal_policy",
            json!({ "signals": ["SIGUSR1"], "pass": pass }),
        )
        .await;
        tool(&state, "set_breakpoint", json!({ "addr": "ready" })).await;
        let hit = cont(&state).await;
        assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
        tool(&state, "send_signal", json!({ "signal": "SIGCHLD" })).await;
        tool(&state, "send_signal", json!({ "signal": "SIGUSR1" })).await;
        let r = cont(&state).await;
        assert_eq!(r["stop_reason"]["signal"], "SIGUSR1", "{r}");
        let mut args = json!({ "timeout_ms": 5000 });
        if !action.is_empty() {
            args["signal"] = json!(action);
        }
        let r = within(
            &state,
            std::time::Duration::from_secs(20),
            call_tool("continue", args, &state),
        )
        .await
        .expect("returned")
        .expect("continue");
        match acted_on {
            Some(kind) => {
                assert_eq!(r["signal_action"]["kind"], kind, "{r}");
                assert_eq!(r["signal_action"]["signal"], "SIGUSR1", "{r}");
            }
            None => assert!(r.get("signal_action").is_none(), "{r}"),
        }
        let o = tool(&state, "read_output", json!({})).await;
        let out = text(&o["stdout"]["text"]).to_string();
        tool(&state, "reset", json!({})).await;
        assert!(
            out.contains(want),
            "{action} pass={pass}: want {want}, got {out:?}"
        );
    }
}

/// Two workers deadlocked ABBA on futex-backed mutexes plus a spinner; once all three
/// are running, main calls `quit` (`exit_group`) with them still live.
const EXIT_WITH_STUCK_THREADS_FIXTURE: &str = r#"#include <pthread.h>
#include <unistd.h>
pthread_mutex_t a = PTHREAD_MUTEX_INITIALIZER, b = PTHREAD_MUTEX_INITIALIZER;
pthread_barrier_t both_hold_one;
volatile int ready;
void *ab(void *arg) {
    (void)arg;
    pthread_mutex_lock(&a);
    pthread_barrier_wait(&both_hold_one);
    __atomic_add_fetch(&ready, 1, __ATOMIC_SEQ_CST);
    pthread_mutex_lock(&b);
    return NULL;
}
void *ba(void *arg) {
    (void)arg;
    pthread_mutex_lock(&b);
    pthread_barrier_wait(&both_hold_one);
    __atomic_add_fetch(&ready, 1, __ATOMIC_SEQ_CST);
    pthread_mutex_lock(&a);
    return NULL;
}
void *spinner(void *arg) {
    (void)arg;
    __atomic_add_fetch(&ready, 1, __ATOMIC_SEQ_CST);
    for (;;) {
    }
}
/* What returning from main ends in, without the libc teardown in between: the
   breakpoint's step-off runs the `mov`, and the next resume is two instructions from
   exit_group. */
__attribute__((naked, noinline)) void quit(void) {
    __asm__ volatile("mov $231, %eax\n\txor %edi, %edi\n\tsyscall\n\thlt");
}
int main(void) {
    pthread_t t[3];
    pthread_barrier_init(&both_hold_one, NULL, 2);
    pthread_create(&t[0], NULL, ab, NULL);
    pthread_create(&t[1], NULL, ba, NULL);
    pthread_create(&t[2], NULL, spinner, NULL);
    while (ready < 3) {
    }
    write(1, "bye\n", 4);
    quit();
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_reports_exit_when_main_returns_past_stopped_threads() {
    // #535: main returning (exit_group) kills threads still in their ptrace stop. They
    // become zombies only the tracer reaps, and the leader's exit waits on them: dropping
    // them unreaped hung `continue` forever. Whether exit_group beats the resume of the
    // other threads is a race, so loop.
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state(
        "debug-exit-stuck-threads",
        "stuck",
        EXIT_WITH_STUCK_THREADS_FIXTURE,
    )
    .await;
    let cont_within = |secs: u64| {
        let state = state.clone();
        async move {
            tokio::time::timeout(
                std::time::Duration::from_secs(secs),
                tool(&state, "continue", json!({})),
            )
            .await
        }
    };

    // Without a breakpoint the fixture simply exits.
    tool(&state, "launch", json!({ "binary": "stuck" })).await;
    let exit = cont_within(10).await.expect("continue to exit returned");
    assert_eq!(exit["stop_reason"]["kind"], "exiting", "{exit}");
    let exit = cont_within(10).await.expect("continue to exit returned");
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");

    // Every other run without the exit stop (#490), the way it ran before it.
    for run in 0..30 {
        let stop_at_exit = if run % 2 == 0 { "process" } else { "never" };
        tool(
            &state,
            "launch",
            json!({ "binary": "stuck", "stop_at_exit": stop_at_exit }),
        )
        .await;
        tool(&state, "set_breakpoint", json!({ "addr": "quit" })).await;
        let stop = cont_within(10)
            .await
            .unwrap_or_else(|_| panic!("run {run}: continue to quit returned"));
        assert_eq!(
            stop["stop_reason"]["kind"], "breakpoint",
            "run {run}: {stop}"
        );
        assert!(
            stop["stop_reason"]["threads"].as_u64().unwrap_or(1) >= 4,
            "run {run}: {stop}"
        );
        let mut exit = cont_within(5)
            .await
            .unwrap_or_else(|_| panic!("run {run}: continue past exit_group hung"));
        if stop_at_exit == "process" {
            assert_eq!(exit["stop_reason"]["kind"], "exiting", "run {run}: {exit}");
            assert_eq!(exit["stop_reason"]["exit_code"], 0, "run {run}: {exit}");
            exit = cont_within(5)
                .await
                .unwrap_or_else(|_| panic!("run {run}: continue past exiting hung"));
        }
        assert_eq!(exit["stop_reason"]["kind"], "exited", "run {run}: {exit}");
        assert_eq!(exit["stop_reason"]["exit_code"], 0, "run {run}: {exit}");
    }
}

/// `name` (no arguments) with a deadline: a hang is the bug, not a slow test.
async fn tool_within(state: &Arc<Mutex<AppState>>, name: &str, secs: u64, what: &str) -> Value {
    let limit = std::time::Duration::from_secs(secs);
    within(state, limit, tool(state, name, json!({})))
        .await
        .unwrap_or_else(|| panic!("{what}: {name} hung"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_and_continue_over_exit_group_with_other_threads_stopped() {
    // #535: a breakpoint on main's exit_group `syscall`, every other thread stopped. The
    // step-off (from `continue`) or a `step` runs exit_group, which kills the stopped
    // threads in their ptrace stop; the leader's exit is reported only once they are
    // reaped, so a blocking wait on the stepped leader alone never returned.
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state(
        "debug-step-exit-group",
        "stuck",
        EXIT_WITH_STUCK_THREADS_FIXTURE,
    )
    .await;
    for run in 0..20 {
        let what = format!("run {run}");
        // Step and continue, each with and without the exit stop (#490).
        let stop_at_exit = if run % 4 < 2 { "process" } else { "never" };
        let launched = tool(
            &state,
            "launch",
            json!({ "binary": "stuck", "stop_at_exit": stop_at_exit }),
        )
        .await;
        let leader = launched["pid"].as_i64().unwrap();
        // `mov $231, %eax` (5 bytes) and `xor %edi, %edi` (2) come first.
        tool(&state, "set_breakpoint", json!({ "addr": "quit+7" })).await;
        let stop = tool_within(&state, "continue", 10, &what).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{what}: {stop}");
        assert_eq!(stop["stop_reason"]["tid"].as_i64(), Some(leader), "{stop}");
        assert!(
            stop["stop_reason"]["threads"].as_u64().unwrap_or(1) >= 4,
            "{what}: {stop}"
        );
        let over = if run % 2 == 0 { "step" } else { "continue" };
        let mut exit = tool_within(&state, over, 5, &what).await;
        if stop_at_exit == "process" {
            // The step-off ran exit_group: the leader's exit stop.
            let reason = &exit["stop_reason"];
            assert_eq!(reason["kind"], "exiting", "{what} {over}: {exit}");
            assert_eq!(reason["tid"].as_i64(), Some(leader), "{exit}");
            assert_eq!(reason["exit_code"], 0, "{what} {over}: {exit}");
            exit = tool_within(&state, over, 5, &what).await;
        }
        assert_eq!(
            exit["stop_reason"]["kind"], "exited",
            "{what} {over}: {exit}"
        );
        assert_eq!(exit["stop_reason"]["exit_code"], 0, "{what} {over}: {exit}");
    }
}

/// Four workers keep hitting `hit` while main, once 40 hits are in, calls exit_group:
/// sooner or later it does so while a worker sits in its breakpoint stop.
const EXIT_DURING_HITS_FIXTURE: &str = r#"#include <pthread.h>
#include <unistd.h>
volatile long hits;
__attribute__((noinline)) void hit(void) {
    __atomic_add_fetch(&hits, 1, __ATOMIC_SEQ_CST);
}
void *worker(void *arg) {
    (void)arg;
    for (;;) hit();
}
int main(void) {
    pthread_t t[4];
    for (int i = 0; i < 4; i++) pthread_create(&t[i], NULL, worker, NULL);
    while (hits < 40) {
    }
    _exit(0);
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_reports_exit_when_main_exits_as_a_worker_reports_a_breakpoint() {
    // #535: a worker reports its breakpoint stop, then main runs exit_group before its
    // SIGSTOP lands. That kills the reporting worker in its ptrace stop; unreaped, it
    // held back the leader's exit while all-stop waited on the leader forever.
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-exit-during-hits", "hits", EXIT_DURING_HITS_FIXTURE).await;
    for run in 0..6 {
        // Every other run without the exit stop (#490), the way it ran before it.
        let stop_at_exit = if run % 2 == 0 { "process" } else { "never" };
        tool(
            &state,
            "launch",
            json!({ "binary": "hits", "stop_at_exit": stop_at_exit }),
        )
        .await;
        tool(&state, "set_breakpoint", json!({ "addr": "hit" })).await;
        let mut stops = 0;
        let mut exiting = 0;
        let exit = loop {
            let what = format!("run {run} continue {stops}");
            let stop = tool_within(&state, "continue", 5, &what).await;
            match stop["stop_reason"]["kind"].as_str() {
                Some("breakpoint") => stops += 1,
                Some("exiting") => {
                    assert_eq!(stop["stop_reason"]["exit_code"], 0, "{what}: {stop}");
                    exiting += 1;
                }
                _ => break stop,
            }
            assert!(stops < 1000, "run {run}: main never exited");
        };
        let want = if stop_at_exit == "process" { 1 } else { 0 };
        assert_eq!(exiting, want, "run {run}: exit stops");
        assert_eq!(exit["stop_reason"]["kind"], "exited", "run {run}: {exit}");
        assert_eq!(exit["stop_reason"]["exit_code"], 0, "run {run}: {exit}");
        assert!(stops >= 30, "run {run}: {stops} hits before the exit");
    }
}

/// The leader and one worker keep hitting `hit`; the other worker spins until five hits
/// are in, then writes through NULL. It is stopped with the others at each breakpoint
/// stop, so it faults right as the threads are resumed from one.
const SEGV_DURING_RESUME_FIXTURE: &str = r#"#include <pthread.h>
volatile long hits;
__attribute__((noinline)) void hit(void) {
    __atomic_add_fetch(&hits, 1, __ATOMIC_SEQ_CST);
}
void *hitter(void *arg) {
    (void)arg;
    for (;;) hit();
}
void *faulter(void *arg) {
    (void)arg;
    while (hits < 5) {
    }
    *(volatile int *)0 = 1;
    return NULL;
}
int main(void) {
    pthread_t t[2];
    pthread_create(&t[0], NULL, hitter, NULL);
    pthread_create(&t[1], NULL, faulter, NULL);
    for (;;) hit();
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn segv_in_a_worker_as_threads_resume_is_delivered_and_ends_the_process() {
    // #540: a worker faults while the threads are resumed from a breakpoint stop. After
    // the SIGSEGV stop, the next `continue` reported a phantom SIGTRAP on the leader and
    // the one after failed with `PTRACE_POKEDATA failed: ESRCH` instead of reporting the
    // process killed. The fault racing the other threads' breakpoint hits is the point,
    // so loop.
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state(
        "debug-segv-during-resume",
        "segv",
        SEGV_DURING_RESUME_FIXTURE,
    )
    .await;
    for run in 0..20 {
        // Every other run without the exit stop (#490), the way the issue was found.
        let stop_at_exit = if run % 2 == 0 { "process" } else { "never" };
        let launched = tool(
            &state,
            "launch",
            json!({ "binary": "segv", "stop_at_exit": stop_at_exit }),
        )
        .await;
        let leader = launched["pid"].as_i64().unwrap();
        tool(&state, "set_breakpoint", json!({ "addr": "hit" })).await;
        // `kind:signal`, with `@L` for a stop of the leader.
        let mut seen: Vec<String> = Vec::new();
        let gone = loop {
            let what = format!("run {run} ({stop_at_exit}) after {seen:?}");
            let stop = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                call_tool("continue", json!({}), &state),
            )
            .await
            .unwrap_or_else(|_| panic!("{what}: continue hung"))
            .unwrap_or_else(|e| panic!("{what}: continue failed: {e:#}"));
            let r = &stop["stop_reason"];
            let kind = text(&r["kind"]);
            let on_leader = if r["tid"].as_i64() == Some(leader) {
                "@L"
            } else {
                ""
            };
            seen.push(format!("{kind}:{}{on_leader}", text(&r["signal"])));
            if !matches!(kind, "breakpoint" | "signal" | "exiting") {
                break stop;
            }
            assert!(seen.len() < 200, "{what}: the worker never faulted");
        };
        let what = format!("run {run} ({stop_at_exit}): {seen:?}");
        assert_eq!(gone["stop_reason"]["kind"], "signaled", "{what}: {gone}");
        assert_eq!(gone["stop_reason"]["signal"], "SIGSEGV", "{what}: {gone}");
        // Breakpoint stops, the worker's fault, then nothing but breakpoint stops taken
        // before the fault was delivered, the exit stop (`process`) and the end. No
        // SIGTRAP signal stop.
        let fault = seen
            .iter()
            .position(|s| s == "signal:SIGSEGV")
            .unwrap_or_else(|| panic!("{what}: no SIGSEGV stop of the worker"));
        let bp = |s: &String| s.starts_with("breakpoint:SIGTRAP");
        assert!(seen[..fault].iter().all(bp), "{what}");
        let mut tail = seen.len() - 1;
        if stop_at_exit == "process" {
            tail -= 1;
            assert_eq!(
                seen[tail].trim_end_matches("@L"),
                "exiting:SIGSEGV",
                "{what}"
            );
        }
        assert!(seen[fault + 1..tail].iter().all(bp), "{what}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watchpoint_fires_in_any_thread_and_reset_never_hangs() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = threads_state("debug-threads-watch").await;
    let launched = tool(&state, "launch", json!({ "binary": "threads" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "shared", "kind": "watch_write", "len": 4 }),
    )
    .await;
    let mut seen = 0;
    for _ in 0..2 {
        let hit = cont(&state).await;
        let reason = &hit["stop_reason"];
        assert_eq!(reason["kind"], "watchpoint", "{hit}");
        assert_ne!(reason["tid"].as_i64(), Some(pid), "{hit}");
        assert!(
            text(&reason["watch"]["pc_after_location"]).starts_with("bump+"),
            "{hit}"
        );
        seen += 1;
    }
    assert_eq!(seen, 2);

    // A target stopped with live worker threads: reset must reap them all.
    let reset = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        tool(&state, "reset", json!({})),
    )
    .await
    .expect("reset returned");
    assert_eq!(reset["ok"], true);

    // Control is still usable afterwards.
    tool(&state, "launch", json!({ "binary": "threads" })).await;
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
}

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

/// The u64 stored at symbol `name` in the target.
async fn read_u64_at(state: &Arc<Mutex<AppState>>, name: &str) -> u64 {
    let read = tool(state, "read_memory", json!({ "addr": name, "len": 8 })).await;
    let bytes = hex::decode(text(&read["data_hex"])).unwrap();
    u64::from_le_bytes(bytes.try_into().unwrap())
}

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
    // main's caller is libc's start code, without DWARF: named, with no variables.
    let libc = tool(&state, "frame_locals", json!({ "frame": 3 })).await;
    assert_eq!(libc["vars"].as_array().unwrap().len(), 0, "{libc}");
    assert!(text(&libc["note"]).starts_with("no variables"), "{libc}");
}

/// `calls_bye` ends in a call to the noreturn `bye`, so its return address is past its end.
const NORETURN_FIXTURE: &str = "#include <stdlib.h>\n\
__attribute__((noreturn, noinline)) void bye(int v) { exit(v); }\n\
__attribute__((noinline)) void calls_bye(int v) {\n\
    bye(v);\n\
}\n\
int next_fn(int v) { return v + 1; }\n\
int main(int argc, char **argv) {\n\
    (void)argv;\n\
    calls_bye(argc + 2);\n\
    return next_fn(argc);\n\
}\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn caller_frame_after_a_noreturn_call_names_the_caller() {
    // #519: the caller frame's symbol comes from the call (pc - 1), not from the return
    // address, which is the next function at -O0 and no symbol at -O2.
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for opt in ["-O0", "-O2"] {
        let base = scratch(&format!("debug-noreturn{opt}"));
        let workspace = base.join("workspace");
        let root = workspace.join("projects").join("p1");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("noreturn.c"), NORETURN_FIXTURE).unwrap();
        let status = std::process::Command::new("gcc")
            .args([opt, "-g", "-o", "noreturn", "noreturn.c"])
            .current_dir(&root)
            .status()
            .expect("gcc available (run in the Docker test container)");
        assert!(status.success());
        let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
        tool(
            &state,
            "launch",
            json!({ "binary": "noreturn", "cwd": root.display().to_string() }),
        )
        .await;
        tool(&state, "set_breakpoint", json!({ "addr": "bye" })).await;
        let stop = cont(&state).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{opt}: {stop}");

        let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
        let caller = &bt["frames"][1];
        let ret = caller["pc"].as_u64().unwrap();
        let offset = ret - symbol_addr(&state, "calls_bye").await;
        let label = text(&caller["label"]);
        assert!(
            label.starts_with(&format!("calls_bye+0x{offset:x} ("))
                && label.ends_with("noreturn.c:4)"),
            "{opt}: {bt}"
        );
        assert_eq!(caller["symbol"], "calls_bye", "{opt}: {bt}");

        let locals = tool(&state, "frame_locals", json!({ "frame": 1 })).await;
        assert_eq!(locals["function"], "calls_bye", "{opt}: {locals}");
        assert_eq!(text(&locals["label"]), label, "{opt}: {locals}");
        assert_eq!(locals["call_line"], true, "{opt}: {locals}");

        // #531: at -O2 main sits in .text.startup right before crt's `_start`, and its
        // line-table sequence ends with a row at main's end. `_start` has no DWARF, so no
        // line; the user frames keep theirs.
        let frames = bt["frames"].as_array().unwrap();
        for (frame, line) in [(0, 2), (1, 4), (2, 9)] {
            assert_eq!(frames[frame]["line"], line, "{opt} frame {frame}: {bt}");
        }
        let start = frames
            .iter()
            .position(|f| f["symbol"] == "_start")
            .unwrap_or_else(|| panic!("{opt}: no _start frame: {bt}"));
        let start_frame = &frames[start];
        assert!(start_frame["file"].is_null(), "{opt}: {bt}");
        assert!(start_frame["line"].is_null(), "{opt}: {bt}");
        assert!(!text(&start_frame["label"]).contains('('), "{opt}: {bt}");
        let start_locals = tool(&state, "frame_locals", json!({ "frame": start })).await;
        assert!(
            start_locals.get("call_line").is_none(),
            "{opt}: {start_locals}"
        );
        tool(&state, "stop", json!({})).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frame_locals_names_an_optimized_out_of_line_instance() {
    // At -O2 gcc inlines `twice` into main and keeps an out-of-line copy for the call
    // through the pointer. That copy's DIEs carry only DW_AT_abstract_origin and their
    // locations: names and types come from the abstract instance.
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-frame-origin");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("origin.c"),
        "int g = 1;\nint twice(int v)\n{\n    int w = v * 2 + g;\n    return w;\n}\n\
         int (*volatile fp)(int) = twice;\n\
         int main(void) { return twice(g) + fp(3) - 10; }\n",
    )
    .unwrap();
    let status = std::process::Command::new("gcc")
        .args(["-O2", "-g", "-o", "origin", "origin.c"])
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success());
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    tool(
        &state,
        "launch",
        json!({ "binary": "origin", "cwd": root.display().to_string() }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "twice" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let locals = tool(&state, "frame_locals", json!({ "detail": true })).await;
    assert_eq!(locals["function"], "twice", "{locals}");
    // Everything lives in registers or location lists: nothing is stale at entry.
    assert!(locals["in_prologue"].is_null(), "{locals}");
    let vars = locals["vars"].as_array().unwrap();
    let v = vars
        .iter()
        .find(|x| x["name"] == "v")
        .expect("param v named");
    assert_eq!(v["type"], "int", "{locals}");
    assert_eq!(v["value"], "3", "{locals}");
    assert!(vars.iter().any(|x| x["name"] == "w"), "{locals}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frame_locals_follows_gcc_lto_origins_across_units() {
    // gcc -flto puts concrete instances in an `<artificial>` unit whose abstract origins
    // and types live in the per-file units (DW_FORM_ref_addr across units).
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-frame-lto");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("a.c"),
        "volatile int sink;\n__attribute__((noinline)) int helper(int x, int y)\n{\n    \
         int r = x * y + sink;\n    return r;\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("b.c"),
        "int helper(int, int);\nint (*volatile fp)(int, int) = helper;\n\
         int main(void) { return fp(2, 7) - 14; }\n",
    )
    .unwrap();
    let status = std::process::Command::new("gcc")
        .args(["-flto", "-O2", "-g", "-o", "lto", "a.c", "b.c"])
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success());
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    tool(
        &state,
        "launch",
        json!({ "binary": "lto", "cwd": root.display().to_string() }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "helper" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let locals = tool(&state, "frame_locals", json!({ "detail": true })).await;
    assert_eq!(locals["function"], "helper", "{locals}");
    let vars = locals["vars"].as_array().unwrap();
    let x = vars
        .iter()
        .find(|v| v["name"] == "x")
        .expect("param x named");
    assert_eq!(x["type"], "int", "{locals}");
    assert_eq!(x["value"], "2", "{locals}");
    let y = vars
        .iter()
        .find(|v| v["name"] == "y")
        .expect("param y named");
    assert_eq!(y["value"], "7", "{locals}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frame_locals_finds_the_body_of_a_one_line_function() {
    // gcc -O0 puts every line row of a one-line function on that line and marks no
    // prologue_end: the body starts at the second statement row.
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-frame-oneline");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("one.c"),
        "__attribute__((noinline)) long sink(long v) { return v * 2; }
int main(void) { return (int)sink(3) - 6; }
",
    )
    .unwrap();
    let status = std::process::Command::new("gcc")
        .args(["-O0", "-g", "-fno-omit-frame-pointer", "-o", "one", "one.c"])
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success());
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    tool(
        &state,
        "launch",
        json!({ "binary": "one", "cwd": root.display().to_string() }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "sink" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let entry = tool(&state, "frame_locals", json!({ "detail": true })).await;
    assert_eq!(entry["in_prologue"], true, "{entry}");
    assert!(entry["vars"][0]["value"].is_null(), "{entry}");
    let body = text(&entry["body_start_hex"]).to_string();
    tool(&state, "set_breakpoint", json!({ "addr": body })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let at_body = tool(&state, "frame_locals", json!({ "detail": true })).await;
    assert_eq!(at_body["vars"][0]["value"], "3", "{at_body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frame_locals_withholds_stack_values_in_the_prologue() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-frame-prologue");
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
    // A breakpoint on the name stops on leaf's first instruction, before `push rbp`.
    tool(&state, "set_breakpoint", json!({ "addr": "leaf" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let entry = tool(&state, "frame_locals", json!({ "detail": true })).await;
    assert_eq!(entry["in_prologue"], true, "{entry}");
    let p = &entry["vars"][0];
    assert_eq!(p["name"], "p", "{entry}");
    assert!(p["value"].is_null(), "no stale value: {entry}");
    assert_eq!(p["note"], "in prologue: not stored yet", "{entry}");
    let body = text(&entry["body_start_hex"]).to_string();
    assert!(text(&entry["note"]).contains("prologue"), "{entry}");

    // At the body start the parameter is stored and reads as main's &x.
    tool(&state, "set_breakpoint", json!({ "addr": body })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let body = tool(&state, "frame_locals", json!({ "detail": true })).await;
    assert!(body.get("in_prologue").is_none(), "{body}");
    assert!(
        text(&body["vars"][0]["value"]).starts_with("0x7f"),
        "p points at main's stack: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_layout_reads_struct_fields_by_name() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-type-layout");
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
    let layout = tool(
        &state,
        "type_layout",
        json!({ "type": "pair", "addr": "g_pair", "detail": true }),
    )
    .await;
    let m = layout["members"].as_array().unwrap();
    let field = |name: &str| m.iter().find(|x| x["name"] == name).unwrap().clone();
    assert_eq!(layout["size"], 24, "{layout}");
    assert_eq!(field("a")["offset"], 0);
    assert_eq!(field("a")["type"], "int");
    assert_eq!(field("a")["value"], 1);
    assert_eq!(field("b")["offset"], 8);
    assert_eq!(field("b")["value"], 2);
    assert_eq!(field("c")["type"], "unsigned char[3]");
    assert_eq!(field("c")["size"], 3);
    assert_eq!(layout["member_count"], 3, "{layout}");
    // #320: compact lines by default, and `fields` narrows a large struct.
    let compact = tool(
        &state,
        "type_layout",
        json!({ "type": "pair", "addr": "g_pair", "fields": ["B"] }),
    )
    .await;
    let lines = compact["members"].as_array().unwrap();
    assert_eq!(lines.len(), 1, "{compact}");
    let line = lines[0].as_str().unwrap();
    assert!(
        line.starts_with("+0x8 b: ") && line.ends_with(" = 2"),
        "{compact}"
    );
    assert!(line.contains(" @0x"), "{compact}");
    assert_eq!(compact["member_count"], 3);
    assert_eq!(compact["members_filtered_out"], 2);
    // #478: `a` names member `a` exactly, also as the last component of `hdr.a`, so it no
    // longer picks every member containing an `a` (as_int, as_float, ratio).
    let one = tool(
        &state,
        "type_layout",
        json!({ "type": "pair", "fields": ["a"], "detail": true }),
    )
    .await;
    assert_eq!(one["members"].as_array().unwrap().len(), 1, "{one}");
    assert_eq!(one["members"][0]["name"], "a", "{one}");
    assert_eq!(one["fields"], json!([{ "name": "a", "matched": "exact" }]));
    let nested = tool(
        &state,
        "type_layout",
        json!({ "type": "holder", "depth": 1, "fields": ["a"], "detail": true }),
    )
    .await;
    let names: Vec<&str> = nested["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| text(&m["name"]))
        .collect();
    assert_eq!(names, ["hdr.a"], "{nested}");
    // An exact parent path also lists its members, as the substring match did.
    let parent = tool(
        &state,
        "type_layout",
        json!({ "type": "holder", "depth": 1, "fields": ["hdr"], "detail": true }),
    )
    .await;
    let names: Vec<&str> = parent["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| text(&m["name"]))
        .collect();
    assert_eq!(names, ["hdr", "hdr.a", "hdr.b", "hdr.c"], "{parent}");
    assert_eq!(parent["fields"][0]["matched"], "exact", "{parent}");
    let flat = tool(
        &state,
        "type_layout",
        json!({ "type": "holder", "fields": ["a"], "detail": true }),
    )
    .await;
    assert_eq!(flat["fields"][0]["matched"], "substring", "{flat}");
    assert!(
        flat["members"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["name"] == "ratio"),
        "no member `a` without depth: substring match: {flat}"
    );
    let missing = call_tool("type_layout", json!({ "type": "nope" }), &state).await;
    assert!(missing.unwrap_err().to_string().contains("no struct"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn log_and_conditional_breakpoints_count_hits_without_stopping() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = threads_state("debug-logbp").await;
    tool(&state, "launch", json!({ "binary": "threads" })).await;
    // Logging breakpoint: both workers' calls are recorded and the program runs to exit.
    let bp = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "bump", "action": "log" }),
    )
    .await;
    assert_eq!(bp["action"], "log");
    // Logging watchpoint on the shared counter.
    tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "shared", "kind": "watch_write", "len": 4, "action": "log" }),
    )
    .await;
    let exit = cont(&state).await;
    let reason = &exit["stop_reason"];
    assert_eq!(reason["kind"], "exiting", "{exit}");
    assert_eq!(reason["logged"]["logged_hits"], 4, "{exit}");
    let summary = tool(&state, "hit_summary", json!({})).await;
    assert_eq!(summary["total_hits"], 4, "{summary}");
    let sites = summary["sites"].as_array().unwrap();
    let at_bump = sites
        .iter()
        .find(|s| s["breakpoint_id"] == bp["id"])
        .expect("bump site");
    assert_eq!(at_bump["hits"], 2);
    assert_eq!(at_bump["by_tid"].as_array().unwrap().len(), 2, "{summary}");
    // The watch site is the writing line (`shared += id;`), not the line after it.
    let writer = sites
        .iter()
        .find(|s| s["breakpoint_id"] != bp["id"])
        .expect("watch site");
    assert!(text(&writer["at"]).ends_with("threads.c:5)"), "{summary}");
    assert_eq!(
        summary["watch_changes"].as_array().unwrap().len(),
        2,
        "{summary}"
    );

    assert_eq!(summary["run"], "current", "{summary}");
    assert_eq!(summary["started_by"], "launch", "{summary}");
    let first_pid = summary["pid"].clone();
    assert!(first_pid.is_i64(), "{summary}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");

    // #319: a relaunch starts a fresh log; the first run stays readable.
    tool(&state, "launch", json!({ "binary": "threads" })).await;
    let fresh = tool(&state, "hit_summary", json!({})).await;
    assert_eq!(fresh["total_hits"], 0, "{fresh}");
    assert_ne!(fresh["pid"], first_pid, "{fresh}");
    assert_eq!(fresh["previous_run"]["total_hits"], 4, "{fresh}");
    assert_eq!(
        fresh["previous_run"]["launch_number"], summary["launch_number"],
        "{fresh}"
    );
    let prev = tool(&state, "hit_summary", json!({ "previous": true })).await;
    assert_eq!(prev["total_hits"], 4, "{prev}");
    assert_eq!(prev["pid"], first_pid, "{prev}");
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");

    // Conditional breakpoint: stops only when bump's argument (rdi) is 2.
    tool(&state, "launch", json!({ "binary": "threads" })).await;
    tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "bump", "condition": "rdi == 2" }),
    )
    .await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rdi"], 2, "{regs}");
    let bad = call_tool(
        "set_breakpoint",
        json!({ "addr": "bump", "condition": "rdi = 2" }),
        &state,
    )
    .await;
    assert!(bad.unwrap_err().to_string().contains("condition"));
    // A load from an address that is unmapped right now is still a valid condition:
    // it is only evaluated at hits (planting used to fail with EIO).
    let later = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "bump", "condition": "*(u16)(0x10+rdi) != 128" }),
    )
    .await;
    assert!(later["id"].is_u64(), "{later}");
    tool(&state, "remove_breakpoint", json!({ "id": later["id"] })).await;
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
}

/// A setter and a reader thread in lockstep rounds (a barrier before each round), so
/// both hits of round `i` happen before either hit of round `i + 1`.
const ORDER_FIXTURE: &str = r#"#include <pthread.h>
#include <stdio.h>
#define ROUNDS 3
volatile int state;
pthread_barrier_t round_start;
__attribute__((noinline)) void set_state(long v) {
    state = (int)v;
}
__attribute__((noinline)) int read_state(long id) {
    return state + (int)id;
}
void *setter(void *arg) {
    (void)arg;
    for (long i = 1; i <= ROUNDS; i++) {
        pthread_barrier_wait(&round_start);
        set_state(i * 10);
    }
    return NULL;
}
void *reader(void *arg) {
    (void)arg;
    for (long i = 1; i <= ROUNDS; i++) {
        pthread_barrier_wait(&round_start);
        read_state(100 + i);
    }
    return NULL;
}
int main(void) {
    pthread_t t[2];
    pthread_barrier_init(&round_start, NULL, 2);
    pthread_create(&t[0], NULL, setter, NULL);
    pthread_create(&t[1], NULL, reader, NULL);
    for (int i = 0; i < 2; i++) pthread_join(t[i], NULL);
    printf("state=%d\n", state);
    return 0;
}
"#;

/// In a freshly launched `order`: log `set_state` and `read_state` with
/// `capture: ["rdi"]`, optionally shrink the ring, and run to exit. Returns the two
/// breakpoint ids.
async fn log_order_run(state: &Arc<Mutex<AppState>>, ring: Option<u64>) -> (Value, Value) {
    let set = tool(
        state,
        "set_breakpoint",
        json!({ "addr": "set_state", "action": "log", "capture": ["rdi"] }),
    )
    .await;
    assert_eq!(set["capture"], json!(["rdi"]), "{set}");
    let read = tool(
        state,
        "set_breakpoint",
        json!({ "addr": "read_state", "action": "log", "capture": ["rdi"] }),
    )
    .await;
    if let Some(rows) = ring {
        let s = tool(state, "hit_summary", json!({ "ring": rows })).await;
        assert_eq!(s["ring"]["max_rows"], rows, "{s}");
    }
    let exiting = cont(state).await;
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    assert_eq!(
        exiting["stop_reason"]["logged"]["logged_hits"], 6,
        "{exiting}"
    );
    let exit = cont(state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    (set["id"].clone(), read["id"].clone())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hit_log_orders_cross_thread_hits_with_captures() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-hit-log", "order", ORDER_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "order" })).await;
    let pid = launched["pid"].as_i64().unwrap();

    // capture is validated when planted: log only, at most 4, grammar checked.
    for (args, why) in [
        (json!({ "addr": "set_state", "capture": ["rdi"] }), "action"),
        (
            json!({ "addr": "set_state", "action": "log", "capture": ["rdi", "rsi", "rdx", "rcx", "r8"] }),
            "at most 4",
        ),
        (
            json!({ "addr": "set_state", "action": "log", "capture": ["rdi +"] }),
            "capture `rdi +`",
        ),
    ] {
        let err = call_tool("set_breakpoint", args.clone(), &state).await;
        let msg = format!("{:#}", err.expect_err(&args.to_string()));
        assert!(msg.contains(why), "{args}: {msg}");
    }

    let (set_id, read_id) = log_order_run(&state, None).await;
    let log = tool(&state, "hit_log", json!({})).await;
    let rows = log["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 6, "{log}");
    assert_eq!(log["dropped"], 0, "{log}");
    assert_eq!(log["more"], false, "{log}");
    assert_eq!(log["next_n"], 7, "{log}");
    assert!(log.get("missed").is_none(), "{log}");

    // Sequence numbers in order; a reported (not held) stop is later than every row
    // before it, a held one was seen earlier than its report.
    let mut latest = 0u64;
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(row["n"], i as u64 + 1, "{log}");
        let t = row["t_ns"].as_u64().expect("t_ns");
        assert!(t > 0, "{log}");
        if row["held"] != true {
            assert!(t > latest, "row {i} t_ns goes back: {log}");
        }
        latest = latest.max(t);
        assert_eq!(row["dt_us_since_prev"].is_null(), i == 0, "{log}");
    }

    // Each round's two hits come before the next round's, one per thread, each with
    // the argument it was called with.
    let (mut setter_tid, mut reader_tid) = (None, None);
    for round in 0..3u64 {
        let pair = &rows[round as usize * 2..round as usize * 2 + 2];
        for row in pair {
            let tid = row["tid"].as_i64().unwrap();
            assert_ne!(tid, pid, "hits are in worker threads: {log}");
            let rdi = text(&row["captures"]["rdi"]).to_string();
            if row["breakpoint_id"] == set_id {
                assert!(text(&row["at"]).starts_with("set_state"), "{log}");
                assert_eq!(rdi, format!("0x{:x}", (round + 1) * 10), "{log}");
                assert_eq!(*setter_tid.get_or_insert(tid), tid, "{log}");
            } else {
                assert_eq!(row["breakpoint_id"], read_id, "{log}");
                assert!(text(&row["at"]).starts_with("read_state"), "{log}");
                assert_eq!(rdi, format!("0x{:x}", 101 + round), "{log}");
                assert_eq!(*reader_tid.get_or_insert(tid), tid, "{log}");
            }
        }
        assert_ne!(pair[0]["breakpoint_id"], pair[1]["breakpoint_id"], "{log}");
    }
    assert_ne!(setter_tid, reader_tid, "{log}");

    // Filters.
    let only_reader = tool(&state, "hit_log", json!({ "tid": reader_tid })).await;
    let reader_rows = only_reader["rows"].as_array().unwrap();
    assert_eq!(reader_rows.len(), 3, "{only_reader}");
    assert!(reader_rows.iter().all(|r| r["breakpoint_id"] == read_id));
    let only_set = tool(&state, "hit_log", json!({ "breakpoint_id": set_id })).await;
    assert_eq!(only_set["rows"].as_array().unwrap().len(), 3, "{only_set}");

    // Paging with since_n = next_n returns every row exactly once.
    let mut seen = Vec::new();
    let mut since = 0u64;
    for _ in 0..10 {
        let page = tool(&state, "hit_log", json!({ "since_n": since, "limit": 4 })).await;
        seen.extend(
            page["rows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["n"].as_u64().unwrap()),
        );
        since = page["next_n"].as_u64().unwrap();
        if page["more"] == false {
            break;
        }
    }
    assert_eq!(seen, vec![1, 2, 3, 4, 5, 6]);
    let empty = tool(&state, "hit_log", json!({ "since_n": since })).await;
    assert!(empty["rows"].as_array().unwrap().is_empty(), "{empty}");
    assert_eq!(empty["next_n"], since, "{empty}");

    // A 4-row ring keeps the last 4 hits and reports the 2 it evicted.
    tool(&state, "launch", json!({ "binary": "order" })).await;
    log_order_run(&state, Some(4)).await;
    let small = tool(&state, "hit_log", json!({})).await;
    let kept: Vec<u64> = small["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["n"].as_u64().unwrap())
        .collect();
    assert_eq!(kept, vec![3, 4, 5, 6], "{small}");
    assert_eq!(small["dropped"], 2, "{small}");
    assert_eq!(small["missed"], 2, "{small}");
    assert_eq!(small["oldest_n"], 3, "{small}");
    assert!(text(&small["note"]).contains("evicted"), "{small}");
    let summary = tool(&state, "hit_summary", json!({})).await;
    assert_eq!(
        summary["total_hits"], 6,
        "counts are not bounded by the ring: {summary}"
    );
    assert_eq!(summary["ring"]["dropped"], 2, "{summary}");

    // A since_n from an earlier run is not clamped: no rows, and a note naming the run.
    let stale = tool(&state, "hit_log", json!({ "since_n": 50 })).await;
    assert!(stale["rows"].as_array().unwrap().is_empty(), "{stale}");
    assert_eq!(stale["next_n"], 7, "{stale}");
    let note = text(&stale["note"]);
    assert!(
        note.contains("launch_number") && note.contains(&stale["launch_number"].to_string()),
        "{stale}"
    );

    // Out-of-range arguments are refused, not ignored.
    for (name, args) in [
        ("hit_log", json!({ "tid": 1u64 << 40 })),
        ("hit_log", json!({ "tid": -1 })),
        ("hit_log", json!({ "limit": 0 })),
        ("hit_log", json!({ "since_n": "3" })),
        ("hit_summary", json!({ "ring": -3 })),
        ("hit_summary", json!({ "ring": "7" })),
        ("hit_summary", json!({ "ring": 100_001 })),
    ] {
        let r = call_tool(name, args.clone(), &state).await;
        assert!(r.is_err(), "{name} {args} accepted: {r:?}");
    }

    // The run before keeps its full log; record stores a window as a Trace node.
    let prev = tool(
        &state,
        "hit_log",
        json!({ "previous": true, "since_n": 2, "limit": 3, "record": true }),
    )
    .await;
    let prev_n: Vec<u64> = prev["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["n"].as_u64().unwrap())
        .collect();
    assert_eq!(prev_n, vec![2, 3, 4], "{prev}");
    let node = text(&prev["trace_node_id"]).to_string();
    assert!(!node.is_empty(), "{prev}");
    let app = state.lock().await;
    let trace = app
        .session
        .ir
        .nodes
        .get(&node)
        .expect("trace node in the IR");
    assert_eq!(trace.kind, crate::ir::NodeKind::Trace);
    assert_eq!(
        trace.props["events"].as_array().map(Vec::len),
        Some(3),
        "{prev}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_layout_values_follow_typedefs_qualifiers_and_enums() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-type-values");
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
    let layout = tool(
        &state,
        "type_layout",
        json!({ "type": "quals", "addr": "g_quals" }),
    )
    .await;
    let lines: Vec<&str> = layout["members"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let value = |name: &str| {
        let line = lines
            .iter()
            .find(|l| l.contains(&format!(" {name}: ")))
            .unwrap_or_else(|| panic!("{name} in {lines:?}"));
        line.rsplit(" = ").next().unwrap().to_string()
    };
    assert_eq!(value("ll"), "-6", "{lines:?}");
    assert_eq!(value("ci"), "-11", "{lines:?}");
    assert_eq!(value("vi"), "-12", "{lines:?}");
    assert_eq!(value("cd"), "1.5", "{lines:?}");
    assert_eq!(value("pid"), "-7", "{lines:?}");
    assert_eq!(value("m"), "-2", "{lines:?}");
    let union_line = lines.iter().find(|l| l.contains(" u: ")).unwrap();
    assert!(
        !union_line.contains(" = "),
        "aggregates have no scalar value: {union_line}"
    );

    let detail = tool(
        &state,
        "type_layout",
        json!({ "type": "quals", "addr": "g_quals", "detail": true }),
    )
    .await;
    let field = |name: &str| {
        detail["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(field("ll")["value"], -6, "{detail}");
    assert_eq!(field("ll")["kind"], "signed");
    assert_eq!(field("ll")["raw_hex"], "0xfffffffffffffffa");
    assert_eq!(field("cd")["value"], 1.5, "{detail}");
    assert!(field("u").get("value").is_none(), "{detail}");
    // #471: _Atomic and restrict members keep their type name, size and value.
    for (name, ty, size, value) in [
        ("au", "_Atomic unsigned int", 4, Some(json!(13))),
        ("vu", "volatile unsigned int", 4, Some(json!(14))),
        ("ci", "const int", 4, Some(json!(-11))),
        ("rp", "int * restrict", 8, Some(json!("0x0"))),
        ("al", "_Atomic long int[2]", 16, None),
        // #511: a qualifier on the pointer itself goes after the `*`.
        ("api", "int * _Atomic", 8, Some(json!("0x0"))),
        ("pai", "_Atomic int *", 8, Some(json!("0x0"))),
        ("apai", "_Atomic int * _Atomic", 8, Some(json!("0x0"))),
        ("cpc", "const int * const", 8, Some(json!("0x0"))),
        ("cpr", "int * const restrict", 8, Some(json!("0x0"))),
        // gcc repeats an array's qualifier on its element: said once, on the pointer.
        ("arr", "int * const[2]", 16, None),
        ("arr2", "const int * volatile[2]", 16, None),
        ("va", "volatile int[3]", 12, None),
    ] {
        let f = field(name);
        assert_eq!(f["type"], ty, "{name}: {f}");
        assert_eq!(f["size"], size, "{name}: {f}");
        assert_eq!(f.get("value").cloned(), value, "{name}: {f}");
    }
    assert_eq!(field("rp")["kind"], "pointer", "{detail}");
}

const TYPE_NAMES_C: &str = r#"struct dims {
    int *const m2[2][3];
    const char *const sarr[2][3];
    int grid[2][3][4];
    const volatile int cvi;
    volatile const unsigned cvu;
} g_dims;
__attribute__((noinline)) int use(void) {
    int *const lm[2][3] = {{0}};
    const volatile int lcv = 3;
    return lcv + (lm[0][0] != 0) + g_dims.grid[1][2][3];
}
int main(void) { return use(); }
"#;

const TYPE_NAMES_CPP: &str = r#"struct Host {
    int x;
    int get() const { return x; }
};
struct Refs {
    int Host::*const pm;
    const int Host::*cpm;
    int (Host::*const pmf)() const;
    const int &cr;
    int *const &pcr;
    int &&rr;
};
int gi = 5;
int *gp = &gi;
Refs g_refs{&Host::x, &Host::x, &Host::get, gi, gp, static_cast<int &&>(gi)};
extern "C" __attribute__((noinline)) int use(const int &r, int &&rv) {
    int Host::*const lpm = &Host::x;
    const volatile int lcv = 1;
    return r + rv + lcv + (lpm != nullptr);
}
int main() { return use(gi, 3) == 0; }
"#;

/// gcc always (the test image's compiler); clang too when it is installed.
fn compilers(gcc: &'static str, clang: &'static str) -> Vec<&'static str> {
    let mut found = vec![gcc];
    if std::process::Command::new(clang)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        found.push(clang);
    } else {
        eprintln!("skip {clang}: not installed, checking {gcc} only");
    }
    found
}

/// `type`/`size` of each named entry of a `type_layout` (`members`) or `frame_locals`
/// (`vars`) detail result.
fn types_of(out: &Value, list: &str) -> Vec<(String, Value, Value)> {
    out[list]
        .as_array()
        .unwrap_or_else(|| panic!("no {list}: {out}"))
        .iter()
        .map(|m| {
            (
                text(&m["name"]).to_string(),
                m["type"].clone(),
                m["size"].clone(),
            )
        })
        .collect()
}

fn assert_types(cc: &str, got: &[(String, Value, Value)], want: &[(&str, &str, u64)]) {
    for (name, ty, size) in want {
        let (_, t, s) = got
            .iter()
            .find(|(n, _, _)| n == name)
            .unwrap_or_else(|| panic!("{cc}: no {name} in {got:?}"));
        assert_eq!(t, ty, "{cc} {name}: {got:?}");
        assert_eq!(s, size, "{cc} {name}: {got:?}");
    }
}

/// #558: every array bound and the full size, canonical qualifier order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_names_show_every_array_bound_and_canonical_qualifier_order() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for cc in compilers("gcc", "clang") {
        let state = cc_state(
            cc,
            "c",
            &format!("debug-558-c-{cc}"),
            "tn",
            TYPE_NAMES_C,
            &["-O0"],
        )
        .await;
        tool(&state, "launch", json!({ "binary": "tn" })).await;
        let layout = tool(
            &state,
            "type_layout",
            json!({ "type": "dims", "addr": "g_dims", "detail": true }),
        )
        .await;
        assert_types(
            cc,
            &types_of(&layout, "members"),
            &[
                ("m2", "int * const[2][3]", 48),
                ("sarr", "const char * const[2][3]", 48),
                ("grid", "int[2][3][4]", 96),
                ("cvi", "const volatile int", 4),
                ("cvu", "const volatile unsigned int", 4),
            ],
        );
        stop_at(&state, json!("use"), false).await;
        let locals = tool(&state, "frame_locals", json!({ "detail": true })).await;
        assert_types(
            cc,
            &types_of(&locals, "vars"),
            &[
                ("lm", "int * const[2][3]", 48),
                ("lcv", "const volatile int", 4),
            ],
        );
    }
}

/// #558: C++ pointers to members and references.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_names_show_cpp_member_pointers_and_references() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for cc in compilers("g++", "clang++") {
        let state = cc_state(
            cc,
            "cpp",
            &format!("debug-558-cpp-{cc}"),
            "tn",
            TYPE_NAMES_CPP,
            &["-O0"],
        )
        .await;
        tool(&state, "launch", json!({ "binary": "tn" })).await;
        let layout = tool(
            &state,
            "type_layout",
            json!({ "type": "Refs", "addr": "g_refs", "detail": true }),
        )
        .await;
        assert_types(
            cc,
            &types_of(&layout, "members"),
            &[
                ("pm", "int Host::* const", 8),
                ("cpm", "const int Host::*", 8),
                ("pmf", "function Host::* const", 16),
                ("cr", "const int &", 8),
                ("pcr", "int * const &", 8),
                ("rr", "int &&", 8),
            ],
        );
        stop_at(&state, json!("use"), false).await;
        let locals = tool(&state, "frame_locals", json!({ "detail": true })).await;
        assert_types(
            cc,
            &types_of(&locals, "vars"),
            &[
                ("r", "const int &", 8),
                ("rv", "int &&", 8),
                ("lpm", "int Host::* const", 8),
                ("lcv", "const volatile int", 4),
            ],
        );
    }
}

/// Variables whose types live in type units (-fdebug-types-section).
const TYPE_UNIT_LOCALS_CPP: &str = r#"#include <cstdio>
namespace tu {
struct Pt { long x; long y; };
enum class Mode : unsigned char { A = 1, B = 200 };
}
extern "C" __attribute__((noinline)) long use(tu::Pt p, const tu::Pt *pp, tu::Pt &rp, tu::Mode m) {
    tu::Pt local = p;
    local.x += pp->y + rp.x;
    return local.x + (long)m;
}
int main() {
    tu::Pt a{1, 2};
    tu::Pt b{3, 4};
    std::printf("%ld\n", use(a, &a, b, tu::Mode::B));
    return 0;
}
"#;

/// #620: frame_locals names and sizes a type from its type unit (a
/// clang stub has no name, a gcc stub no size; gcc's DWARF 4 refers into .debug_types).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frame_locals_name_types_from_their_type_units() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let mut runs = vec![("g++", "-gdwarf-4"), ("g++", "-gdwarf-5")];
    if compilers("g++", "clang++").contains(&"clang++") {
        runs.push(("clang++", "-gdwarf-4"));
        runs.push(("clang++", "-gdwarf-5"));
    }
    for (cc, dwarf) in runs {
        let state = cc_state(
            cc,
            "cpp",
            &format!("debug-620-tu-{cc}{dwarf}"),
            "tu",
            TYPE_UNIT_LOCALS_CPP,
            &["-O0", "-fdebug-types-section", dwarf],
        )
        .await;
        tool(&state, "launch", json!({ "binary": "tu" })).await;
        // The `return` line of `use`, past its prologue.
        stop_at(&state, json!("tu.cpp:9"), false).await;
        let locals = tool(&state, "frame_locals", json!({ "detail": true })).await;
        let run = format!("{cc} {dwarf}");
        assert_types(
            &run,
            &types_of(&locals, "vars"),
            &[
                ("p", "struct Pt", 16),
                ("pp", "const struct Pt *", 8),
                ("rp", "struct Pt &", 8),
                ("m", "enum Mode", 1),
                ("local", "struct Pt", 16),
            ],
        );
        let m = locals["vars"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == "m")
            .unwrap();
        assert_eq!(m["kind"], "unsigned", "{run}: {m}");
        assert_eq!(m["value"], "200", "{run}: {m}");
        let caller = tool(&state, "frame_locals", json!({ "frame": 1 })).await;
        let caller = caller.to_string();
        assert!(
            caller.contains("local a: struct Pt") && !caller.contains("<anon>"),
            "{run}: {caller}"
        );
        let exit = cont_to_exit(&state).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{run}: {exit}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_layout_expands_nested_structs_and_write_memory_sets_fields_by_name() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-type-nested");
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
    // Run to main so ld.so has relocated the PIE's pointer initializers.
    tool(&state, "set_breakpoint", json!({ "addr": "main" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let lines = |v: &Value| -> Vec<String> {
        v["members"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|l| l.as_str().map(str::to_string))
            .collect()
    };
    let line_of = |lines: &[String], name: &str| -> Option<String> {
        lines
            .iter()
            .find(|l| l.contains(&format!(" {name}: ")))
            .cloned()
    };

    // depth 0: the nested struct is one member; the anonymous union's fields are the
    // holder's own; pointers that land on symbols are labelled.
    let flat = tool(
        &state,
        "type_layout",
        json!({ "type": "holder", "addr": "g_holder" }),
    )
    .await;
    let flat = lines(&flat);
    assert!(line_of(&flat, "hdr").is_some(), "{flat:?}");
    assert!(line_of(&flat, "hdr.b").is_none(), "{flat:?}");
    assert!(
        line_of(&flat, "as_int").unwrap().ends_with(" = 10"),
        "{flat:?}"
    );
    let next = line_of(&flat, "next").unwrap();
    assert!(next.ends_with(" <g_pair>"), "{next}");
    let func = line_of(&flat, "fn").unwrap();
    assert!(func.contains(" <leaf"), "{func}");

    // depth 1: hdr's members, dotted, at offsets from the holder.
    let nested = tool(
        &state,
        "type_layout",
        json!({ "type": "holder", "addr": "g_holder", "depth": 1, "detail": true }),
    )
    .await;
    let field = |name: &str| {
        nested["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == name)
            .unwrap_or_else(|| panic!("{name} in {nested}"))
            .clone()
    };
    assert_eq!(field("hdr.a")["value"], 8, "{nested}");
    assert_eq!(field("hdr.b")["value"], 9, "{nested}");
    assert_eq!(
        field("hdr.b")["offset"].as_u64().unwrap(),
        field("hdr")["offset"].as_u64().unwrap() + 8
    );
    assert_eq!(field("next")["points_to"], "g_pair", "{nested}");

    // Field writes go through write_memory with type + field + value.
    let w = tool(
        &state,
        "write_memory",
        json!({ "addr": "g_holder", "type": "holder", "field": "hdr.b", "value": -5 }),
    )
    .await;
    assert_eq!(w["field"]["field"], "hdr.b", "{w}");
    tool(
        &state,
        "write_memory",
        json!({ "addr": "g_holder", "type": "holder", "field": "tc", "value": "0x7f" }),
    )
    .await;
    tool(
        &state,
        "write_memory",
        json!({ "addr": "g_holder", "type": "holder", "field": "ratio", "value": 2.5 }),
    )
    .await;
    let after = tool(
        &state,
        "type_layout",
        json!({ "type": "holder", "addr": "g_holder", "depth": 1 }),
    )
    .await;
    let after = lines(&after);
    assert!(
        line_of(&after, "hdr.b").unwrap().ends_with(" = -5"),
        "{after:?}"
    );
    assert!(
        line_of(&after, "tc").unwrap().ends_with(" = 127"),
        "{after:?}"
    );
    assert!(
        line_of(&after, "ratio").unwrap().ends_with(" = 2.5"),
        "{after:?}"
    );

    // Refusals: out of range, not a scalar, unknown member, data and field together.
    let err = |args: Value| {
        let state = state.clone();
        async move {
            call_tool("write_memory", args, &state)
                .await
                .unwrap_err()
                .to_string()
        }
    };
    let e = err(json!({ "addr": "g_holder", "type": "holder", "field": "tc", "value": 128 })).await;
    assert!(e.contains("does not fit"), "{e}");
    let e = err(json!({ "addr": "g_holder", "type": "holder", "field": "hdr", "value": 1 })).await;
    assert!(e.contains("not a scalar"), "{e}");
    let e = err(json!({ "addr": "g_holder", "type": "holder", "field": "nope", "value": 1 })).await;
    assert!(e.contains("no member `nope`"), "{e}");
    let e = err(
        json!({ "addr": "g_holder", "type": "holder", "field": "tc", "value": 1, "data": "00" }),
    )
    .await;
    assert!(e.contains("not both"), "{e}");
    let e =
        err(json!({ "addr": "g_holder", "type": "holder", "field": "as_float", "value": 1e40 }))
            .await;
    assert!(e.contains("does not fit a 4-byte float"), "{e}");
    let e = err(json!({ "addr": "g_holder", "type": "holder", "value": 1, "data": "00" })).await;
    assert!(e.contains("pass field too"), "{e}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hit_logs_stay_with_their_target_across_select_target() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = threads_state("debug-logbp-multi").await;
    let a = tool(&state, "launch", json!({ "binary": "threads" })).await;
    let a_pid = a["pid"].as_i64().expect("pid");
    tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "bump", "action": "log" }),
    )
    .await;
    // B launches while A is still stopped at its entry.
    let b = tool(&state, "launch", json!({ "binary": "threads" })).await;
    let b_pid = b["pid"].as_i64().expect("pid");
    assert_ne!(a_pid, b_pid);
    tool(&state, "select_target", json!({ "pid": a_pid })).await;
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let a_log = tool(&state, "hit_summary", json!({})).await;
    assert_eq!(a_log["pid"], a_pid, "{a_log}");
    assert_eq!(a_log["total_hits"], 2, "A's hits are A's: {a_log}");
    tool(&state, "select_target", json!({ "pid": b_pid })).await;
    let b_log = tool(&state, "hit_summary", json!({})).await;
    assert_eq!(b_log["pid"], b_pid, "{b_log}");
    assert_eq!(b_log["total_hits"], 0, "{b_log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disassemble_masks_breakpoints_and_annotates_symbols_and_lines() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-disassemble");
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
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "middle" })).await;
    let bp_id = bp["id"].as_u64().expect("breakpoint id");
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");

    let dis = tool(
        &state,
        "disassemble",
        json!({ "addr": "middle", "count": 12 }),
    )
    .await;
    let insns = dis["instructions"].as_array().unwrap();
    assert_eq!(insns.len(), 12, "{dis}");
    // The int3 at `middle` reads back as the real first instruction, flagged.
    let first = &insns[0];
    assert_eq!(first["at"], "middle", "{dis}");
    assert_eq!(first["text"], "push rbp", "{dis}");
    assert_eq!(first["breakpoint"].as_u64(), Some(bp_id), "{dis}");
    assert_eq!(first["pc"], true, "stopped on it: {dis}");
    assert_eq!(text(&first["source"]), "projects/p1/fixture.c:6", "{dis}");
    // `middle` calls `leaf`: the call's target is symbolized.
    let call = insns
        .iter()
        .find(|i| i["flow"] == "call")
        .unwrap_or_else(|| panic!("a call in middle: {dis}"));
    assert!(text(&call["target"]).ends_with("<leaf>"), "{call}");
    assert!(text(&insns[1]["at"]).starts_with("middle+0x"), "{dis}");
    // #475: a call through the PLT names the import's stub, and pcs inside it label it.
    let in_main = tool(
        &state,
        "disassemble",
        json!({ "addr": "main", "count": 40 }),
    )
    .await;
    let printf_call = in_main["instructions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["flow"] == "call" && text(&i["target"]).ends_with("<printf@plt>"));
    assert!(printf_call.is_some(), "{in_main}");
    let stub = tool(&state, "lookup_symbol", json!({ "query": "printf@plt" })).await;
    assert_eq!(text(&stub["location"]["symbol"]), "printf@plt", "{stub}");
    let inside = tool(
        &state,
        "lookup_symbol",
        json!({ "query": "printf@plt+0x4" }),
    )
    .await;
    assert_eq!(
        text(&inside["location"]["label"]),
        "printf@plt+0x4",
        "{inside}"
    );

    // #476: register expressions are addresses; no addr defaults to the pc.
    let at_rip = tool(&state, "disassemble", json!({ "addr": "$rip", "count": 1 })).await;
    assert_eq!(at_rip["addr_hex"], dis["addr_hex"], "{at_rip}");
    assert_eq!(at_rip["instructions"][0]["pc"], true, "{at_rip}");
    let default = tool(&state, "disassemble", json!({})).await;
    assert_eq!(
        default["addr_hex"], dis["addr_hex"],
        "pc at symbol start: {default}"
    );
    assert_eq!(default["instructions"][0]["pc"], true, "{default}");
    let stack = tool(&state, "read_memory", json!({ "addr": "$rsp+8", "len": 8 })).await;
    let slot = tool(&state, "evaluate", json!({ "expr": "*(u64)($rsp+8)" })).await;
    let slot_le = slot["value"].as_u64().unwrap().to_le_bytes();
    let slot_hex: String = slot_le.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(text(&stack["data_hex"]), slot_hex, "{stack}");
    let ret_bp = tool(&state, "set_breakpoint", json!({ "addr": "*(u64)$rsp" })).await;
    let ret = tool(&state, "evaluate", json!({ "expr": "*(u64)$rsp" })).await;
    assert_eq!(ret_bp["addr_hex"], ret["value_hex"], "{ret_bp}");
    let caller = tool(
        &state,
        "lookup_symbol",
        json!({ "query": ret["value_hex"] }),
    )
    .await;
    assert_eq!(caller["location"]["symbol"], "main", "{caller}");
    tool(&state, "remove_breakpoint", json!({ "id": ret_bp["id"] })).await;
    let unknown = call_tool("disassemble", json!({ "addr": "no_such_sym" }), &state).await;
    let unknown = unknown.unwrap_err().to_string();
    assert!(
        unknown.contains("unknown symbol `no_such_sym`"),
        "{unknown}"
    );
    let bad_reg = call_tool("disassemble", json!({ "addr": "$nope+1" }), &state).await;
    let bad_reg = bad_reg.unwrap_err().to_string();
    assert!(
        bad_reg.contains("unknown symbol or expression"),
        "{bad_reg}"
    );

    // A breakpoint not yet hit still holds its int3 in memory; it reads back masked.
    let leaf_bp = tool(&state, "set_breakpoint", json!({ "addr": "leaf" })).await;
    let at_leaf = tool(&state, "disassemble", json!({ "addr": "leaf", "count": 2 })).await;
    assert_eq!(at_leaf["masked_breakpoints"], 1, "{at_leaf}");
    assert_eq!(at_leaf["instructions"][0]["text"], "push rbp", "{at_leaf}");
    assert_eq!(
        at_leaf["instructions"][0]["breakpoint"], leaf_bp["id"],
        "{at_leaf}"
    );
    assert!(at_leaf["instructions"][0].get("pc").is_none(), "{at_leaf}");

    // A byte range decodes every instruction inside it.
    let ranged = tool(
        &state,
        "disassemble",
        json!({ "addr": "middle", "bytes": 4 }),
    )
    .await;
    let ranged = ranged["instructions"].as_array().unwrap();
    assert!(!ranged.is_empty() && ranged.len() <= 4, "{ranged:?}");
    let unmapped = call_tool("disassemble", json!({ "addr": 16 }), &state).await;
    assert!(unmapped.unwrap_err().to_string().contains("not readable"));
    // The top of the address space errors instead of overflowing.
    let top = call_tool("disassemble", json!({ "addr": u64::MAX - 2 }), &state).await;
    assert!(top.is_err());

    // Patching over an armed breakpoint keeps it armed; removing it keeps the patch.
    let leaf_addr = text(&at_leaf["addr_hex"]).to_string();
    let wrote = tool(
        &state,
        "write_memory",
        json!({ "addr": leaf_addr, "data": "90" }),
    )
    .await;
    assert_eq!(wrote["breakpoints_kept"], json!([leaf_bp["id"]]), "{wrote}");
    let patched = tool(&state, "disassemble", json!({ "addr": "leaf", "count": 1 })).await;
    assert_eq!(patched["masked_breakpoints"], 1, "still armed: {patched}");
    assert_eq!(patched["instructions"][0]["text"], "nop", "{patched}");
    // An int3 written over a breakpoint is not adopted as its original byte.
    tool(
        &state,
        "write_memory",
        json!({ "addr": leaf_addr, "data": "cc" }),
    )
    .await;
    tool(&state, "remove_breakpoint", json!({ "id": leaf_bp["id"] })).await;
    let after = tool(&state, "disassemble", json!({ "addr": "leaf", "count": 1 })).await;
    assert_eq!(after["masked_breakpoints"], 0, "{after}");
    assert_eq!(
        after["instructions"][0]["text"], "nop",
        "patch survives removal: {after}"
    );

    // #476: off the symbol start, the default window leads in from earlier instructions.
    tool(&state, "step", json!({})).await;
    tool(&state, "step", json!({})).await;
    let lead_in = tool(&state, "disassemble", json!({ "count": 4 })).await;
    let rows = lead_in["instructions"].as_array().unwrap();
    assert_eq!(lead_in["addr_hex"], dis["addr_hex"], "{lead_in}");
    assert_eq!(rows[2]["pc"], true, "two instructions in: {lead_in}");
    assert!(crate::mcp::is_debugger_tool("disassemble"), "lease-gated");
}

/// vfork from a non-leader thread: the child runs `tick` (a breakpointed function)
/// while the parent thread is suspended; the child must not trap.
const VFORK_THREAD_FIXTURE: &str = r#"#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include <pthread.h>
#include <sys/wait.h>
volatile int ticks;
__attribute__((noinline)) void tick(int i) { ticks += i; }
static int ok;
static void *worker(void *arg) {
    (void)arg;
    for (int i = 0; i < 5; i++) {
        pid_t p = vfork();
        if (p == 0) { tick(100); _exit(3); }
        int st = 0;
        waitpid(p, &st, 0);
        if (WIFEXITED(st) && WEXITSTATUS(st) == 3) ok++; else printf("child st=%x sig=%d\n", st, WIFSIGNALED(st) ? WTERMSIG(st) : -1);
    }
    for (int i = 0; i < 3; i++) {
        if (system("exit 7") == 7 << 8) ok++;
    }
    return NULL;
}
int main(void) {
    pthread_t t;
    pthread_create(&t, NULL, worker, NULL);
    pthread_join(t, NULL);
    for (int i = 0; i < 3; i++) tick(i);
    printf("ok=%d\n", ok);
    return 0;
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vfork_from_second_thread_child_runs_bp_code() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("vfork-thr", "vt", VFORK_THREAD_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "vt" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    for hit in 0..3 {
        let stop = cont(&state).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "breakpoint",
            "hit {hit}: {stop}"
        );
    }
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "ok=8\n", "{out}");
}

/// Another thread keeps stopping at `tick` while vfork children spin in `child_fn`:
/// re-arming must never plant int3 into memory a vfork child shares.
const VFORK_RACE_FIXTURE: &str = r#"#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include <time.h>
#include <pthread.h>
#include <signal.h>
#include <sys/wait.h>
volatile int ticks, cf;
volatile int done;
__attribute__((noinline)) void tick(int i) { ticks += i; }
__attribute__((noinline)) void child_fn(void) { cf++; }
static int ok, trapped, other;
static double now(void) { struct timespec ts; clock_gettime(CLOCK_MONOTONIC, &ts); return ts.tv_sec + ts.tv_nsec / 1e9; }
static void *worker(void *arg) {
    (void)arg;
    for (int i = 0; i < 150; i++) {
        pid_t p = vfork();
        if (p == 0) {
            double end = now() + 0.02;
            while (now() < end) child_fn();
            _exit(3);
        }
        int st = 0;
        waitpid(p, &st, 0);
        if (WIFEXITED(st) && WEXITSTATUS(st) == 3) ok++;
        else if (WIFSIGNALED(st) && WTERMSIG(st) == SIGTRAP) trapped++;
        else other++;
    }
    done = 1;
    return NULL;
}
int main(void) {
    pthread_t t;
    pthread_create(&t, NULL, worker, NULL);
    struct timespec d = {0, 200000};
    while (!done) { tick(1); nanosleep(&d, NULL); }
    pthread_join(t, NULL);
    printf("ok=%d trapped=%d other=%d\n", ok, trapped, other);
    return 0;
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vfork_child_never_sees_int3_when_another_thread_stops() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("vfork-race", "vr", VFORK_RACE_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "vr" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "child_fn" })).await;
    let mut hits = 0;
    let exit = loop {
        let stop = cont(&state).await;
        if stop["stop_reason"]["kind"] == "breakpoint" {
            hits += 1;
            assert!(
                text(&stop["stop_reason"]["location"]).starts_with("tick"),
                "{stop}"
            );
            continue;
        }
        assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
        break cont(&state).await;
    };
    assert!(hits > 0, "tick must stay armed across vforks: {exit}");
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    let out = text(&out["stdout"]["text"]).to_string();
    assert!(out.contains("trapped=0 other=0"), "{out}");
}

/// Single-threaded vfork whose child calls the breakpointed function.
const VFORK_SINGLE_FIXTURE: &str = r#"#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include <sys/wait.h>
volatile int ticks;
__attribute__((noinline)) void tick(int i) { ticks += i; }
int main(void) {
    int ok = 0;
    for (int i = 0; i < 3; i++) {
        pid_t p = vfork();
        if (p == 0) { tick(100); _exit(3); }
        int st = 0;
        waitpid(p, &st, 0);
        if (WIFEXITED(st) && WEXITSTATUS(st) == 3) ok++; else printf("child st=%x sig=%d\n", st, WIFSIGNALED(st) ? WTERMSIG(st) : -1);
        tick(i);
    }
    printf("ok=%d\n", ok);
    return 0;
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vfork_single_thread_child_calls_bp_fn() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("vfork-single", "vs", VFORK_SINGLE_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "vs" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    // The children run free of int3: only the parent's three `tick(i)` calls stop.
    let (hits, exit) = breakpoints_to_exit(&state).await;
    assert_eq!(hits.len(), 3, "{hits:?}");
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "ok=3\n", "{out}");
}

/// A thread waiting on a vfork child is killed by another thread's execve, so it
/// never reports VFORK_DONE. Breakpoints set after the exec must still fire.
const VFORK_EXEC_FIXTURE: &str = r#"#include <stdio.h>
#include <string.h>
#include <signal.h>
#include <unistd.h>
#include <pthread.h>
volatile int ticks;
__attribute__((noinline)) void tick(int i) { ticks += i; }
static void on_usr1(int sig) { (void)sig; }
static void *worker(void *arg) {
    (void)arg;
    if (vfork() == 0) { usleep(400000); _exit(0); }
    return NULL;
}
int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "after") == 0) {
        signal(SIGUSR1, on_usr1);
        raise(SIGUSR1);
        for (int i = 0; i < 3; i++) tick(i);
        printf("ticks=%d\n", ticks);
        return 0;
    }
    pthread_t t;
    pthread_create(&t, NULL, worker, NULL);
    usleep(100000);
    char *args[] = {argv[0], "after", NULL};
    execv("/proc/self/exe", args);
    return 1;
}
"#;

/// The mirror case: the leader waits on its vfork child while a worker execs. The
/// exec'ing thread takes over the leader's tid, so the vforking tid still looks alive.
const VFORK_LEADER_EXEC_FIXTURE: &str = r#"#include <stdio.h>
#include <string.h>
#include <signal.h>
#include <unistd.h>
#include <pthread.h>
volatile int ticks;
char **saved_argv;
__attribute__((noinline)) void tick(int i) { ticks += i; }
static void on_usr1(int sig) { (void)sig; }
static void *worker(void *arg) {
    (void)arg;
    usleep(100000);
    char *args[] = {saved_argv[0], "after", NULL};
    execv("/proc/self/exe", args);
    return NULL;
}
int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "after") == 0) {
        signal(SIGUSR1, on_usr1);
        raise(SIGUSR1);
        for (int i = 0; i < 3; i++) tick(i);
        printf("ticks=%d\n", ticks);
        return 0;
    }
    usleep(300000); /* time for a test to attach before the vfork */
    saved_argv = argv;
    pthread_t t;
    pthread_create(&t, NULL, worker, NULL);
    if (vfork() == 0) { usleep(400000); _exit(0); }
    pthread_join(t, NULL);
    return 1;
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breakpoints_arm_after_exec_kills_a_vforking_thread() {
    breakpoints_arm_after_exec("vfork-exec", "ve", VFORK_EXEC_FIXTURE).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breakpoints_arm_after_exec_kills_a_vforking_leader() {
    breakpoints_arm_after_exec("vfork-leader-exec", "vle", VFORK_LEADER_EXEC_FIXTURE).await;
}

/// Same as the leader case, attached instead of launched: attach must trace exec too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breakpoints_arm_after_exec_kills_a_vforking_leader_under_attach() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) =
        pthread_state("vfork-leader-exec-attach", "vla", VFORK_LEADER_EXEC_FIXTURE).await;
    // A descendant of this process, so Yama ptrace_scope=1 allows the attach.
    let mut child = std::process::Command::new(root.join("vla"))
        .current_dir(&root)
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("spawn vla");
    tool(&state, "attach", json!({ "pid": child.id() as i64 })).await;
    let hits = hits_after_exec(&state).await;
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(hits, 3);
}

async fn breakpoints_arm_after_exec(dir: &str, bin: &str, src: &str) {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state(dir, bin, src).await;
    tool(&state, "launch", json!({ "binary": bin })).await;
    assert_eq!(hits_after_exec(&state).await, 3);
}

/// Continue to the post-exec SIGUSR1, break on `tick`, run to the exit: the hit count.
async fn hits_after_exec(state: &Arc<Mutex<AppState>>) -> usize {
    let state = state.clone();
    let mut seen = Vec::new();
    loop {
        let stop = cont(&state).await;
        seen.push(stop.to_string());
        assert_ne!(stop["stop_reason"]["kind"], "exited", "{seen:?}");
        if stop.to_string().contains("SIGUSR1") {
            break;
        }
        assert!(seen.len() < 6, "no SIGUSR1 stop: {seen:?}");
    }
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let mut hits = 0;
    let exit = loop {
        let stop = cont(&state).await;
        if stop["stop_reason"]["kind"] == "breakpoint" {
            hits += 1;
            continue;
        }
        // Launched targets stop at their exit first; attached ones do not (#490).
        if stop["stop_reason"]["kind"] == "exiting" {
            break cont(&state).await;
        }
        break stop;
    };
    assert_eq!(exit["stop_reason"]["kind"], "exited", "hits={hits}: {exit}");
    hits
}

/// `xa exec <path>` execs `<path> after`, which stops on SIGUSR1, then calls `tick`,
/// `tock`, `tick`. `xb` is the same program built with `-DSHIFT`: `shift` comes first
/// and moves `tick` and `tock`, so `xa`'s `tick` address lands on other code in `xb`.
const EXEC_BP_FIXTURE: &str = r#"#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
volatile long ticks;
#ifdef SHIFT
__attribute__((noinline)) long shift(long v) { return v * 3 + ticks * 5 - 7; }
#endif
__attribute__((noinline)) void tick(long v) { ticks += v; }
__attribute__((noinline)) void tock(long v) { ticks -= v; }
static void on_usr1(int sig) { (void)sig; }
int main(int argc, char **argv) {
    if (argc > 2 && !strcmp(argv[1], "exec")) {
        char *args[] = {argv[2], "after", NULL};
        execv(argv[2], args);
        return 1;
    }
    signal(SIGUSR1, on_usr1);
    raise(SIGUSR1);
#ifdef SHIFT
    ticks += shift(1);
#endif
    tick(1);
    tock(2);
    tick(3);
    printf("ticks=%ld\n", ticks);
    return 0;
}
"#;

/// `xa` and `xb` (`-DSHIFT`) from `EXEC_BP_FIXTURE` in a fresh project root.
async fn exec_bp_state(name: &str) -> (Arc<Mutex<AppState>>, std::path::PathBuf) {
    let (state, root) = pthread_state(name, "xa", EXEC_BP_FIXTURE).await;
    let status = std::process::Command::new("gcc")
        .args(["-O0", "-g", "-DSHIFT", "-o", "xb", "xa.c"])
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success(), "xb fixture build failed");
    (state, root)
}

/// Target bytes as they are, int3s included (`read_memory` shows planted ones as the
/// original byte). The test process is the tracer, so it may read the tracee's memory.
fn raw_target_bytes(pid: i64, addr: u64, len: usize) -> Option<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let mem = std::fs::File::open(format!("/proc/{pid}/mem")).ok()?;
    let mut buf = vec![0u8; len];
    mem.read_exact_at(&mut buf, addr).ok()?;
    Some(buf)
}

fn row_of<'a>(stop: &'a Value, list: &str, id: &Value) -> &'a Value {
    stop["stop_reason"][list]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| &r["id"] == id))
        .unwrap_or_else(|| panic!("no {list} row for id {id}: {stop}"))
}

fn hex_addr(v: &Value) -> u64 {
    u64::from_str_radix(text(v).trim_start_matches("0x"), 16).expect("hex address")
}

/// #543: a same-binary re-exec with ASLR on loads the image at a new base. Breakpoints
/// set by symbol move there under their ids; the raw address and the watchpoint are
/// dropped and leave no int3 behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_of_the_same_binary_replants_symbol_breakpoints_and_drops_the_rest() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = exec_bp_state("exec-bp-same").await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "xa", "args": ["exec", "/proc/self/exe"], "aslr": true }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    let soft = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let hard = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "tock", "kind": "hardware" }),
    )
    .await;
    let watch = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "ticks", "kind": "watch_write" }),
    )
    .await;
    let handler = tool(&state, "lookup_symbol", json!({ "query": "on_usr1" })).await;
    let old_handler = handler["addr"].as_u64().unwrap();
    let raw = tool(&state, "set_breakpoint", json!({ "addr": old_handler })).await;
    let old_tick = soft["addr"].as_u64().unwrap();
    let original = tool(&state, "read_memory", json!({ "addr": "tick", "len": 1 })).await;
    let original = hex::decode(text(&original["data_hex"])).unwrap();

    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    assert_eq!(events_of(&stop, "exec").len(), 1, "{stop}");
    let moved = row_of(&stop, "breakpoints_reresolved", &soft["id"]);
    assert_eq!(moved["spec"], "tick", "{stop}");
    assert_eq!(hex_addr(&moved["old_addr_hex"]), old_tick, "{stop}");
    let new_tick = moved["addr"].as_u64().unwrap();
    assert_ne!(new_tick, old_tick, "ASLR on: a new base: {stop}");
    let looked_up = tool(&state, "lookup_symbol", json!({ "query": "tick" })).await;
    assert_eq!(looked_up["addr"].as_u64(), Some(new_tick), "{looked_up}");
    let hw_row = row_of(&stop, "breakpoints_reresolved", &hard["id"]);
    assert_eq!(hw_row["kind"], "hardware", "{stop}");
    let dropped_watch = row_of(&stop, "breakpoints_dropped", &watch["id"]);
    assert!(
        text(&dropped_watch["reason"]).contains("watchpoint"),
        "{stop}"
    );
    let dropped_raw = row_of(&stop, "breakpoints_dropped", &raw["id"]);
    assert!(text(&dropped_raw["reason"]).contains("address"), "{stop}");
    assert!(dropped_raw.get("spec").is_none(), "{stop}");

    // The only int3 in the new image is the re-planted one.
    assert_eq!(raw_target_bytes(pid, new_tick, 1), Some(vec![0xCC]));
    for old in [old_tick, old_handler] {
        if let Some(byte) = raw_target_bytes(pid, old, 1) {
            assert_ne!(byte, vec![0xCC], "stale int3 at 0x{old:x}");
        }
    }
    let summary = tool(&state, "hit_summary", json!({})).await;
    assert_eq!(summary["started_by"], "exec", "{summary}");

    let mut hit = Vec::new();
    for _ in 0..3 {
        let stop = cont(&state).await;
        let r = &stop["stop_reason"];
        hit.push((text(&r["kind"]).to_string(), r["breakpoint_id"].clone()));
    }
    let want = [
        ("breakpoint".to_string(), soft["id"].clone()),
        ("hardware_breakpoint".to_string(), hard["id"].clone()),
        ("breakpoint".to_string(), soft["id"].clone()),
    ];
    assert_eq!(hit, want, "{hit:?}");
    tool(&state, "remove_breakpoint", json!({ "id": soft["id"] })).await;
    assert_eq!(raw_target_bytes(pid, new_tick, 1), Some(original));
    tool(&state, "remove_breakpoint", json!({ "id": hard["id"] })).await;
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "ticks=2\n", "{out}");
}

/// #543: a raw-address breakpoint before an exec of another binary, at an address both
/// images map: it is dropped, the new image's bytes there are its own, and a breakpoint
/// set after the exec hits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_of_another_binary_drops_raw_breakpoints_without_touching_its_bytes() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = exec_bp_state("exec-bp-other").await;
    let xb = std::fs::canonicalize(root.join("xb"))
        .unwrap()
        .display()
        .to_string();

    // ASLR is off under launch: xb alone shows what its image holds at xa's `tick`.
    let launched = tool(&state, "launch", json!({ "binary": "xa" })).await;
    let xa_tick = tool(&state, "lookup_symbol", json!({ "query": "tick" })).await["addr"]
        .as_u64()
        .unwrap();
    let xa_bytes = raw_target_bytes(launched["pid"].as_i64().unwrap(), xa_tick, 16).unwrap();
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "xb", "args": ["after"] }),
    )
    .await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    let xb_bytes = raw_target_bytes(launched["pid"].as_i64().unwrap(), xa_tick, 16).unwrap();
    assert_ne!(xa_bytes, xb_bytes, "xb must hold other code at xa's tick");
    tool(&state, "reset", json!({})).await;

    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "xa", "args": ["exec", xb] }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    let raw = tool(&state, "set_breakpoint", json!({ "addr": xa_tick })).await;
    assert_eq!(raw["addr"].as_u64(), Some(xa_tick), "{raw}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    let exec = events_of(&stop, "exec");
    assert_eq!(text(&exec[0]["path"]), xb, "{stop}");
    let dropped = row_of(&stop, "breakpoints_dropped", &raw["id"]);
    assert_eq!(hex_addr(&dropped["addr_hex"]), xa_tick, "{stop}");
    assert!(
        stop["stop_reason"].get("breakpoints_reresolved").is_none(),
        "{stop}"
    );
    assert_eq!(raw_target_bytes(pid, xa_tick, 16), Some(xb_bytes.clone()));
    let read = tool(&state, "read_memory", json!({ "addr": xa_tick, "len": 16 })).await;
    assert_eq!(text(&read["data_hex"]), hex::encode(&xb_bytes), "{read}");
    let listed = tool(&state, "list_targets", json!({})).await;
    assert_eq!(listed["targets"][0]["breakpoints"], 0, "{listed}");
    assert_eq!(text(&listed["targets"][0]["binary"]), xb, "{listed}");

    // Symbols now come from xb: `tick` moved, and a breakpoint set there hits.
    let tick = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    assert_ne!(tick["addr"].as_u64(), Some(xa_tick), "{tick}");
    let mut hits = 0;
    let exit = loop {
        let stop = cont(&state).await;
        match text(&stop["stop_reason"]["kind"]) {
            "breakpoint" => {
                assert_eq!(stop["stop_reason"]["breakpoint_id"], tick["id"], "{stop}");
                hits += 1;
            }
            "exiting" => break cont(&state).await,
            _ => break stop,
        }
    };
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(hits, 2, "{exit}");
}

const ASLR_FIXTURE: &str = r#"#include <stdlib.h>
#include <stdio.h>
__attribute__((noinline)) void ready(void *p) { printf("%p\n", p); }
int main(void) {
    void *p = malloc(64);
    ready(p);
    free(p);
    return 0;
}
"#;

/// Start address of the first mapping whose path satisfies `pick`.
fn map_base(maps: &Value, pick: impl Fn(&str) -> bool) -> Option<u64> {
    maps["maps"]
        .as_array()?
        .iter()
        .find(|m| pick(text(&m["path"])))
        .and_then(|m| m["start"].as_u64())
}

/// Launch the ASLR fixture, stop at `ready` (or at `ready_addr` when given) and
/// return the launch result, the bases of binary/heap/libc/stack and `ready`'s address.
async fn aslr_run(
    state: &Arc<Mutex<AppState>>,
    aslr: bool,
    ready_addr: Option<u64>,
) -> (Value, [Option<u64>; 4], u64) {
    let launched = tool(state, "launch", json!({ "binary": "aslr", "aslr": aslr })).await;
    let pid = launched["pid"].as_i64().unwrap();
    let persona = std::fs::read_to_string(format!("/proc/{pid}/personality")).unwrap();
    let want = if aslr { "00000000" } else { "00040000" };
    assert_eq!(persona.trim(), want, "{launched}");
    let addr = match ready_addr {
        Some(a) => json!(a),
        None => json!("ready"),
    };
    let bp = tool(state, "set_breakpoint", json!({ "addr": addr })).await;
    let stop = cont(state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    let maps = tool(state, "maps", json!({})).await;
    let bases = [
        map_base(&maps, |p| p.ends_with("/aslr")),
        map_base(&maps, |p| p == "[heap]"),
        map_base(&maps, |p| p.contains("/libc.so") || p.contains("/libc-")),
        map_base(&maps, |p| p == "[stack]"),
    ];
    assert!(bases.iter().all(Option::is_some), "{maps}");
    tool(state, "reset", json!({})).await;
    (launched, bases, bp["addr"].as_u64().unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launch_without_aslr_gives_stable_addresses() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("aslr", "aslr", ASLR_FIXTURE).await;

    let (first, bases, ready) = aslr_run(&state, false, None).await;
    assert_eq!(first["aslr_disabled"], true, "{first}");
    assert_eq!(first["personality"], "0x40000", "{first}");
    assert!(first.get("aslr_error").is_none(), "{first}");
    assert_eq!(text(&first["auxv_random"]).len(), 32, "{first}");
    assert_eq!(text(&first["env_digest"]).len(), 64, "{first}");
    // Run 2 takes run 1's numeric breakpoint address without re-resolving `ready`.
    let (second, again, _) = aslr_run(&state, false, Some(ready)).await;
    assert_eq!(
        bases, again,
        "binary, heap, libc, stack bases with ASLR off"
    );
    assert_eq!(first["env_digest"], second["env_digest"]);
    {
        let app = state.lock().await;
        let pid = second["pid"].to_string();
        let node = app
            .session
            .ir
            .nodes
            .values()
            .find(|n| n.props.get("pid").map(|p| p.to_string()) == Some(pid.clone()))
            .expect("process node");
        assert_eq!(node.props["aslr_disabled"], true, "{:?}", node.props);
    }

    let mut on = Vec::new();
    for _ in 0..3 {
        let (launched, bases, _) = aslr_run(&state, true, None).await;
        assert_eq!(launched["aslr_disabled"], false, "{launched}");
        assert!(launched.get("aslr_error").is_none(), "{launched}");
        on.push(bases);
    }
    let full_randomization = std::fs::read_to_string("/proc/sys/kernel/randomize_va_space")
        .is_ok_and(|v| v.trim() == "2");
    if full_randomization {
        for (i, name) in ["binary", "heap", "libc", "stack"].iter().enumerate() {
            let distinct: std::collections::HashSet<_> = on.iter().map(|b| b[i]).collect();
            assert!(
                distinct.len() > 1,
                "{name} base did not move with ASLR on: {on:?}"
            );
        }
    }
}

/// Runs `cmd args` in `dir`; false when it fails (a toolchain without that option).
fn try_run(dir: &Path, cmd: &str, args: &[&str]) -> bool {
    std::process::Command::new(cmd)
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap_or_else(|e| panic!("{cmd}: {e}"))
        .success()
}

/// How `bin`'s `.debug_info` is stored: (section name, compression format).
fn debug_info_storage(bin: &Path) -> (String, object::CompressionFormat) {
    use object::{Object, ObjectSection};
    let data = std::fs::read(bin).unwrap();
    let file = object::File::parse(&*data).unwrap();
    let section = file.section_by_name(".debug_info").expect(".debug_info");
    let format = section.compressed_file_range().unwrap().format;
    (section.name().unwrap().to_string(), format)
}

/// A session over `base/workspace` with its own review store, so no breakpoint or target
/// carries over from an earlier launch.
fn fresh_state(base: &Path, name: &str) -> Arc<Mutex<AppState>> {
    let review = base.join(format!("review-{name}"));
    Arc::new(Mutex::new(AppState::new(base.join("workspace"), review)))
}

/// Launches `bin`, stops in `leaf` and returns what the DWARF tools say there: the
/// `lookup_symbol fixture.c:N` result, the `frame_locals` note and the `type_layout` error.
async fn dwarf_report(base: &Path, root: &Path, bin: &str) -> (Value, String, String) {
    let state = &fresh_state(base, bin);
    let cwd = root.display().to_string();
    tool(state, "launch", json!({ "binary": bin, "cwd": cwd })).await;
    let at = format!("fixture.c:{LEAF_LINE}");
    let lookup = tool(state, "lookup_symbol", json!({ "query": at })).await;
    tool(state, "set_breakpoint", json!({ "addr": "leaf" })).await;
    let stop = cont(state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{bin}: {stop}");
    let locals = tool(state, "frame_locals", json!({})).await;
    assert_eq!(locals["vars"], json!([]), "{bin}: {locals}");
    let layout = call_tool("type_layout", json!({ "type": "pair" }), state).await;
    let layout = format!("{:#}", layout.expect_err("no type_layout without DWARF"));
    tool(state, "stop", json!({})).await;
    (lookup, text(&locals["note"]).to_string(), layout)
}

/// What the agent sees of the fixture's DWARF, without runtime addresses: `fixture.c:N`,
/// the backtrace at that line, the locals of leaf and main, and `struct pair`.
async fn dwarf_view(base: &Path, root: &Path, bin: &str) -> Value {
    let state = &fresh_state(base, bin);
    let cwd = root.display().to_string();
    tool(state, "launch", json!({ "binary": bin, "cwd": cwd })).await;
    let at = format!("fixture.c:{LEAF_LINE}");
    let found = tool(state, "lookup_symbol", json!({ "query": at })).await;
    let loc = &found["location"];
    tool(state, "set_breakpoint", json!({ "addr": at })).await;
    let stop = cont(state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{bin}: {stop}");
    let bt = tool(state, "backtrace", json!({ "detail": true })).await;
    let frames: Vec<&Value> = bt["frames"].as_array().unwrap()[..3]
        .iter()
        .map(|f| &f["label"])
        .collect();
    let rows = |out: &Value, keys: &[&str]| -> Vec<Value> {
        let rows = out["vars"].as_array().or(out["members"].as_array());
        let rows = rows.unwrap_or_else(|| panic!("{bin}: {out}"));
        let row = |r: &Value| keys.iter().map(|k| r[*k].clone()).collect::<Value>();
        rows.iter().map(row).collect()
    };
    let leaf = tool(state, "frame_locals", json!({ "detail": true })).await;
    let main = tool(state, "frame_locals", json!({ "frame": 2, "detail": true })).await;
    let pair = tool(
        state,
        "type_layout",
        json!({ "type": "pair", "addr": "g_pair", "detail": true }),
    )
    .await;
    tool(state, "stop", json!({})).await;
    json!({
        "lookup": [loc["symbol"], loc["offset"], loc["line"]],
        "frames": frames,
        // leaf's `p` points into the stack, which moves between runs: no values.
        "leaf": [leaf["function"], rows(&leaf, &["name", "type", "role"])],
        "main": [main["function"], rows(&main, &["name", "type", "role", "value"])],
        "pair": [pair["size"], rows(&pair, &["name", "offset", "type", "value"])],
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compressed_dwarf_reads_like_plain_dwarf() {
    // #432: SHF_COMPRESSED (zlib, zstd) and GNU .zdebug_* DWARF give the same lines,
    // locals and types as plain DWARF; a binary without DWARF says so.
    use object::CompressionFormat::{None as Plain, Zlib, Zstandard};
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-compressed-dwarf");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    build_fixture(&root);
    let gcc = |out: &str, gz: &str| {
        let args = [
            "-O0",
            "-g",
            gz,
            "-fno-omit-frame-pointer",
            "-o",
            out,
            "fixture.c",
        ];
        try_run(&root, "gcc", &args)
    };
    let objcopy = |mode: &str, out: &str| try_run(&root, "objcopy", &[mode, "fixture", out]);
    let mut variants = vec![("fixture", ".debug_info", Plain)];
    assert!(gcc("gz_zlib", "-gz=zlib"), "gcc -gz=zlib");
    variants.push(("gz_zlib", ".debug_info", Zlib));
    assert!(objcopy("--compress-debug-sections", "objcopy_zlib"));
    variants.push(("objcopy_zlib", ".debug_info", Zlib));
    if gcc("gz_zstd", "-gz=zstd") {
        variants.push(("gz_zstd", ".debug_info", Zstandard));
    } else {
        eprintln!("skipping gcc -gz=zstd: this gcc cannot write zstd DWARF");
    }
    if objcopy("--compress-debug-sections=zstd", "objcopy_zstd") {
        variants.push(("objcopy_zstd", ".debug_info", Zstandard));
    } else {
        eprintln!("skipping objcopy zstd: this objcopy cannot write zstd DWARF");
    }
    if objcopy("--compress-debug-sections=zlib-gnu", "zdebug") {
        variants.push(("zdebug", ".zdebug_info", Zlib));
    } else {
        eprintln!("skipping .zdebug_*: this objcopy cannot write zlib-gnu");
    }

    let plain = dwarf_view(&base, &root, "fixture").await;
    assert_eq!(plain["lookup"][0], "leaf", "{plain}");
    assert_eq!(plain["lookup"][2], LEAF_LINE, "{plain}");
    assert_eq!(
        plain["main"][1][0],
        json!(["x", "int", "local", "41"]),
        "{plain}"
    );
    assert_eq!(plain["pair"][0], 24, "{plain}");
    for (bin, section, format) in &variants {
        assert_eq!(
            debug_info_storage(&root.join(bin)),
            (section.to_string(), *format),
            "{bin}"
        );
        let view = dwarf_view(&base, &root, bin).await;
        assert_eq!(view, plain, "{bin} reads like plain DWARF");
    }

    // A file:line that resolves nowhere says why instead of returning a bare empty search.
    let cwd = root.display().to_string();
    let state = fresh_state(&base, "missing-line");
    tool(&state, "launch", json!({ "binary": "gz_zlib", "cwd": cwd })).await;
    let missing = tool(
        &state,
        "lookup_symbol",
        json!({ "query": "nosuchfile.c:3" }),
    )
    .await;
    assert_eq!(missing["matches"], json!([]), "{missing}");
    let note = text(&missing["note"]);
    assert!(note.starts_with("no code for nosuchfile.c:3"), "{missing}");
    tool(&state, "stop", json!({})).await;

    // Without usable DWARF every DWARF tool names the cause.
    assert!(objcopy("--strip-debug", "stripped"));
    let (lookup, locals, layout) = dwarf_report(&base, &root, "stripped").await;
    let why = "no .debug_line section (stripped or built without -g)";
    let note = text(&lookup["note"]);
    assert!(note.contains(&format!("/p1/stripped: {why}")), "{lookup}");
    // Libraries without DWARF are counted, not listed.
    assert!(note.ends_with("libraries without DWARF"), "{lookup}");
    assert!(!note.contains("libc"), "{lookup}");
    let why = "has no DWARF: no .debug_info section (stripped or built without -g)";
    assert!(locals.contains(&format!("/p1/stripped {why}")), "{locals}");
    assert!(layout.contains(why), "{layout}");

    // .gnu_debuglink: the debug info is in another file, which is named.
    assert!(objcopy("--only-keep-debug", "fixture.debug"));
    let args = [
        "--strip-debug",
        "--add-gnu-debuglink=fixture.debug",
        "fixture",
        "linked",
    ];
    assert!(try_run(&root, "objcopy", &args));
    let (lookup, locals, layout) = dwarf_report(&base, &root, "linked").await;
    let why = "its debug info is in `fixture.debug` (.gnu_debuglink), which Petard does not load";
    assert!(text(&lookup["note"]).contains(why), "{lookup}");
    assert!(locals.contains(why), "{locals}");
    assert!(layout.contains(why), "{layout}");

    // Split DWARF: lines stay in the binary, types and variables are in a .dwo.
    for (bin, version) in [("split5", "-gdwarf-5"), ("split4", "-gdwarf-4")] {
        let args = [
            "-O0",
            "-g",
            version,
            "-gsplit-dwarf",
            "-o",
            bin,
            "fixture.c",
        ];
        assert!(try_run(&root, "gcc", &args), "{bin}");
        let (lookup, locals, layout) = dwarf_report(&base, &root, bin).await;
        assert_eq!(lookup["location"]["line"], LEAF_LINE, "{bin}: {lookup}");
        for out in [&locals, &layout] {
            assert!(
                out.contains(&format!("/p1/{bin} uses split DWARF ("))
                    && out.contains(".dwo), which is not supported"),
                "{bin}: {out}"
            );
        }
    }

    // A main binary that cannot be parsed (section headers cut off; it still runs) is
    // named as unreadable rather than silently missing from the note.
    let mut elf = std::fs::read(root.join("fixture")).unwrap();
    let shoff = u64::from_le_bytes(elf[0x28..0x30].try_into().unwrap());
    elf.truncate(shoff as usize);
    std::fs::write(root.join("truncated"), elf).unwrap();
    let perms = std::fs::metadata(root.join("fixture"))
        .unwrap()
        .permissions();
    std::fs::set_permissions(root.join("truncated"), perms).unwrap();
    let state = fresh_state(&base, "truncated");
    tool(
        &state,
        "launch",
        json!({ "binary": "truncated", "cwd": cwd }),
    )
    .await;
    let at = format!("fixture.c:{LEAF_LINE}");
    let lookup = tool(&state, "lookup_symbol", json!({ "query": at })).await;
    let note = text(&lookup["note"]);
    assert!(note.contains("/p1/truncated: unreadable ELF"), "{lookup}");
    tool(&state, "stop", json!({})).await;
}

/// `force_return` targets (#481): `keep` and `k2` live in callee-saved registers across
/// every call at -O2, and `clobber` saves its own values in them, so a pop that did not
/// restore them would print the wrong `keep` / `k2`.
const FORCE_RETURN_FIXTURE: &str = r#"#include <stdio.h>
#include <stdlib.h>
int parse_calls, alloc_calls;
volatile long sink;
__attribute__((noipa)) int parse(const char *s) {
    parse_calls++;
    return atoi(s) + 1;
}
__attribute__((noipa)) void *xalloc(size_t n) {
    alloc_calls++;
    return malloc(n);
}
__attribute__((noipa)) char *make_buf(size_t n) {
    char *p = xalloc(n);
    if (!p) return NULL;
    p[0] = 'x';
    p[1] = 0;
    return p;
}
__attribute__((noipa)) double ratio(int n) {
    sink = n;
    return n / 4.0;
}
__attribute__((noipa)) long leafwork(long x) {
    sink = x;
    return x * 3;
}
__attribute__((noipa)) long clobber(long a, long b) {
    long x = leafwork(a);
    long y = leafwork(b + x);
    return x + y + a + b;
}
int main(int argc, char **argv) {
    (void)argv;
    long keep = argc * 1000 + 7;
    long k2 = keep * 3 + argc;
    int r1 = parse("41");
    int r2 = parse("1");
    printf("parse=%d,%d calls=%d\n", r1, r2, parse_calls);
    char *b = make_buf(16);
    printf("buf=%s allocs=%d\n", b ? b : "NULL path", alloc_calls);
    printf("ratio=%.2f\n", ratio(3));
    long c1 = clobber(keep + 1, k2);
    long c2 = clobber(k2, keep);
    printf("clobber=%ld,%ld keep=%ld k2=%ld\n", c1, c2, keep, k2);
    return 0;
}
"#;

/// Build `src` as `bin` with `flags` in a fresh project root registered as `p1`.
async fn gcc_state(name: &str, bin: &str, src: &str, flags: &[&str]) -> Arc<Mutex<AppState>> {
    cc_state("gcc", "c", name, bin, src, flags).await
}

/// [`gcc_state`] for a C++ source, built with g++.
async fn gxx_state(name: &str, bin: &str, src: &str, flags: &[&str]) -> Arc<Mutex<AppState>> {
    cc_state("g++", "cpp", name, bin, src, flags).await
}

async fn cc_state(
    cc: &str,
    ext: &str,
    name: &str,
    bin: &str,
    src: &str,
    flags: &[&str],
) -> Arc<Mutex<AppState>> {
    let base = scratch(name);
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    let file = format!("{bin}.{ext}");
    std::fs::write(root.join(&file), src).unwrap();
    let status = std::process::Command::new(cc)
        .args(flags)
        .args(["-g", "-o", bin, &file])
        .current_dir(&root)
        .status()
        .unwrap_or_else(|e| panic!("{cc} available (run in the Docker test container): {e}"));
    assert!(status.success(), "{bin} fixture build failed");
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    {
        let mut app = state.lock().await;
        let AppState {
            session, review, ..
        } = &mut *app;
        review
            .register_session("p1", &root, None, &session.ir)
            .expect("review session");
    }
    state
}

/// Plant a breakpoint at `addr` and run to it; removed after the hit unless `keep`.
async fn stop_at(state: &Arc<Mutex<AppState>>, addr: Value, keep: bool) -> Value {
    let bp = tool(state, "set_breakpoint", json!({ "addr": addr })).await;
    let stop = cont(state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{addr}: {stop}");
    assert_eq!(stop["stop_reason"]["breakpoint_id"], bp["id"], "{stop}");
    if !keep {
        tool(state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    }
    bp
}

fn hex_u64(v: &Value) -> u64 {
    u64::from_str_radix(text(v).trim_start_matches("0x"), 16).unwrap()
}

/// `function` of every `forced_returns` event on the IR process nodes.
async fn forced_functions(state: &Arc<Mutex<AppState>>) -> Vec<String> {
    let app = state.lock().await;
    app.session
        .ir
        .nodes
        .values()
        .filter_map(|n| n.props.get("forced_returns").and_then(Value::as_array))
        .flatten()
        .filter_map(|e| e["function"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_pops_frame_with_value() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for opt in ["-O0", "-O2"] {
        let state = gcc_state(
            &format!("debug-force-return{opt}"),
            "forced",
            FORCE_RETURN_FIXTURE,
            &[opt],
        )
        .await;
        tool(&state, "launch", json!({ "binary": "forced" })).await;
        let parse = symbol_addr(&state, "parse").await;

        // int return at the entry: parse's body never runs (parse_calls stays 0 for it).
        let bp = stop_at(&state, json!("parse"), true).await;
        let regs = tool(&state, "get_regs", json!({})).await["regs"].clone();
        let sp = regs["rsp"].as_u64().unwrap();
        let ret = tool(&state, "force_return", json!({ "value": -1 })).await;
        assert_eq!(ret["ok"], true, "{opt}: {ret}");
        assert_eq!(ret["returned_from"], "parse", "{opt}: {ret}");
        assert!(text(&ret["to"]).starts_with("main+"), "{opt}: {ret}");
        assert_eq!(ret["popped_frames"], 1, "{opt}: {ret}");
        assert_eq!(ret["exact"], true, "{opt}: {ret}");
        assert_eq!(ret["old"]["pc"].as_u64(), Some(parse), "{opt}: {ret}");
        assert_eq!(hex_u64(&ret["old"]["sp_hex"]), sp, "{opt}: {ret}");
        assert_eq!(hex_u64(&ret["new"]["sp_hex"]), sp + 8, "{opt}: {ret}");
        assert_eq!(ret["value"]["rax_i64"], -1, "{opt}: {ret}");
        assert_eq!(
            ret["value"]["rax_hex"], "0xffffffffffffffff",
            "{opt}: {ret}"
        );
        assert_eq!(
            ret["registers"]["rip"]["old"],
            format!("0x{parse:x}"),
            "{opt}: {ret}"
        );
        // The thread sat on the breakpoint mid step-off: its int3 is back in place.
        assert_eq!(ret["breakpoint_rearmed"], bp["id"], "{opt}: {ret}");
        let now = tool(&state, "get_regs", json!({})).await["regs"].clone();
        assert_eq!(now["rax"].as_u64(), Some(u64::MAX), "{opt}: {now}");
        assert_eq!(now["rip"].as_u64(), ret["new"]["pc"].as_u64(), "{opt}");
        assert_eq!(now["rsp"].as_u64(), Some(sp + 8), "{opt}");
        // The re-planted breakpoint catches the second call; that one runs normally.
        let again = cont(&state).await;
        assert_eq!(
            again["stop_reason"]["breakpoint_id"], bp["id"],
            "{opt}: {again}"
        );
        tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;

        // Pointer return (B-13 step 3): the allocator wrapper returns NULL and the
        // caller's NULL path runs.
        stop_at(&state, json!("xalloc"), false).await;
        let null = tool(&state, "force_return", json!({ "value": 0 })).await;
        assert_eq!(null["returned_from"], "xalloc", "{opt}: {null}");
        assert!(text(&null["to"]).starts_with("make_buf+"), "{opt}: {null}");

        // double return in xmm0; rax is left alone.
        stop_at(&state, json!("ratio"), false).await;
        let f = tool(&state, "force_return", json!({ "float": 2.5 })).await;
        assert_eq!(f["value"]["xmm0"], 2.5, "{opt}: {f}");
        assert_eq!(f["exact"], true, "{opt}: {f}");
        assert!(f["value"].get("rax").is_none(), "{opt}: {f}");

        // Mid-function, past the prologue: stop in clobber right after its first call,
        // then return from it. CFI restores what clobber saved (rbx at -O2, where there
        // is no frame pointer).
        stop_at(&state, json!("leafwork"), false).await;
        stop_at(&state, json!("*(u64)$rsp"), false).await;
        let mid = tool(&state, "force_return", json!({ "value": 5 })).await;
        assert_eq!(mid["returned_from"], "clobber", "{opt}: {mid}");
        assert_eq!(mid["exact"], true, "{opt}: {mid}");
        assert_eq!(mid["popped"][0]["unwound_by"], "cfi", "{opt}: {mid}");
        let restored: Vec<&str> = mid["restored"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let want = if opt == "-O2" { "rbx" } else { "rbp" };
        assert!(restored.contains(&want), "{opt}: {mid}");
        // clobber left at least one of them different from main's value; the printed
        // keep / k2 below prove they were put back.
        assert!(
            restored.iter().any(|r| mid["registers"].get(*r).is_some()),
            "{opt}: {mid}"
        );

        // Nested: from leafwork, pop leafwork and clobber (frame 1) in one call.
        stop_at(&state, json!("leafwork"), false).await;
        let nested = tool(&state, "force_return", json!({ "value": 6, "frame": 1 })).await;
        assert_eq!(nested["popped_frames"], 2, "{opt}: {nested}");
        assert_eq!(nested["returned_from"], "clobber", "{opt}: {nested}");
        assert!(
            text(&nested["popped"][0]["label"]).starts_with("leafwork"),
            "{opt}: {nested}"
        );
        assert!(text(&nested["to"]).starts_with("main+"), "{opt}: {nested}");

        assert_eq!(
            forced_functions(&state).await,
            ["parse", "xalloc", "ratio", "clobber", "clobber"],
            "{opt}: IR process node evidence"
        );

        let exit = cont_to_exit(&state).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{opt}: {exit}");
        let out = tool(&state, "read_output", json!({})).await;
        assert_eq!(
            out["stdout"]["text"],
            "parse=-1,2 calls=1\nbuf=NULL path allocs=0\nratio=2.50\n\
             clobber=5,6 keep=1007 k2=3022\n",
            "{opt}: {out}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_without_cfi_is_exact_only_at_the_entry() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    // No .eh_frame for the fixture's own functions; rbp is a frame pointer.
    let state = gcc_state(
        "debug-force-return-nocfi",
        "nocfi",
        FORCE_RETURN_FIXTURE,
        &[
            "-O0",
            "-fno-asynchronous-unwind-tables",
            "-fno-unwind-tables",
            "-fno-omit-frame-pointer",
        ],
    )
    .await;
    tool(&state, "launch", json!({ "binary": "nocfi" })).await;

    // At the first instruction nothing is pushed yet: rip = [rsp], rsp += 8 is exact.
    stop_at(&state, json!("parse"), false).await;
    let entry = tool(&state, "force_return", json!({ "value": "-1" })).await;
    assert_eq!(entry["exact"], true, "{entry}");
    assert_eq!(entry["popped"][0]["unwound_by"], "entry", "{entry}");
    assert_eq!(entry["value"]["rax_i64"], -1, "{entry}");

    // Past the prologue (the `parse_calls++` line): refused, and nothing changes.
    stop_at(&state, json!("nocfi.c:6"), false).await;
    let before = tool(&state, "get_regs", json!({})).await["regs"].clone();
    let refused = call_tool("force_return", json!({ "value": 7 }), &state)
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.starts_with("unsafe_pop: "), "{refused}");
    assert!(refused.contains("no CFI"), "{refused}");
    assert!(refused.contains("force: true"), "{refused}");
    let after = tool(&state, "get_regs", json!({})).await["regs"].clone();
    assert_eq!(before, after, "a refused pop writes nothing");

    // force: true pops through the frame pointer and says it may be inexact.
    let forced = tool(&state, "force_return", json!({ "value": 7, "force": true })).await;
    assert_eq!(forced["exact"], false, "{forced}");
    assert_eq!(
        forced["popped"][0]["unwound_by"], "frame_pointer",
        "{forced}"
    );
    assert!(
        forced["warnings"][0].as_str().unwrap().contains("no CFI"),
        "{forced}"
    );
    assert!(text(&forced["to"]).starts_with("main+"), "{forced}");

    // Other refusals: past the outermost frame, and a non-integer value.
    stop_at(&state, json!("xalloc"), false).await;
    let deep = call_tool("force_return", json!({ "frame": 200 }), &state)
        .await
        .unwrap_err()
        .to_string();
    assert!(deep.starts_with("cannot pop frame 200"), "{deep}");
    let bad = call_tool("force_return", json!({ "value": 1.5 }), &state)
        .await
        .unwrap_err()
        .to_string();
    assert!(bad.contains("not an integer"), "{bad}");

    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    let stdout = text(&out["stdout"]["text"]);
    // Neither parse body reached `parse_calls++`.
    assert!(stdout.starts_with("parse=-1,7 calls=0\n"), "{stdout}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_refuses_a_thread_holding_an_unreported_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _, h, tick, bp) = hold_a_tick_trap("debug-force-return-held").await;
    tool(&state, "select_thread", json!({ "tid": h })).await;
    let err = call_tool("force_return", json!({ "value": 0 }), &state)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("not reported"), "{err}");
    let (pcs, held) = thread_pcs(&state).await;
    assert_eq!(held.len(), 1, "the held stop is untouched: {held:?}");
    assert!(pcs.contains(&(h, tick + 1)), "{pcs:?}");
    tool(&state, "remove_breakpoint", json!({ "id": bp })).await;
    release_and_exit(&state).await;
}

/// Returns `force_return` cannot fill in: a struct over 16 bytes (sret), a `long double`
/// (x87), and a 16-byte struct placed by the ABI's field classification. `half` and
/// `twice` are forced with the value in the wrong register class (#548).
const FORCE_RETURN_TYPES_FIXTURE: &str = r#"#include <stdio.h>
struct big { long a[4]; };
struct pair { long a, b; };
__attribute__((noipa)) struct big mkbig(long x) {
    struct big b = {{x, x + 1, x + 2, x + 3}};
    return b;
}
__attribute__((noipa)) long double ld(int n) { return n / 3.0L; }
__attribute__((noipa)) struct pair mkpair(long x) {
    struct pair p = {x, x * 2};
    return p;
}
__attribute__((noipa)) double half(int n) { return n / 2.0; }
__attribute__((noipa)) long twice(long n) { return n * 2; }
int main(void) {
    struct big b = mkbig(5);
    long double v = ld(3);
    struct pair p = mkpair(4);
    double h1 = half(3);
    double h2 = half(5);
    long t = twice(4);
    (void)h1;
    (void)t;
    printf("big=%ld ld=%.1Lf pair=%ld,%ld half=%.2f\n", b.a[0], v, p.a, p.b, h2);
    return 0;
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_refuses_sret_and_long_double_returns() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = gcc_state(
        "debug-force-return-types",
        "rtypes",
        FORCE_RETURN_TYPES_FIXTURE,
        &["-O0"],
    )
    .await;
    tool(&state, "launch", json!({ "binary": "rtypes" })).await;
    let err = |args: Value| {
        let state = Arc::clone(&state);
        async move {
            call_tool("force_return", args, &state)
                .await
                .unwrap_err()
                .to_string()
        }
    };

    // Argument checks come first.
    let bad_frame = err(json!({ "frame": -1 })).await;
    assert!(bad_frame.contains("non-negative integer"), "{bad_frame}");
    let lone_size = err(json!({ "float_size": 4 })).await;
    assert!(lone_size.contains("float_size needs float"), "{lone_size}");

    // sret: refused unless force; forced, it is not exact.
    stop_at(&state, json!("mkbig"), false).await;
    let sret = err(json!({ "value": 0 })).await;
    assert!(sret.starts_with("unsafe_pop: "), "{sret}");
    assert!(sret.contains("sret"), "{sret}");
    // rax must still hold the sret pointer (rdi at entry), which the caller may use.
    let forced = tool(
        &state,
        "force_return",
        json!({ "value": "$rdi", "force": true }),
    )
    .await;
    assert_eq!(forced["exact"], false, "{forced}");
    assert!(text(&forced["warnings"][0]).contains("sret"), "{forced}");
    assert_eq!(
        forced["registers"]["orig_rax"],
        Value::Null,
        "unchanged at a breakpoint"
    );

    // long double: refused, and nothing was written.
    stop_at(&state, json!("ld"), false).await;
    let before = tool(&state, "get_regs", json!({})).await["regs"].clone();
    let x87 = err(json!({ "float": 1.0 })).await;
    assert!(x87.contains("long double"), "{x87}");
    assert!(x87.contains("x87"), "{x87}");
    let after = tool(&state, "get_regs", json!({})).await["regs"].clone();
    assert_eq!(before, after, "a refused pop writes nothing");

    // A 16-byte struct goes ahead with {rax, rdx}, flagged as not exact.
    stop_at(&state, json!("mkpair"), false).await;
    let pair = tool(
        &state,
        "force_return",
        json!({ "value": { "rax": 7, "rdx": 8 } }),
    )
    .await;
    assert_eq!(pair["exact"], false, "{pair}");
    assert!(text(&pair["warnings"][0]).contains("aggregate"), "{pair}");
    assert_eq!(pair["value"]["rdx"], 8, "{pair}");

    // A double forced with only value: rax is set, but the caller reads xmm0 (#548).
    stop_at(&state, json!("half"), false).await;
    let int_only = tool(&state, "force_return", json!({ "value": 7 })).await;
    assert_eq!(int_only["exact"], false, "{int_only}");
    let why = text(&int_only["warnings"][0]);
    assert!(why.contains("xmm0") && why.contains("float"), "{int_only}");
    // Forced with float, it is exact and the caller prints the value.
    stop_at(&state, json!("half"), false).await;
    let fl = tool(&state, "force_return", json!({ "float": 9.25 })).await;
    assert_eq!(fl["exact"], true, "{fl}");
    assert!(fl.get("warnings").is_none(), "{fl}");
    // An integer forced with only float: the caller reads a stale rax.
    stop_at(&state, json!("twice"), false).await;
    let fl_only = tool(&state, "force_return", json!({ "float": 1.0 })).await;
    assert_eq!(fl_only["exact"], false, "{fl_only}");
    let why = text(&fl_only["warnings"][0]);
    assert!(why.contains("rax") && why.contains("value"), "{fl_only}");

    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    let stdout = text(&out["stdout"]["text"]);
    assert!(stdout.ends_with(" ld=1.0 pair=7,8 half=9.25\n"), "{stdout}");
}

/// An 8-byte C++ class with a user destructor is returned through a hidden pointer like
/// an sret struct; an 8-byte trivial one comes back in rax (#548).
const FORCE_RETURN_CPP_FIXTURE: &str = r#"#include <cstdio>
volatile long sink;
struct Handle {
    long fd;
    explicit Handle(long f) : fd(f) {}
    ~Handle() { sink = fd; }
};
struct Plain { long a; };
extern "C" __attribute__((noipa)) Handle open_handle(long f) {
    sink = f;
    return Handle(f);
}
extern "C" __attribute__((noipa)) Plain mkplain(long x) {
    sink = x;
    Plain p = {x};
    return p;
}
int main() {
    Handle h1 = open_handle(3);
    Handle h2 = open_handle(4);
    Plain p = mkplain(5);
    std::printf("fd=%ld plain=%ld\n", h2.fd, p.a);
    return 0;
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_treats_nontrivial_cpp_class_as_sret() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = gxx_state(
        "debug-force-return-cpp",
        "rcpp",
        FORCE_RETURN_CPP_FIXTURE,
        &["-O0"],
    )
    .await;
    tool(&state, "launch", json!({ "binary": "rcpp" })).await;

    // Refused unless force, and nothing is written.
    stop_at(&state, json!("open_handle"), false).await;
    let before = tool(&state, "get_regs", json!({})).await["regs"].clone();
    let err = call_tool("force_return", json!({ "value": "$rdi" }), &state)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("unsafe_pop: "), "{err}");
    assert!(err.contains("sret") && err.contains("non-trivial"), "{err}");
    assert!(err.contains("(8 bytes)"), "{err}");
    let after = tool(&state, "get_regs", json!({})).await["regs"].clone();
    assert_eq!(before, after, "a refused pop writes nothing");
    let forced = tool(
        &state,
        "force_return",
        json!({ "value": "$rdi", "force": true }),
    )
    .await;
    assert_eq!(forced["exact"], false, "{forced}");
    assert!(text(&forced["warnings"][0]).contains("sret"), "{forced}");

    // A trivial 8-byte class is a small aggregate in rax, not sret.
    stop_at(&state, json!("mkplain"), false).await;
    let plain = tool(&state, "force_return", json!({ "value": 9 })).await;
    assert_eq!(plain["exact"], false, "{plain}");
    assert!(text(&plain["warnings"][0]).contains("aggregate"), "{plain}");

    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    let stdout = text(&out["stdout"]["text"]);
    assert_eq!(stdout, "fd=4 plain=9\n", "{out}");
}

/// `float` and `double` returns forced with and without a matching `float_size` (#552).
const FORCE_RETURN_WIDTH_FIXTURE: &str = r#"#include <stdio.h>
volatile long sink;
__attribute__((noinline)) float fhalf(int n) {
    sink = n;
    return n / 2.0f;
}
__attribute__((noinline)) double dhalf(int n) {
    sink = n;
    return n / 2.0;
}
int main(void) {
    float a = fhalf(1);
    float b = fhalf(2);
    double c = dhalf(3);
    printf("a=%.3f b=%.3f c=%.3f\n", a, b, c);
    return 0;
}
"#;

/// #552: `float` is written at the DWARF return type's width; a `float_size` that
/// disagrees is converted and reported with `exact: false`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_converts_float_width_to_the_return_type() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for cc in compilers("gcc", "clang") {
        let state = cc_state(
            cc,
            "c",
            &format!("debug-552-width-{cc}"),
            "fw",
            FORCE_RETURN_WIDTH_FIXTURE,
            &["-O0"],
        )
        .await;
        tool(&state, "launch", json!({ "binary": "fw" })).await;

        // No float_size: a float return gets a 4-byte float, exactly.
        stop_at(&state, json!("fhalf"), false).await;
        let exact = tool(&state, "force_return", json!({ "float": 2.5 })).await;
        assert_eq!(exact["exact"], true, "{cc}: {exact}");
        assert_eq!(exact["value"]["float_size"], 4, "{cc}: {exact}");

        // float_size 8 for a float return: converted, not exact.
        stop_at(&state, json!("fhalf"), false).await;
        let wide = tool(
            &state,
            "force_return",
            json!({ "float": 1.5, "float_size": 8 }),
        )
        .await;
        assert_eq!(wide["exact"], false, "{cc}: {wide}");
        let why = text(&wide["warnings"][0]);
        assert!(
            why.contains("float_size 8") && why.contains("4-byte"),
            "{cc}: {wide}"
        );
        assert_eq!(wide["value"]["float_size"], 4, "{cc}: {wide}");

        // float_size 4 for a double return: converted, not exact.
        stop_at(&state, json!("dhalf"), false).await;
        let narrow = tool(
            &state,
            "force_return",
            json!({ "float": 0.75, "float_size": 4 }),
        )
        .await;
        assert_eq!(narrow["exact"], false, "{cc}: {narrow}");
        let why = text(&narrow["warnings"][0]);
        assert!(
            why.contains("float_size 4") && why.contains("8-byte"),
            "{cc}: {narrow}"
        );

        let exit = cont_to_exit(&state).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{cc}: {exit}");
        let out = tool(&state, "read_output", json!({})).await;
        let stdout = text(&out["stdout"]["text"]);
        assert_eq!(stdout, "a=2.500 b=1.500 c=0.750\n", "{cc}: {out}");
    }
}

/// Classes that are or are not trivial for the purposes of calls (#552): dynamic ones
/// (a virtual function, an inherited vptr, a virtual base) and one whose copy and move
/// constructors are all deleted go through a hidden pointer; one with a deleted copy and
/// a defaulted move constructor comes back in rax.
const FORCE_RETURN_ITANIUM_FIXTURE: &str = r#"#include <cstdio>
volatile long sink;
struct Dyn {
    long a;
    virtual long get() const { return a; }
};
struct DynKid : Dyn {};
struct VBase { long a; };
struct VKid : virtual VBase {};
struct MoveOnly {
    long a;
    explicit MoveOnly(long x) : a(x) {}
    MoveOnly(const MoveOnly &) = delete;
    MoveOnly(MoveOnly &&) = default;
};
struct NoCopy {
    long a;
    explicit NoCopy(long x) : a(x) {}
    NoCopy(const NoCopy &) = delete;
};
extern "C" __attribute__((noinline)) Dyn mkdyn(long x) {
    sink = x;
    Dyn d;
    d.a = x;
    return d;
}
extern "C" __attribute__((noinline)) DynKid mkkid(long x) {
    sink = x;
    DynKid d;
    d.a = x;
    return d;
}
extern "C" __attribute__((noinline)) VKid mkvkid(long x) {
    sink = x;
    VKid v;
    v.a = x;
    return v;
}
extern "C" __attribute__((noinline)) MoveOnly mkmove(long x) {
    sink = x;
    return MoveOnly(x);
}
extern "C" __attribute__((noinline)) NoCopy mknocopy(long x) {
    sink = x;
    return NoCopy(x);
}
int main() {
    Dyn d = mkdyn(1);
    DynKid k = mkkid(2);
    VKid v = mkvkid(3);
    MoveOnly m = mkmove(4);
    NoCopy n = mknocopy(5);
    std::printf("%ld %ld %ld %ld %ld\n", d.get(), k.get(), v.a, m.a, n.a);
    return 0;
}
"#;

/// #552: the Itanium "non-trivial for the purposes of calls" rule for dynamic classes and
/// deleted copy constructors, with g++ (no DW_AT_calling_convention) and clang++.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_applies_itanium_trivial_for_calls_rule() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for cc in compilers("g++", "clang++") {
        let state = cc_state(
            cc,
            "cpp",
            &format!("debug-552-itanium-{cc}"),
            "ita",
            FORCE_RETURN_ITANIUM_FIXTURE,
            &["-O0", "-std=c++17"],
        )
        .await;
        tool(&state, "launch", json!({ "binary": "ita" })).await;
        // sret: refused, naming why; the function then runs to its real return.
        // gcc writes no DW_AT_calling_convention, so the reason is Petard's own reading
        // of the class (the vptr of DynKid is Dyn's); clang's attribute decides.
        for (func, class, dynamic) in [
            ("mkdyn", "Dyn", "Dyn is dynamic"),
            ("mkkid", "DynKid", "Dyn is dynamic"),
            ("mkvkid", "VKid", "VKid is dynamic (a virtual base)"),
        ] {
            let why = if cc == "g++" {
                dynamic.to_string()
            } else {
                format!("{class} DW_CC_pass_by_reference")
            };
            stop_at(&state, json!(func), false).await;
            let err = call_tool("force_return", json!({ "value": "$rdi" }), &state)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.starts_with("unsafe_pop: "), "{cc} {func}: {err}");
            assert!(
                err.contains(&format!("returns struct {class} (")) && err.contains("sret"),
                "{cc} {func}: {err}"
            );
            assert!(err.contains(&why), "{cc} {func}: {err}");
        }
        // A deleted copy and a defaulted move constructor: trivial for calls, in rax.
        stop_at(&state, json!("mkmove"), false).await;
        let moved = tool(&state, "force_return", json!({ "value": 40 })).await;
        assert_eq!(moved["exact"], false, "{cc}: {moved}");
        let why = text(&moved["warnings"][0]);
        assert!(
            why.contains("aggregate") && !why.contains("sret"),
            "{cc}: {moved}"
        );
        // Only a deleted copy constructor (no move constructor is declared): sret.
        stop_at(&state, json!("mknocopy"), false).await;
        let err = call_tool("force_return", json!({ "value": "$rdi" }), &state)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("unsafe_pop: "), "{cc}: {err}");
        assert!(
            err.contains("returns struct NoCopy (8 bytes)"),
            "{cc}: {err}"
        );
        if cc == "g++" {
            // gcc writes no DW_AT_calling_convention: Petard's own reading of the class.
            assert!(err.contains("all deleted"), "{cc}: {err}");
        }

        let exit = cont_to_exit(&state).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{cc}: {exit}");
        let out = tool(&state, "read_output", json!({})).await;
        let stdout = text(&out["stdout"]["text"]);
        assert_eq!(stdout, "1 2 3 40 5\n", "{cc}: {out}");
    }
}

/// A defaulted copy constructor, a user-provided one with a compiled body, and a class
/// with none (#552).
const FORCE_RETURN_DWARF4_FIXTURE: &str = r#"#include <cstdio>
volatile long sink;
struct Defaulted {
    long a;
    explicit Defaulted(long x) : a(x) {}
    Defaulted(const Defaulted &) = default;
};
struct Provided {
    long a;
    explicit Provided(long x) : a(x) {}
    Provided(const Provided &o) : a(o.a) { sink = o.a; }
};
struct Plain { long a; };
extern "C" __attribute__((noinline)) Defaulted mkdefaulted(long x) {
    sink = x;
    return Defaulted(x);
}
extern "C" __attribute__((noinline)) Provided mkprovided(long x) {
    sink = x;
    return Provided(x);
}
extern "C" __attribute__((noinline)) Plain mkplain(long x) {
    sink = x;
    Plain p = {x};
    return p;
}
int main() {
    Defaulted d = mkdefaulted(1);
    Provided p = mkprovided(2);
    Provided q = p;
    Plain l = mkplain(3);
    std::printf("%ld %ld %ld\n", d.a, q.a, l.a);
    return 0;
}
"#;

/// #552: without DW_AT_calling_convention (gcc) and DW_AT_defaulted (strict DWARF 4), a
/// declared `= default` copy constructor cannot be told from a user-provided one: the
/// class is refused as possibly sret and forced only with `exact: false`. A compiled body
/// still proves a user-provided one. With gcc's DWARF 5 the same class is trivial. clang
/// in strict DWARF 4 also drops DW_AT_calling_convention and is read the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_is_inexact_when_strict_dwarf4_cannot_classify_a_class() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let mut runs = vec![("g++", true), ("g++", false)];
    if compilers("g++", "clang++").contains(&"clang++") {
        runs.push(("clang++", true));
    }
    for (cc, strict) in runs {
        let flags: &[&str] = if strict {
            &["-O0", "-gdwarf-4", "-gstrict-dwarf"]
        } else {
            &["-O0", "-gdwarf-5"]
        };
        let state = cc_state(
            cc,
            "cpp",
            &format!("debug-552-dwarf4-{cc}-{strict}"),
            "d4",
            FORCE_RETURN_DWARF4_FIXTURE,
            flags,
        )
        .await;
        tool(&state, "launch", json!({ "binary": "d4" })).await;

        stop_at(&state, json!("mkdefaulted"), false).await;
        let forced = if strict {
            let err = call_tool("force_return", json!({ "value": 11 }), &state)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.starts_with("unsafe_pop: "), "{err}");
            assert!(
                err.contains("may return struct Defaulted (8 bytes)")
                    && err.contains("does not mark = default"),
                "{cc}: {err}"
            );
            let forced = tool(
                &state,
                "force_return",
                json!({ "value": 11, "force": true }),
            )
            .await;
            assert!(
                text(&forced["warnings"][0]).contains("may return"),
                "{cc}: {forced}"
            );
            forced
        } else {
            let forced = tool(&state, "force_return", json!({ "value": 11 })).await;
            assert!(
                text(&forced["warnings"][0]).contains("aggregate"),
                "{cc}: {forced}"
            );
            forced
        };
        assert_eq!(forced["exact"], false, "{cc}: {forced}");

        // A body for the copy constructor in the unit: certainly user-provided.
        stop_at(&state, json!("mkprovided"), false).await;
        let err = call_tool("force_return", json!({ "value": "$rdi" }), &state)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("returns struct Provided (8 bytes)")
                && err.contains("user-provided copy or move constructor"),
            "{cc} strict={strict}: {err}"
        );

        // No user-declared special members: a small aggregate either way.
        stop_at(&state, json!("mkplain"), false).await;
        let plain = tool(&state, "force_return", json!({ "value": 13 })).await;
        assert!(
            text(&plain["warnings"][0]).contains("aggregate"),
            "{cc}: {plain}"
        );

        let exit = cont_to_exit(&state).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{cc}: {exit}");
        let out = tool(&state, "read_output", json!({})).await;
        let stdout = text(&out["stdout"]["text"]);
        assert_eq!(stdout, "11 2 13\n", "{cc} strict={strict}: {out}");
    }
}

/// Classes defined out of line in a second unit (#619): clang's limited debug info leaves
/// only a declaration of them in the unit that returns them.
const FORCE_RETURN_KEY_UNIT: &str = r#"struct Poly { long a; virtual ~Poly(); virtual long get() const; };
Poly::~Poly() {}
long Poly::get() const { return a; }
struct ExtCopy { long a; explicit ExtCopy(long x); ExtCopy(const ExtCopy &o); };
ExtCopy::ExtCopy(long x) : a(x) {}
ExtCopy::ExtCopy(const ExtCopy &o) : a(o.a) {}
"#;

/// Every one of these is returned through a hidden pointer; each hides it behind
/// something the class reader must not give up on as "trivial" (#619): deep nesting,
/// typedef and array hops, a copy constructor with a default argument, a type unit, a
/// class only declared in this unit.
const FORCE_RETURN_HIDDEN_SRET_FIXTURE: &str = r#"#include <cstdio>
volatile long sink;
struct R { long a; ~R() { sink = 1; } };
struct MemDtor { long a; R r; };
struct L9 { R r; }; struct L8 { L9 x; }; struct L7 { L8 x; }; struct L6 { L7 x; };
struct L5 { L6 x; }; struct L4 { L5 x; }; struct L3 { L4 x; }; struct L2 { L3 x; };
struct L1 { L2 x; }; struct Deep { L1 x; };
typedef struct { R r; } TA; typedef const TA TB[1]; typedef struct { TB b; } TC_;
typedef TC_ TD[1]; typedef struct { TD d; } TE; typedef TE TF[1];
typedef struct { TF f; } TypedefNest;
template <class T> struct W { T t; };
using WDeep = W<W<W<W<W<W<W<W<W<R>>>>>>>>>;
struct CopyDefArg {
    long a;
    CopyDefArg(long x) : a(x) {}
    CopyDefArg(const CopyDefArg &o, int = 0) : a(o.a) { sink = 4; }
};
struct Poly { long a; virtual ~Poly(); virtual long get() const; };
struct HoldPoly { Poly p; };
struct ExtCopy { long a; explicit ExtCopy(long x); ExtCopy(const ExtCopy &o); };
// Two copy constructors: a trivial one does not make the other a non-copy one (#620).
struct TwoCopy {
    long a;
    TwoCopy(long x) : a(x) {}
    TwoCopy(const TwoCopy &) = default;
    TwoCopy(TwoCopy &o, long = 0) : a(o.a) { sink = 5; }
};
#define MK(T, name, init) \
    extern "C" __attribute__((noinline)) T name(long x) { sink = x; return init; }
MK(MemDtor, mk_memdtor, (MemDtor{x, {}}))
MK(Deep, mk_deep, Deep{})
MK(TypedefNest, mk_tdnest, TypedefNest{})
MK(WDeep, mk_wdeep, WDeep{})
MK(CopyDefArg, mk_copydefarg, CopyDefArg(x))
MK(HoldPoly, mk_holdpoly, HoldPoly{})
MK(ExtCopy, mk_extcopy, ExtCopy(x))
MK(TwoCopy, mk_twocopy, TwoCopy(x))
int main() {
    mk_memdtor(1); mk_deep(2); mk_tdnest(3); mk_wdeep(4);
    mk_copydefarg(5); mk_holdpoly(6); mk_extcopy(7); mk_twocopy(8);
    std::puts("done");
    return 0;
}
"#;

/// #619: whatever the class reader cannot follow (nesting deeper than its limit, a type
/// unit, a class only declared here, a copy constructor whose extra parameters may have no
/// default) refuses the pop instead of calling the class trivial. g++ with and without
/// -fdebug-types-section, clang++ with its default limited debug info.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_never_pops_a_hidden_sret_return() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let key = std::env::temp_dir().join(format!("petard-619-key-{}.cpp", std::process::id()));
    std::fs::write(&key, FORCE_RETURN_KEY_UNIT).unwrap();
    let key = key.to_str().unwrap().to_string();
    let mut runs = vec![("g++", false), ("g++", true)];
    if compilers("g++", "clang++").contains(&"clang++") {
        runs.push(("clang++", false));
    }
    for (cc, types) in runs {
        let mut flags = vec!["-O0", "-std=c++17", "-w"];
        if types {
            flags.push("-fdebug-types-section");
        }
        flags.push(&key);
        let state = cc_state(
            cc,
            "cpp",
            &format!("debug-619-{cc}-{types}"),
            "hs",
            FORCE_RETURN_HIDDEN_SRET_FIXTURE,
            &flags,
        )
        .await;
        tool(&state, "launch", json!({ "binary": "hs" })).await;
        for func in [
            "mk_memdtor",
            "mk_deep",
            "mk_tdnest",
            "mk_wdeep",
            "mk_copydefarg",
            "mk_holdpoly",
            "mk_extcopy",
            "mk_twocopy",
        ] {
            stop_at(&state, json!(func), false).await;
            let err = call_tool("force_return", json!({ "value": 0 }), &state)
                .await
                .map(|v| v.to_string())
                .expect_err(&format!("{cc} types={types} {func}: popped an sret return"))
                .to_string();
            assert!(
                err.starts_with("unsafe_pop: ") && err.contains("sret"),
                "{cc} types={types} {func}: {err}"
            );
        }
        let exit = cont_to_exit(&state).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{cc}: {exit}");
        let out = tool(&state, "read_output", json!({})).await;
        assert_eq!(text(&out["stdout"]["text"]), "done\n", "{cc}: {out}");
    }
}

/// A `_Float16` return and float values that underflow (#619).
const FORCE_RETURN_HALF_FIXTURE: &str = r#"#include <stdio.h>
volatile long sink;
__attribute__((noinline)) _Float16 h(int n) { sink = n; return (_Float16)(n / 2.0f); }
__attribute__((noinline)) float f(int n) { sink = n; return n / 2.0f; }
int main(void) {
    _Float16 a = h(1);
    float b = f(2);
    float c = f(3);
    printf("a=%.4f b=%g c=%g\n", (double)a, b, c);
    return 0;
}
"#;

/// #619: a float width force_return does not write is refused; a value that underflows a
/// float is inexact.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_return_refuses_half_floats_and_flags_float_underflow() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = gcc_state("debug-619-half", "hf", FORCE_RETURN_HALF_FIXTURE, &["-O0"]).await;
    tool(&state, "launch", json!({ "binary": "hf" })).await;
    stop_at(&state, json!("h"), false).await;
    let err = call_tool("force_return", json!({ "float": 1.5 }), &state)
        .await
        .map(|v| v.to_string())
        .expect_err("a _Float16 return was popped")
        .to_string();
    assert!(
        err.starts_with("unsafe_pop: ") && err.contains("_Float16 (2 bytes)"),
        "{err}"
    );
    // Underflow to zero, then to a denormal.
    stop_at(&state, json!("f"), false).await;
    let zero = tool(&state, "force_return", json!({ "float": 1e-50 })).await;
    assert_eq!(zero["exact"], false, "{zero}");
    assert!(
        text(&zero["warnings"][0]).contains("below the normal float range"),
        "{zero}"
    );
    stop_at(&state, json!("f"), false).await;
    let denormal = tool(&state, "force_return", json!({ "float": 1e-40 })).await;
    assert_eq!(denormal["exact"], false, "{denormal}");
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    let stdout = text(&out["stdout"]["text"]);
    // The denormal keeps fewer bits: 1e-40 comes back as 9.99995e-41.
    assert_eq!(stdout, "a=0.5000 b=0 c=9.99995e-41\n", "{out}");
}

/// One process event per mode, then `tick(child pid or status)` (#485).
const PROC_EVENTS_FIXTURE: &str = r#"#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <pthread.h>
#include <sys/wait.h>
#include <spawn.h>
extern char **environ;
volatile long ticks;
__attribute__((noinline)) void tick(long v) { ticks += v; }
static void *worker(void *arg) { return arg; }
static pid_t fork_and_reap(void) {
    pid_t p = fork();
    if (p == 0) _exit(0);
    waitpid(p, NULL, 0);
    return p;
}
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "";
    if (!strcmp(mode, "fork")) {
        tick(fork_and_reap());
    } else if (!strcmp(mode, "attach")) {
        usleep(500000); /* time for a test to attach before the fork */
        tick(fork_and_reap());
    } else if (!strcmp(mode, "system")) {
        tick(system("true"));
    } else if (!strcmp(mode, "exec")) {
        char *args[] = {argv[0], "after", NULL};
        execv("/proc/self/exe", args);
        return 1;
    } else if (!strcmp(mode, "thread")) {
        pthread_t t;
        pthread_create(&t, NULL, worker, NULL);
        pthread_join(t, NULL);
        tick(0);
    } else if (!strcmp(mode, "many")) {
        for (int i = 0; i < 40; i++) fork_and_reap();
        tick(0);
    } else if (!strcmp(mode, "threads_then_fork")) {
        for (int i = 0; i < 40; i++) {
            pthread_t t;
            pthread_create(&t, NULL, worker, NULL);
            pthread_join(t, NULL);
        }
        tick(fork_and_reap());
    } else if (!strcmp(mode, "spawn")) {
        /* String constants on the stack: an unwind that falls off glibc's clone
           must not report one of these .rodata pointers as the caller. */
        char *args[] = {"true", "a", "b", "c", NULL};
        pid_t p;
        int status = -1;
        if (posix_spawn(&p, "/bin/true", NULL, NULL, args, environ) == 0)
            waitpid(p, &status, 0);
        tick(status);
    }
    printf("mode=%s\n", mode);
    return 0;
}
"#;

fn events_of<'a>(stop: &'a Value, kind: &str) -> Vec<&'a Value> {
    stop["stop_reason"]["events"]
        .as_array()
        .map(|a| a.iter().filter(|e| e["kind"] == kind).collect())
        .unwrap_or_default()
}

/// Launch `pe <mode>` with a breakpoint on `tick` and continue to it.
async fn proc_events_to_tick(dir: &str, mode: &str) -> (Arc<Mutex<AppState>>, Value, Value) {
    let (state, _root) = pthread_state(dir, "pe", PROC_EVENTS_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "pe", "args": [mode] })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    (state, launched, stop)
}

/// The fork event names the child `tick` got, and the exit stop does not repeat it.
async fn assert_fork_reported(state: &Arc<Mutex<AppState>>, pid: i64, stop: &Value) {
    let forks = events_of(stop, "fork");
    assert_eq!(forks.len(), 1, "{stop}");
    assert_eq!(forks[0]["tid"].as_i64(), Some(pid), "{stop}");
    assert!(
        text(&forks[0]["at"]).to_ascii_lowercase().contains("fork"),
        "{stop}"
    );
    assert!(
        text(&forks[0]["caller"]).starts_with("fork_and_reap+"),
        "{stop}"
    );
    let child = tool(state, "get_regs", json!({})).await["regs"]["rdi"].clone();
    assert_eq!(forks[0]["child_pid"], child, "{stop}");
    // Launched: through the exiting stop (#490); attached: straight to the exit.
    let mut exit = cont(state).await;
    if exit["stop_reason"]["kind"] == "exiting" {
        assert!(exit["stop_reason"].get("events").is_none(), "{exit}");
        exit = cont(state).await;
    }
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert!(exit["stop_reason"].get("events").is_none(), "{exit}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_events_are_reported_and_listed() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, launched, stop) = proc_events_to_tick("proc-events-fork", "fork").await;
    let pid = launched["pid"].as_i64().unwrap();
    let listed = tool(&state, "list_targets", json!({})).await;
    assert_eq!(listed["targets"][0]["pid"].as_i64(), Some(pid), "{listed}");
    assert_eq!(
        listed["targets"][0]["parent_pid"].as_u64(),
        Some(u64::from(std::process::id())),
        "a launched target is a child of petard-control: {listed}"
    );
    assert_fork_reported(&state, pid, &stop).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn system_reports_the_vfork_but_not_the_released_childs_exec() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, launched, stop) = proc_events_to_tick("proc-events-system", "system").await;
    let vforks = events_of(&stop, "vfork");
    assert_eq!(vforks.len(), 1, "{stop}");
    assert_eq!(vforks[0]["tid"], launched["pid"], "{stop}");
    assert!(vforks[0]["child_pid"].as_i64().unwrap() > 0, "{stop}");
    assert!(vforks[0].get("caller").is_none(), "{stop}");
    assert!(events_of(&stop, "exec").is_empty(), "{stop}");
    assert!(events_of(&stop, "fork").is_empty(), "{stop}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(
        regs["regs"]["rdi"], 0,
        "system(\"true\") returned 0: {regs}"
    );
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
}

/// The vfork of `posix_spawn` stops in glibc's `clone`, which ends the unwind: no
/// caller, rather than a data pointer read off the stack.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn posix_spawn_vfork_has_no_caller() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _launched, stop) = proc_events_to_tick("proc-events-spawn", "spawn").await;
    let vforks = events_of(&stop, "vfork");
    assert_eq!(vforks.len(), 1, "{stop}");
    assert!(vforks[0]["at"].is_string(), "{stop}");
    assert!(vforks[0].get("caller").is_none(), "{stop}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rdi"], 0, "posix_spawn of true: {regs}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_of_self_is_reported_on_the_exit_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("proc-events-exec", "pe", PROC_EVENTS_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "pe", "args": ["exec"] }),
    )
    .await;
    // The exec is reported on the next stop: the exiting stop (#490).
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exiting", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");
    let gone = cont(&state).await;
    assert_eq!(gone["stop_reason"]["kind"], "exited", "{gone}");
    assert!(gone["stop_reason"].get("events").is_none(), "{gone}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "mode=after\n", "{out}");
    let execs = events_of(&exit, "exec");
    assert_eq!(execs.len(), 1, "{exit}");
    assert_eq!(execs[0]["tid"], launched["pid"], "{exit}");
    let binary = std::fs::canonicalize(root.join("pe")).unwrap();
    assert_eq!(
        text(&execs[0]["path"]),
        binary.display().to_string(),
        "{exit}"
    );
    assert!(execs[0].get("former_tid").is_none(), "{exit}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pthread_create_is_counted_not_listed() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (_state, _launched, stop) = proc_events_to_tick("proc-events-thread", "thread").await;
    assert_eq!(stop["stop_reason"]["threads_created"], 1, "{stop}");
    assert!(stop["stop_reason"].get("events").is_none(), "{stop}");
}

/// A thread pool must not push the fork out of the bounded event list.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_after_many_threads_keeps_its_row() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, launched, stop) =
        proc_events_to_tick("proc-events-threads-fork", "threads_then_fork").await;
    assert_eq!(stop["stop_reason"]["threads_created"], 40, "{stop}");
    assert!(
        stop["stop_reason"].get("events_dropped").is_none(),
        "{stop}"
    );
    assert_eq!(
        stop["stop_reason"]["events"].as_array().map(Vec::len),
        Some(1)
    );
    assert_fork_reported(&state, launched["pid"].as_i64().unwrap(), &stop).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_beyond_the_per_stop_cap_are_counted_as_dropped() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (_state, _launched, stop) = proc_events_to_tick("proc-events-many", "many").await;
    let forks = events_of(&stop, "fork");
    assert_eq!(forks.len(), 32, "{stop}");
    assert_eq!(
        stop["stop_reason"]["events_dropped"],
        json!({ "fork": 8 }),
        "{stop}"
    );
    let children: std::collections::HashSet<i64> = forks
        .iter()
        .map(|e| e["child_pid"].as_i64().unwrap())
        .collect();
    assert_eq!(children.len(), 32, "one row per child: {stop}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_events_are_reported_under_attach() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("proc-events-attach", "pe", PROC_EVENTS_FIXTURE).await;
    // A descendant of this process, so Yama ptrace_scope=1 allows the attach.
    let mut child = std::process::Command::new(root.join("pe"))
        .arg("attach")
        .current_dir(&root)
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("spawn pe");
    let pid = child.id() as i64;
    tool(&state, "attach", json!({ "pid": pid })).await;
    let listed = tool(&state, "list_targets", json!({})).await;
    assert_eq!(
        listed["targets"][0]["parent_pid"].as_u64(),
        Some(u64::from(std::process::id())),
        "{listed}"
    );
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_fork_reported(&state, pid, &stop).await;
    let _ = child.wait();
}

const PLT_LIB: &str = r#"#include <unistd.h>
__attribute__((noinline)) int foo(void) {
    return getppid() > 0 ? 0 : 1;
}
"#;
const PLT_MAIN: &str = r#"#include <sys/wait.h>
#include <unistd.h>
int foo(void);
int main(void) {
    int r = foo();
    pid_t child = fork();
    if (child == 0)
        _exit(0);
    waitpid(child, 0, 0);
    return r;
}
"#;

async fn frame_symbols(state: &Arc<Mutex<AppState>>) -> (Vec<String>, Value) {
    let bt = tool(state, "backtrace", json!({ "detail": true })).await;
    let symbols = bt["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| text(&f["symbol"]).to_string())
        .collect();
    (symbols, bt)
}

/// #524: ld describes `.plt` with a CFA expression; stopped in a stub of the program or
/// of a shared library, the caller is still frame 1 (not skipped by the rbp chain).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backtrace_from_plt_stubs_keeps_the_caller() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for (layout, link) in [("lazy", "-Wl,-z,lazy"), ("now", "-Wl,-z,now")] {
        let base = scratch(&format!("plt-unwind-{layout}"));
        let workspace = base.join("workspace");
        let root = workspace.join("projects").join("p1");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("foo.c"), PLT_LIB).unwrap();
        std::fs::write(root.join("main.c"), PLT_MAIN).unwrap();
        let common = [
            "-O0",
            "-g",
            "-fno-omit-frame-pointer",
            "-fcf-protection=none",
        ];
        for args in [
            &["-shared", "-fPIC", link, "-o", "libfoo.so", "foo.c"][..],
            &[
                link,
                "-o",
                "plt",
                "main.c",
                "-L.",
                "-lfoo",
                "-Wl,-rpath,$ORIGIN",
            ][..],
        ] {
            let status = std::process::Command::new("gcc")
                .args(common)
                .args(args)
                .current_dir(&root)
                .status()
                .expect("gcc available (run in the Docker test container)");
            assert!(status.success(), "{layout}: build {args:?} failed");
        }
        let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
        {
            let mut app = state.lock().await;
            let AppState {
                session, review, ..
            } = &mut *app;
            review
                .register_session("p1", &root, None, &session.ir)
                .expect("review session");
        }
        tool(&state, "launch", json!({ "binary": "plt" })).await;
        tool(&state, "set_breakpoint", json!({ "addr": "main" })).await;
        let stop = cont(&state).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "breakpoint",
            "{layout}: {stop}"
        );
        tool(&state, "set_breakpoint", json!({ "addr": "getppid@plt" })).await;
        tool(&state, "set_breakpoint", json!({ "addr": "fork@plt" })).await;

        let stop = cont(&state).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "breakpoint",
            "{layout}: {stop}"
        );
        let (symbols, bt) = frame_symbols(&state).await;
        assert!(
            symbols.starts_with(&["getppid@plt".into(), "foo".into(), "main".into()]),
            "{layout}: {symbols:?} / {bt}"
        );

        let stop = cont(&state).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "breakpoint",
            "{layout}: {stop}"
        );
        let (symbols, bt) = frame_symbols(&state).await;
        assert!(
            symbols.starts_with(&["fork@plt".into(), "main".into()]),
            "{layout}: {symbols:?} / {bt}"
        );
        if layout == "lazy" {
            // First call: `jmp *GOT` lands on the stub's `push`, then its `jmp .plt[0]` at
            // +0xb, where the pushed index moves the CFA up by 8.
            tool(&state, "step", json!({})).await;
            let step = tool(&state, "step", json!({})).await;
            let at = text(&step["stop_reason"]["location"]);
            assert!(at.starts_with("fork@plt+0xb"), "{step}");
            let (symbols, bt) = frame_symbols(&state).await;
            assert!(
                symbols.starts_with(&["fork@plt".into(), "main".into()]),
                "{layout}: {symbols:?} / {bt}"
            );
        }
        tool(&state, "reset", json!({})).await;
    }
}

const TICKER_FIXTURE: &str = r#"#include <stdio.h>
volatile int ticks;
__attribute__((noinline)) void tick(int i) {
    ticks += i;
}
int main(void) {
    for (int i = 1; i <= 6; i++) {
        tick(i);
    }
    printf("ticks=%d\n", ticks);
    return 0;
}
"#;

/// Launch `ticker` (six calls of `tick(1..=6)`). Returns state, pid, `tick` and its
/// first 16 bytes before any breakpoint.
async fn ticker_launched(name: &str) -> (Arc<Mutex<AppState>>, i64, u64, Vec<u8>) {
    let (state, _root) = pthread_state(name, "ticker", TICKER_FIXTURE).await;
    let launched = tool(&state, "launch", json!({ "binary": "ticker" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    let tick = symbol_addr(&state, "tick").await;
    let before = raw_target_bytes(pid, tick, 16).expect("read tick");
    assert_ne!(before[0], 0xCC, "{before:02x?}");
    (state, pid, tick, before)
}

/// `continue` to a clean exit of `ticker`; returns `(breakpoint_id, also_hit)` of each
/// breakpoint stop on the way.
async fn ticker_stops_to_exit(state: &Arc<Mutex<AppState>>) -> Vec<(Value, Value)> {
    let mut stops = Vec::new();
    loop {
        let stop = cont(state).await;
        let reason = &stop["stop_reason"];
        match text(&reason["kind"]) {
            "breakpoint" => {
                stops.push((reason["breakpoint_id"].clone(), reason["also_hit"].clone()))
            }
            "exiting" => {}
            "exited" => {
                assert_eq!(reason["exit_code"], 0, "{stop}");
                break;
            }
            _ => panic!("unexpected stop after {stops:?}: {stop}"),
        }
        assert!(stops.len() <= 6, "{stops:?}");
    }
    let out = tool(state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "ticks=21\n", "{out}");
    stops
}

/// A shared site evaluates every id's condition (#576): a lower id whose condition is
/// false never hides a higher plain id, and both stopping ids are reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_breakpoint_site_evaluates_each_ids_condition() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _, tick, _) = ticker_launched("debug-dup-bp-cond").await;
    let a = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "tick", "condition": "rdi == 3" }),
    )
    .await;
    let b = tool(&state, "set_breakpoint", json!({ "addr": tick })).await;
    assert_eq!(b["shares_site_with"], json!([a["id"]]), "{b}");
    let (a, b) = (a["id"].clone(), b["id"].clone());
    let mut want = vec![(b.clone(), Value::Null); 6];
    // tick(3): both hold; the lowest is reported, the other listed.
    want[2] = (a.clone(), json!([b]));
    assert_eq!(ticker_stops_to_exit(&state).await, want);
}

/// A logging id and a stopping id at one address: every hit is logged and stops,
/// whichever of the two ids is lower (#576).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_breakpoint_site_logs_and_stops() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for log_first in [true, false] {
        let name = format!("debug-dup-bp-log-{log_first}");
        let (state, _, tick, _) = ticker_launched(&name).await;
        let log = json!({ "addr": "tick", "action": "log" });
        let stop = json!({ "addr": tick });
        let (first, second) = if log_first { (log, stop) } else { (stop, log) };
        let first = tool(&state, "set_breakpoint", first).await;
        let second = tool(&state, "set_breakpoint", second).await;
        assert_eq!(second["shares_site_with"], json!([first["id"]]), "{second}");
        let (log_id, stop_id) = if log_first {
            (first["id"].clone(), second["id"].clone())
        } else {
            (second["id"].clone(), first["id"].clone())
        };
        assert_eq!(
            ticker_stops_to_exit(&state).await,
            vec![(stop_id, Value::Null); 6],
            "log_first={log_first}"
        );
        let summary = tool(&state, "hit_summary", json!({ "breakpoint_id": log_id })).await;
        assert_eq!(summary["total_hits"], 6, "log_first={log_first}: {summary}");
        let rows = tool(&state, "hit_log", json!({})).await;
        assert!(
            rows.to_string()
                .matches(&format!("\"breakpoint_id\":{log_id}"))
                .count()
                >= 6,
            "log_first={log_first}: {rows}"
        );
    }
}

/// `logged_hits` counts hit_log rows (#579): two logging ids at one site write two rows
/// per hit, and the rows written on the hit that stops count too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logged_hits_counts_rows_at_a_shared_site() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _, tick, _) = ticker_launched("debug-dup-bp-logged").await;
    let log_a = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "tick", "action": "log" }),
    )
    .await;
    let log_b = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": tick, "action": "log" }),
    )
    .await;
    let stop = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": tick, "condition": "rdi == 4" }),
    )
    .await;
    assert_eq!(
        stop["shares_site_with"],
        json!([log_a["id"], log_b["id"]]),
        "{stop}"
    );
    let total = |s: Value| s["total_hits"].as_u64().unwrap();

    // tick(1..=3) auto-resume with 2 rows each; tick(4) stops after logging 2 more.
    let first = cont(&state).await;
    let reason = &first["stop_reason"];
    assert_eq!(reason["kind"], "breakpoint", "{first}");
    assert_eq!(reason["breakpoint_id"], stop["id"], "{first}");
    assert_eq!(reason["logged"]["logged_hits"], 8, "{first}");
    assert_eq!(reason["logged"]["condition_false_hits"], 0, "{first}");
    let rows = total(tool(&state, "hit_summary", json!({})).await);
    assert_eq!(rows, 8);

    // tick(5..=6): 4 more rows, then the exit stop.
    let second = cont(&state).await;
    let reason = &second["stop_reason"];
    assert_eq!(reason["kind"], "exiting", "{second}");
    assert_eq!(reason["logged"]["logged_hits"], 4, "{second}");
    let after = total(tool(&state, "hit_summary", json!({})).await);
    assert_eq!(after - rows, 4);
    let log = tool(&state, "hit_log", json!({})).await;
    assert_eq!(log["rows"].as_array().map(Vec::len), Some(12), "{log}");
}

/// A thread holding the trap of a shared site keeps it while another id remains there:
/// removing the lower id neither rewinds it nor lifts the int3, and its hit is then
/// reported for the remaining id (#576).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_trap_at_a_shared_site_passes_to_the_remaining_id() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, leader, h, tick, bp) = hold_a_tick_trap("debug-dup-bp-held").await;
    let b = tool(&state, "set_breakpoint", json!({ "addr": tick })).await;
    assert_eq!(b["shares_site_with"], json!([bp]), "{b}");
    let removed = tool(&state, "remove_breakpoint", json!({ "id": bp })).await;
    assert!(removed.get("rewound_threads").is_none(), "{removed}");
    assert_eq!(raw_target_bytes(leader, tick, 1), Some(vec![0xCC]));
    let (_, held) = thread_pcs(&state).await;
    assert_eq!(held.len(), 1, "{held:?}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(stop["stop_reason"]["breakpoint_id"], b["id"], "{stop}");
    assert_eq!(stop["stop_reason"]["tid"].as_i64(), Some(h), "{stop}");
    tool(&state, "remove_breakpoint", json!({ "id": b["id"] })).await;
    release_and_exit(&state).await;
}

/// Held trap at a shared site: removing the higher id leaves it held; removing the last
/// one rewinds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_trap_at_a_shared_site_is_rewound_with_the_last_id() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _, h, tick, bp) = hold_a_tick_trap("debug-dup-bp-held-both").await;
    let b = tool(&state, "set_breakpoint", json!({ "addr": tick })).await;
    let removed = tool(&state, "remove_breakpoint", json!({ "id": b["id"] })).await;
    assert!(removed.get("rewound_threads").is_none(), "{removed}");
    let removed = tool(&state, "remove_breakpoint", json!({ "id": bp })).await;
    assert_eq!(removed["rewound_threads"], json!([h]), "{removed}");
    let (pcs, held) = thread_pcs(&state).await;
    assert!(held.is_empty(), "{held:?}");
    assert!(pcs.contains(&(h, tick)), "{pcs:?}");
    release_and_exit(&state).await;
}

/// Two software breakpoints at one address share one int3 site (#576): the second
/// must not record the first one's 0xCC as its original byte, removing either keeps
/// the int3 for the other, and removing both restores the program text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_breakpoints_at_one_address_share_the_original_byte() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid, tick, before) = ticker_launched("debug-dup-bp").await;

    let a = tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let b = tool(&state, "set_breakpoint", json!({ "addr": tick })).await;
    assert!(a["id"].is_u64() && b["id"].is_u64(), "{a} / {b}");
    assert_ne!(a["id"], b["id"], "{a} / {b}");
    assert_eq!(b["shares_site_with"], json!([a["id"]]), "{b}");
    assert_eq!(
        raw_target_bytes(pid, tick, 1).expect("read tick"),
        [0xCC],
        "one int3 planted"
    );
    // `read_memory` shows the program text under the shared int3.
    let mem = tool(&state, "read_memory", json!({ "addr": tick, "len": 16 })).await;
    assert_eq!(text(&mem["data_hex"]), hex::encode(&before), "{mem}");

    // The shared site's hits go to the lowest id, and every step-off runs `tick`'s real
    // first instruction.
    for hit in 0..3 {
        let stop = cont(&state).await;
        let reason = &stop["stop_reason"];
        assert_eq!(reason["kind"], "breakpoint", "hit {hit}: {stop}");
        assert_eq!(reason["breakpoint_id"], a["id"], "hit {hit}: {stop}");
    }

    // Removing one keeps the int3 for the other, which takes the next hit.
    tool(&state, "remove_breakpoint", json!({ "id": a["id"] })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(stop["stop_reason"]["breakpoint_id"], b["id"], "{stop}");

    // Removing the last one restores the true program text, not 0xCC.
    tool(&state, "remove_breakpoint", json!({ "id": b["id"] })).await;
    assert_eq!(
        raw_target_bytes(pid, tick, 16).expect("read tick"),
        before,
        "original bytes are back"
    );

    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    assert_eq!(exit["stop_reason"]["exit_code"], 0, "{exit}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "ticks=21\n", "{out}");
}

/// Targets for the step and step-off wait loop (#541, #575, #582). `hits`: three threads
/// call `hit` without pause. `spin_exec`: a worker keeps calling `hit` while main execs
/// itself. `worker_exec`: a worker execs itself through `raw_execve`, whose `syscall`
/// is `exec_insn`, while main waits in `pthread_join`. `vfork_worker`: a worker waits
/// in `D` on a vfork child that sleeps 6 s while main spins. `quit` is `exit_group(5)`.
/// The exec'd image (`after`) exits 0.
const WAIT_LOOP_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <pthread.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
extern char **environ;
volatile long hits;
__attribute__((noinline)) void hit(void) {
    __atomic_add_fetch(&hits, 1, __ATOMIC_SEQ_CST);
}
__attribute__((naked, noinline)) void quit(void) {
    __asm__ volatile("mov $231, %eax\n\tmov $5, %edi\n\tsyscall\n\thlt");
}
__attribute__((naked, noinline)) void raw_execve(const char *p, char **a, char **e) {
    __asm__ volatile("mov $59, %eax\n\t.globl exec_insn\n\t.type exec_insn, @function\n"
                     "exec_insn:\n\tsyscall\n\thlt");
}
static char *again[] = {"/proc/self/exe", "after", NULL};
static void *hitter(void *a) {
    (void)a;
    for (;;) hit();
}
static void *spinner(void *a) {
    (void)a;
    for (;;) {
        hit();
        usleep(300);
    }
}
static void *execer(void *a) {
    (void)a;
    raw_execve(again[0], again, environ);
    return NULL;
}
static void *vforker(void *a) {
    (void)a;
    pid_t child = vfork();
    if (child == 0) {
        sleep(6);
        _exit(0);
    }
    waitpid(child, NULL, 0);
    return NULL;
}
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "";
    pthread_t t[2];
    if (!strcmp(mode, "after")) return 0;
    if (!strcmp(mode, "hits")) {
        pthread_create(&t[0], NULL, hitter, NULL);
        pthread_create(&t[1], NULL, hitter, NULL);
        for (;;) hit();
    }
    if (!strcmp(mode, "slow_hits")) {
        pthread_create(&t[0], NULL, spinner, NULL);
        for (;;) {
            hit();
            usleep(1000);
        }
    }
    if (!strcmp(mode, "spin_exec")) {
        pthread_create(&t[0], NULL, spinner, NULL);
        usleep(30000);
        execv(again[0], again);
        return 1;
    }
    if (!strcmp(mode, "worker_exec")) {
        pthread_create(&t[0], NULL, execer, NULL);
        pthread_join(t[0], NULL);
        return 1;
    }
    if (!strcmp(mode, "vfork_worker")) {
        pthread_create(&t[0], NULL, vforker, NULL);
        for (;;) hits++;
    }
    return 2;
}
"#;

/// `name` on the target, as a failure message instead of a hang (8 s) or a panic.
async fn wait_loop_call(
    state: &Arc<Mutex<AppState>>,
    name: &str,
    args: Value,
    what: &str,
) -> Result<Value, String> {
    wait_loop_call_within(state, name, args, what, std::time::Duration::from_secs(8)).await
}

/// `wait_loop_call` with its own limit.
async fn wait_loop_call_within(
    state: &Arc<Mutex<AppState>>,
    name: &str,
    args: Value,
    what: &str,
    limit: std::time::Duration,
) -> Result<Value, String> {
    match within(state, limit, call_tool(name, args, state)).await {
        None => Err(format!("{what}: {name} hung")),
        Some(Err(e)) => Err(format!("{what}: {name} failed: {e:#}")),
        Some(Ok(v)) => Ok(v),
    }
}

/// Continue until the process ends; returns every stop's `kind` (with its signal or
/// exit code). With `kill`, that signal is sent to the process after that many stops.
async fn wait_loop_run_out(
    state: &Arc<Mutex<AppState>>,
    pid: i64,
    kill: Option<(usize, i32)>,
    what: &str,
) -> Result<Vec<String>, String> {
    let limit = std::time::Duration::from_secs(8);
    wait_loop_run_out_within(state, pid, kill, what, limit).await
}

/// `wait_loop_run_out` with `limit` on each `continue`.
async fn wait_loop_run_out_within(
    state: &Arc<Mutex<AppState>>,
    pid: i64,
    kill: Option<(usize, i32)>,
    what: &str,
    limit: std::time::Duration,
) -> Result<Vec<String>, String> {
    let mut seen: Vec<String> = Vec::new();
    while seen.len() < 4000 {
        if let Some((after, sig)) = kill {
            if seen.len() == after {
                unsafe { libc::kill(pid as i32, sig) };
            }
        }
        let w = format!("{what} after {seen:?}");
        let stop = wait_loop_call_within(state, "continue", json!({}), &w, limit).await?;
        let r = &stop["stop_reason"];
        let kind = text(&r["kind"]).to_string();
        let detail = match kind.as_str() {
            "exited" => r["exit_code"].to_string(),
            _ => text(&r["signal"]).to_string(),
        };
        seen.push(format!("{kind}:{detail}"));
        if kind == "exited" || kind == "signaled" {
            return Ok(seen);
        }
        if !matches!(
            kind.as_str(),
            "breakpoint" | "signal" | "exiting" | "thread_exiting"
        ) {
            return Err(format!("{w}: unexpected stop {stop}"));
        }
    }
    Err(format!("{what}: never ended: {seen:?}"))
}

/// Nothing of `pid` is left in /proc: the process and every thread of it were reaped.
fn assert_reaped(pid: i64, what: &str) {
    let started = std::time::Instant::now();
    while Path::new(&format!("/proc/{pid}")).exists() {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "{what}: {pid} left unreaped, state {:?}",
            crate::debug::tests::proc_state(pid as i32)
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// After a failed run: reset (bounded) and kill the target so the next test starts clean.
async fn wait_loop_abandon(state: &Arc<Mutex<AppState>>, pid: i64) {
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        call_tool("reset", json!({}), state),
    )
    .await;
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
}

/// A stop's kind, `step` for a plain single-step's SIGTRAP (`kind: "signal"`) too.
fn step_kind(reason: &Value) -> &str {
    match text(&reason["kind"]) {
        "signal" if reason["signal"] == "SIGTRAP" => "step",
        kind => kind,
    }
}

/// `step` until `exited` (at most 6 steps); the kinds seen and the last stop.
async fn steps_to_exit(state: &Arc<Mutex<AppState>>, pid: i64, what: &str) -> (Vec<String>, Value) {
    let mut kinds = Vec::new();
    loop {
        let w = format!("{what} after {kinds:?}");
        let stop = match wait_loop_call(state, "step", json!({}), &w).await {
            Ok(stop) => stop,
            Err(e) => {
                wait_loop_abandon(state, pid).await;
                panic!("{e}");
            }
        };
        let reason = stop["stop_reason"].clone();
        kinds.push(step_kind(&reason).to_string());
        if reason["kind"] == "exited" || kinds.len() >= 6 {
            return (kinds, reason);
        }
    }
}

// #541: a timed-out `continue` leaves a vforking worker in `D`, never stopped. Stepping
// the leader over exit_group kills it; its end (and so the leader's) must be reaped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_over_exit_group_reaps_a_worker_a_timeout_left_running() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("wait-loop-vfork-d", "wl", WAIT_LOOP_FIXTURE).await;
    for mode in ["never", "process", "threads"] {
        let launched = tool(
            &state,
            "launch",
            json!({ "binary": "wl", "args": ["vfork_worker"], "stop_at_exit": mode }),
        )
        .await;
        let pid = launched["pid"].as_i64().unwrap();
        let stop = tool(&state, "continue", json!({ "timeout_ms": 300 })).await;
        assert_eq!(stop["stop_reason"]["kind"], "timeout", "{mode}: {stop}");
        assert_eq!(
            stop["stop_reason"]["unstopped_tids"]
                .as_array()
                .map(Vec::len),
            Some(1),
            "{mode}: the vforking worker is in D: {stop}"
        );
        tool(&state, "select_thread", json!({ "tid": pid })).await;
        let quit = tool(&state, "lookup_symbol", json!({ "query": "quit" })).await;
        tool(
            &state,
            "set_regs",
            json!({ "regs": { "rip": quit["addr"] } }),
        )
        .await;
        let (kinds, end) = steps_to_exit(&state, pid, mode).await;
        let want: &[&str] = match mode {
            "never" => &["step", "step", "exited"],
            _ => &["step", "step", "exiting", "exited"],
        };
        assert_eq!(kinds, want, "{mode}: {end}");
        assert_eq!(end["exit_code"], 5, "{mode}: {end}");
        assert_reaped(pid, mode);
    }
}

// #541: a worker's exit_group run by a `step` ends the process; without an exit stop
// (`never`) the worker's death came first and was taken for a lone thread's exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_of_a_worker_over_exit_group_reports_the_process_end() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("wait-loop-worker-quit", "wl", WAIT_LOOP_FIXTURE).await;
    for mode in ["never", "process"] {
        let launched = tool(
            &state,
            "launch",
            json!({ "binary": "wl", "args": ["hits"], "stop_at_exit": mode }),
        )
        .await;
        let pid = launched["pid"].as_i64().unwrap();
        let bp = tool(&state, "set_breakpoint", json!({ "addr": "hit" })).await;
        let worker = loop {
            let stop = cont(&state).await;
            assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{mode}: {stop}");
            let tid = stop["stop_reason"]["tid"].as_i64().unwrap();
            if tid != pid {
                break tid;
            }
        };
        // Off the breakpoint first: the step-off is not what this is about.
        tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
        tool(&state, "select_thread", json!({ "tid": worker })).await;
        let quit = tool(&state, "lookup_symbol", json!({ "query": "quit" })).await;
        tool(
            &state,
            "set_regs",
            json!({ "regs": { "rip": quit["addr"] } }),
        )
        .await;
        let (kinds, end) = steps_to_exit(&state, pid, mode).await;
        let want: &[&str] = match mode {
            "never" => &["step", "step", "exited"],
            _ => &["step", "step", "exiting", "exited"],
        };
        assert_eq!(kinds, want, "{mode}: {end}");
        assert_eq!(end["exit_code"], 5, "{mode}: {end}");
        assert_reaped(pid, mode);
    }
}

// #541: a worker's raw execve, run by a `step` or by a breakpoint's step-off, takes
// over the leader's pid. The step reports the new image on the leader, as `continue`
// reports an exec, instead of `waitpid <tid>: ECHILD`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_execve_during_a_step_is_reported_on_the_leader() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("wait-loop-worker-exec", "wl", WAIT_LOOP_FIXTURE).await;
    for (at, steps) in [("exec_insn", 1), ("raw_execve", 2)] {
        for mode in ["process", "never"] {
            let what = format!("{at}/{mode}");
            let launched = tool(
                &state,
                "launch",
                json!({ "binary": "wl", "args": ["worker_exec"], "stop_at_exit": mode }),
            )
            .await;
            let pid = launched["pid"].as_i64().unwrap();
            let bp = tool(&state, "set_breakpoint", json!({ "addr": at })).await;
            let stop = cont(&state).await;
            assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{what}: {stop}");
            let worker = stop["stop_reason"]["tid"].as_i64().unwrap();
            assert_ne!(worker, pid, "{what}: {stop}");
            let mut last = stop;
            for _ in 0..steps {
                last = match wait_loop_call(&state, "step", json!({}), &what).await {
                    Ok(stop) => stop,
                    Err(e) => {
                        wait_loop_abandon(&state, pid).await;
                        panic!("{e}");
                    }
                };
            }
            let reason = &last["stop_reason"];
            assert_eq!(step_kind(reason), "step", "{what}: {last}");
            assert_eq!(reason["tid"].as_i64(), Some(pid), "{what}: {last}");
            let exec = events_of(&last, "exec");
            assert_eq!(exec.len(), 1, "{what}: {last}");
            assert_eq!(
                exec[0]["former_tid"].as_i64(),
                Some(worker),
                "{what}: {last}"
            );
            let threads = tool(&state, "list_threads", json!({})).await;
            assert_eq!(
                threads["threads"].as_array().map(Vec::len),
                Some(1),
                "{what}: {threads}"
            );
            tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
            let seen = wait_loop_run_out(&state, pid, None, &what)
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(
                seen.last().map(String::as_str),
                Some("exited:0"),
                "{what}: {seen:?}"
            );
            assert_reaped(pid, &what);
        }
    }
}

// #575: a worker keeps hitting a breakpoint while main execs. `de_thread` waits for the
// worker to die, so a worker held in its exit stop (or never collected) wedged
// `continue` for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_never_wedges_when_main_execs_under_breakpoint_hits() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("wait-loop-spin-exec", "wl", WAIT_LOOP_FIXTURE).await;
    let mut failures = Vec::new();
    for run in 0..50 {
        let mode = ["process", "threads", "never"][run % 3];
        let what = format!("run {run}/{mode}");
        let launched = tool(
            &state,
            "launch",
            json!({ "binary": "wl", "args": ["spin_exec"], "stop_at_exit": mode }),
        )
        .await;
        let pid = launched["pid"].as_i64().unwrap();
        tool(&state, "set_breakpoint", json!({ "addr": "hit" })).await;
        match wait_loop_run_out(&state, pid, None, &what).await {
            Ok(seen) if seen.last().map(String::as_str) == Some("exited:0") => {
                assert_reaped(pid, &what)
            }
            Ok(seen) => failures.push(format!("{what}: {seen:?}")),
            Err(e) => {
                failures.push(e);
                wait_loop_abandon(&state, pid).await;
                break;
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Three threads at breakpoints on `hit`; after six stops `sig` comes from outside.
/// `continue` must reach the process's end, with `want` as the last stop.
async fn external_signal_runs(sig: i32, modes: &[&str], runs: usize, want: &str) {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let dir = format!("wait-loop-external-{sig}");
    let (state, _root) = pthread_state(&dir, "wl", WAIT_LOOP_FIXTURE).await;
    let mut failures = Vec::new();
    'runs: for run in 0..runs {
        for mode in modes {
            let what = format!("run {run}/{mode}");
            let launched = tool(
                &state,
                "launch",
                json!({ "binary": "wl", "args": ["hits"], "stop_at_exit": mode }),
            )
            .await;
            let pid = launched["pid"].as_i64().unwrap();
            tool(&state, "set_breakpoint", json!({ "addr": "hit" })).await;
            match wait_loop_run_out(&state, pid, Some((6, sig)), &what).await {
                Ok(seen) if seen.last().map(String::as_str) == Some(want) => {
                    assert_reaped(pid, &what)
                }
                Ok(seen) => failures.push(format!("{what}: {seen:?}")),
                Err(e) => {
                    failures.push(e);
                    wait_loop_abandon(&state, pid).await;
                    break 'runs;
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

// #582: the step-off steps the leader with the SIGSEGV, a worker's exit stop claims the
// process exit, and the leader must not be stepped on into a zombie nobody reaps.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn external_sigsegv_at_breakpoints_ends_the_process() {
    external_signal_runs(libc::SIGSEGV, &["process"], 50, "signaled:SIGSEGV").await;
}

// #582: SIGKILL from outside while every thread sits in a breakpoint stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn external_sigkill_at_breakpoints_ends_the_process_in_every_mode() {
    external_signal_runs(
        libc::SIGKILL,
        &["process", "threads", "never"],
        10,
        "signaled:SIGKILL",
    )
    .await;
}

fn view_get(
    view: &crate::memory::MemoryView,
    path: &str,
    pairs: &[(&str, String)],
) -> (u16, Value) {
    let params = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();
    crate::memory::handle_with_body(view, "GET", path, &params, &[])
}

fn view_eval(view: &crate::memory::MemoryView, pid: i64, expr: &str) -> (u16, Value) {
    let body = json!({ "target": format!("pid:{pid}"), "expr": expr }).to_string();
    crate::memory::handle_with_body(
        view,
        "POST",
        "/api/memory/eval",
        &std::collections::BTreeMap::new(),
        body.as_bytes(),
    )
}

fn view_read(view: &crate::memory::MemoryView, pid: i64, addr: u64, live: bool) -> (u16, Value) {
    let mut p = vec![
        ("target", format!("pid:{pid}")),
        ("addr", format!("0x{addr:x}")),
        ("len", "4".to_string()),
    ];
    if live {
        p.push(("live", "1".to_string()));
    }
    view_get(view, "/api/memory/read", &p)
}

async fn last_words_addr(state: &Arc<Mutex<AppState>>) -> u64 {
    let found = tool(state, "lookup_symbol", json!({ "query": "last_words" })).await;
    found["addr"].as_u64().expect("last_words addr")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_view_on_a_leader_stop_and_after_the_exit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("memory-view-live", "exits", EXIT_FIXTURE).await;
    let pid = launch_exits(&state, "exit", "process").await;
    tool(&state, "set_breakpoint", json!({ "addr": "finish" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(stop["stop_reason"]["tid"].as_i64(), Some(pid), "{stop}");
    let addr = last_words_addr(&state).await;
    tool(
        &state,
        "write_memory",
        json!({ "addr": "last_words", "data": "11223344" }),
    )
    .await;
    let view = state.lock().await.session.memory_view();
    let (s, r) = view_read(&view, pid, addr, false);
    assert_eq!(
        (s, r["bytes_hex"].clone(), r["holes"].clone()),
        (200, json!("11223344"), json!([])),
        "{r}"
    );
    let regs = tool(&state, "get_regs", json!({})).await;
    let tgt = ("target", format!("pid:{pid}"));
    let (s, vr) = view_get(&view, "/api/memory/regs", std::slice::from_ref(&tgt));
    assert_eq!(s, 200, "{vr}");
    assert_eq!(vr["tid"].as_i64(), Some(pid), "{vr}");
    assert_eq!(vr["regs"]["rip"], regs["regs"]["rip"], "{vr}");
    let (s, vr) = view_get(
        &view,
        "/api/memory/regs",
        &[tgt.clone(), ("tid", pid.to_string())],
    );
    assert_eq!((s, vr["tid"].as_i64()), (200, Some(pid)), "{vr}");
    let (s, vr) = view_get(
        &view,
        "/api/memory/regs",
        &[tgt.clone(), ("tid", "999999".into())],
    );
    assert_eq!(
        (s, vr["reason"].clone()),
        (404, json!("tid_not_captured")),
        "{vr}"
    );
    let (s, vr) = view_get(
        &view,
        "/api/memory/regs",
        &[tgt.clone(), ("tid", "abc".into())],
    );
    assert_eq!((s, vr["error"].clone()), (400, json!("bad_tid")), "{vr}");
    let (s, e) = view_eval(&view, pid, &format!("*(u32)0x{addr:x}"));
    assert_eq!(
        (s, e["result"]["value"].as_u64()),
        (200, Some(0x44332211)),
        "{e}"
    );
    let (s, e) = view_eval(&view, pid, "*(u64)$rsp");
    assert_eq!(s, 200, "{e}");
    tool(&state, "set_regs", json!({ "regs": { "r12": 0x594 } })).await;
    let (s, vr) = view_get(&view, "/api/memory/regs", std::slice::from_ref(&tgt));
    assert_eq!(
        (s, vr["tid"].as_i64(), vr["regs"]["r12"].as_u64()),
        (200, Some(pid), Some(0x594)),
        "{vr}"
    );

    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let (s, r) = view_read(&view, pid, addr, false);
    assert_eq!(s, 409, "{r}");
    let (s, r) = view_read(&view, pid, addr, true);
    assert_eq!(s, 409, "{r}");
    let (s, r) = view_get(&view, "/api/memory/regs", std::slice::from_ref(&tgt));
    assert_eq!(s, 409, "{r}");
    let (s, r) = view_eval(&view, pid, "$rip");
    assert_eq!(s, 409, "{r}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_view_follows_a_worker_stop_with_a_live_leader() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("memory-view-worker", "exits", EXIT_FIXTURE).await;
    let pid = launch_exits(&state, "join_bump", "process").await;
    let bump = tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let w = stop["stop_reason"]["tid"].as_i64().unwrap();
    assert_ne!(w, pid);
    let leader = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    assert!(!leader.contains(") Z "), "{leader}");
    let addr = last_words_addr(&state).await;
    let view = state.lock().await.session.memory_view();
    let tgt = ("target", format!("pid:{pid}"));
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["tid"].as_i64(), Some(w), "{regs}");
    let (s, vr) = view_get(&view, "/api/memory/regs", std::slice::from_ref(&tgt));
    assert_eq!((s, vr["tid"].as_i64()), (200, Some(w)), "{vr}");
    assert_eq!(vr["regs"]["rip"], regs["regs"]["rip"], "{vr}");
    let (s, r) = view_read(&view, pid, addr, false);
    assert_eq!((s, r["holes"].clone()), (200, json!([])), "{r}");

    // set_regs on the worker: recorded under the worker, leader's real regs untouched.
    tool(&state, "select_thread", json!({ "tid": pid })).await;
    let lregs = tool(&state, "get_regs", json!({})).await;
    tool(&state, "select_thread", json!({ "tid": w })).await;
    tool(&state, "set_regs", json!({ "regs": { "r12": 0x5940 } })).await;
    let (s, vr) = view_get(&view, "/api/memory/regs", std::slice::from_ref(&tgt));
    assert_eq!(
        (s, vr["tid"].as_i64(), vr["regs"]["r12"].as_u64()),
        (200, Some(w), Some(0x5940)),
        "{vr}"
    );
    tool(&state, "select_thread", json!({ "tid": pid })).await;
    let lregs2 = tool(&state, "get_regs", json!({})).await;
    assert_eq!(lregs["regs"], lregs2["regs"], "leader regs untouched");
    let (s, vr) = view_get(
        &view,
        "/api/memory/regs",
        &[tgt.clone(), ("tid", pid.to_string())],
    );
    assert_eq!(
        (s, vr["reason"].as_str()),
        (404, Some("tid_not_captured")),
        "{vr}"
    );
    // set_regs on the leader while the worker is the stop thread.
    let r13 = lregs["regs"]["r13"].as_u64().unwrap();
    tool(&state, "set_regs", json!({ "regs": { "r13": r13 } })).await;
    let (s, vr) = view_get(&view, "/api/memory/regs", std::slice::from_ref(&tgt));
    assert_eq!(
        (s, vr["tid"].as_i64(), vr["regs"]["r13"].as_u64()),
        (200, Some(pid), Some(r13)),
        "{vr}"
    );
    let (s, vr) = view_get(
        &view,
        "/api/memory/regs",
        &[tgt.clone(), ("tid", w.to_string())],
    );
    assert_eq!(
        (s, vr["reason"].as_str()),
        (404, Some("tid_not_captured")),
        "{vr}"
    );
    tool(&state, "select_thread", json!({ "tid": w })).await;
    let popped = tool(&state, "force_return", json!({ "value": 0 })).await;
    assert_eq!(popped["ok"], true, "{popped}");
    let wregs = tool(&state, "get_regs", json!({})).await;
    let (s, vr) = view_get(&view, "/api/memory/regs", std::slice::from_ref(&tgt));
    assert_eq!((s, vr["tid"].as_i64()), (200, Some(w)), "{vr}");
    assert_eq!(vr["regs"]["rip"], wregs["regs"]["rip"], "{vr}");
    assert_eq!(vr["regs"]["rsp"], wregs["regs"]["rsp"], "{vr}");

    // Torn read while running after the stop worker has exited, leader still alive.
    tool(&state, "remove_breakpoint", json!({ "id": bump["id"] })).await;
    let st = Arc::clone(&state);
    let h = tokio::spawn(async move { cont(&st).await });
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    let wgone = !std::path::Path::new(&format!("/proc/{pid}/task/{w}")).exists();
    let (s, r) = view_read(&view, pid, addr, true);
    let exiting = h.await.unwrap();
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 3, "{exit}");
    assert!(wgone, "worker had exited");
    assert_eq!(
        (s, r["holes"].clone()),
        (200, json!([])),
        "torn read with a live leader: {r}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_view_follows_a_worker_exec_after_the_leader_exit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("memory-view-exec", "exits", EXIT_FIXTURE).await;
    let pid = launch_exits(&state, "leader_gone_bump_exec", "process").await;
    let bump = tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "finish" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let w = stop["stop_reason"]["tid"].as_i64().unwrap();
    assert_ne!(w, pid);
    let leader = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    assert!(leader.contains(") Z "), "{leader}");
    let addr = last_words_addr(&state).await;
    let view = state.lock().await.session.memory_view();
    let tgt = ("target", format!("pid:{pid}"));
    tool(
        &state,
        "write_memory",
        json!({ "addr": "last_words", "data": "a1a2a3a4" }),
    )
    .await;
    let (s, r) = view_read(&view, pid, addr, false);
    assert_eq!((s, r["bytes_hex"].clone()), (200, json!("a1a2a3a4")), "{r}");
    tool(&state, "remove_breakpoint", json!({ "id": bump["id"] })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(stop["stop_reason"]["tid"].as_i64(), Some(pid), "{stop}");
    let addr2 = last_words_addr(&state).await;
    tool(
        &state,
        "write_memory",
        json!({ "addr": "last_words", "data": "77665544" }),
    )
    .await;
    let (s, r) = view_read(&view, pid, addr2, false);
    assert_eq!(
        (s, r["bytes_hex"].clone(), r["holes"].clone()),
        (200, json!("77665544"), json!([])),
        "{r}"
    );
    let regs = tool(&state, "get_regs", json!({})).await;
    let (s, vr) = view_get(&view, "/api/memory/regs", std::slice::from_ref(&tgt));
    assert_eq!((s, vr["tid"].as_i64()), (200, Some(pid)), "{vr}");
    assert_eq!(vr["regs"]["rip"], regs["regs"]["rip"], "{vr}");
    let (s, e) = view_eval(&view, pid, &format!("*(u32)0x{addr2:x}"));
    assert_eq!(
        (s, e["result"]["value"].as_u64()),
        (200, Some(0x44556677)),
        "{e}"
    );
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 3, "{exit}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_view_keeps_two_targets_apart() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("memory-view-two", "exits", EXIT_FIXTURE).await;
    let a = launch_exits(&state, "leader_gone_bump", "process").await;
    tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let w = stop["stop_reason"]["tid"].as_i64().unwrap();
    let a_addr = last_words_addr(&state).await;
    tool(
        &state,
        "write_memory",
        json!({ "addr": "last_words", "data": "a1a1a1a1" }),
    )
    .await;
    let a_regs = tool(&state, "get_regs", json!({})).await;

    let b = launch_exits(&state, "exit", "process").await;
    assert_ne!(a, b);
    tool(&state, "set_breakpoint", json!({ "addr": "finish" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let b_addr = last_words_addr(&state).await;
    tool(
        &state,
        "write_memory",
        json!({ "addr": "last_words", "data": "b2b2b2b2" }),
    )
    .await;
    let view = state.lock().await.session.memory_view();
    let (s, r) = view_read(&view, a, a_addr, false);
    assert_eq!((s, r["bytes_hex"].clone()), (200, json!("a1a1a1a1")), "{r}");
    let (s, r) = view_read(&view, b, b_addr, false);
    assert_eq!((s, r["bytes_hex"].clone()), (200, json!("b2b2b2b2")), "{r}");
    let (s, vr) = view_get(&view, "/api/memory/regs", &[("target", format!("pid:{a}"))]);
    assert_eq!((s, vr["tid"].as_i64()), (200, Some(w)), "{vr}");
    let (s, vr) = view_get(&view, "/api/memory/regs", &[("target", format!("pid:{b}"))]);
    assert_eq!((s, vr["tid"].as_i64()), (200, Some(b)), "{vr}");
    // eval on the zombie-leader target: registers are the worker's, memory via the worker.
    let (s, e) = view_eval(&view, a, "$rsp");
    assert_eq!(
        (s, e["result"]["value"].as_u64()),
        (200, a_regs["regs"]["rsp"].as_u64()),
        "{e}"
    );
    let (s, e) = view_eval(&view, a, "*(u64)$rsp");
    assert_eq!(s, 200, "{e}");
    let (s, e) = view_eval(&view, a, &format!("*(u32)0x{a_addr:x}"));
    assert_eq!(
        (s, e["result"]["value"].as_u64()),
        (200, Some(0xa1a1a1a1)),
        "{e}"
    );
    tool(&state, "select_target", json!({ "pid": a })).await;
    let (s, r) = view_read(&view, a, a_addr, false);
    assert_eq!((s, r["bytes_hex"].clone()), (200, json!("a1a1a1a1")), "{r}");
    tool(&state, "select_target", json!({ "pid": b })).await;
    let (s, r) = view_read(&view, b, b_addr, false);
    assert_eq!((s, r["bytes_hex"].clone()), (200, json!("b2b2b2b2")), "{r}");
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 3, "{exit}");
    tool(&state, "select_target", json!({ "pid": a })).await;
    let exit = cont_to_exit(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 9, "{exit}");
    let (s, r) = view_read(&view, a, a_addr, true);
    assert_eq!(s, 409, "{r}");
}

/// Live (`live=1`) read while running, after the worker that took the last stop has
/// exited; the leader is alive throughout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_view_torn_read_after_the_stop_worker_exits() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("memory-view-torn", "exits", EXIT_FIXTURE).await;
    let pid = launch_exits(&state, "join_bump", "process").await;
    let bump = tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let w = stop["stop_reason"]["tid"].as_i64().unwrap();
    assert_ne!(w, pid);
    let found = tool(&state, "lookup_symbol", json!({ "query": "last_words" })).await;
    let addr = found["addr"].as_u64().unwrap();
    let view = state.lock().await.session.memory_view();
    tool(&state, "remove_breakpoint", json!({ "id": bump["id"] })).await;
    let st = Arc::clone(&state);
    let h = tokio::spawn(async move { cont(&st).await });
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    let wgone = !std::path::Path::new(&format!("/proc/{pid}/task/{w}")).exists();
    let params = [
        ("target".to_string(), format!("pid:{pid}")),
        ("addr".to_string(), format!("0x{addr:x}")),
        ("len".to_string(), "4".to_string()),
        ("live".to_string(), "1".to_string()),
    ]
    .into_iter()
    .collect();
    let (s, r) = crate::memory::handle_with_body(&view, "GET", "/api/memory/read", &params, &[]);
    let exiting = h.await.unwrap();
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["exit_code"], 3, "{exit}");
    assert!(wgone);
    assert_eq!(r["state"], "running", "{r}");
    assert_eq!((s, r["holes"].clone()), (200, json!([])), "{r}");
    assert_eq!(r["bytes_hex"], "01000000", "{r}");
}

// #589: a fatal signal with no handler, sent from outside while the threads sit at a
// breakpoint, must end the process in every mode. The thread that takes it makes the
// exit stop; the other one, running, dies without one, and `continue` once waited forever
// for that zombie leader to take a SIGSTOP. Each call is bounded, so a wedge fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn external_fatal_signal_without_handler_never_wedges_continue() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("wait-loop-fatal-nohandler", "wl", WAIT_LOOP_FIXTURE).await;
    let sigs = [
        (libc::SIGTERM, "SIGTERM"),
        (libc::SIGINT, "SIGINT"),
        (libc::SIGQUIT, "SIGQUIT"),
    ];
    let modes = ["process", "threads", "never"];
    let limit = std::time::Duration::from_secs(4);
    let mut failures = Vec::new();
    for run in 0..200 {
        let (sig, name) = sigs[run % sigs.len()];
        let mode = modes[(run / sigs.len()) % modes.len()];
        let what = format!("run {run}/{name}/{mode}");
        let launched = tool(
            &state,
            "launch",
            json!({ "binary": "wl", "args": ["slow_hits"], "stop_at_exit": mode }),
        )
        .await;
        let pid = launched["pid"].as_i64().unwrap();
        tool(&state, "set_breakpoint", json!({ "addr": "hit" })).await;
        match wait_loop_run_out_within(&state, pid, Some((3, sig)), &what, limit).await {
            Ok(seen) => {
                let has = |kind: &str| seen.contains(&format!("{kind}:{name}"));
                let ended = seen.last() == Some(&format!("signaled:{name}"));
                if ended && has("signal") && has("exiting") == (mode != "never") {
                    assert_reaped(pid, &what);
                } else {
                    failures.push(format!("{what}: {seen:?}"));
                }
            }
            Err(e) => {
                failures.push(format!("{e}; tasks {:?}", task_states(pid)));
                wait_loop_abandon(&state, pid).await;
                break;
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// `tid:state` of every task of `pid` in /proc.
fn task_states(pid: i64) -> Vec<String> {
    let Ok(dir) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    dir.flatten()
        .map(|t| {
            let tid = t.file_name().to_string_lossy().into_owned();
            let stat = std::fs::read_to_string(t.path().join("stat")).unwrap_or_default();
            let state = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.trim_start().chars().next());
            format!("{tid}:{}", state.unwrap_or('?'))
        })
        .collect()
}

/// Parks in `vfork` (a killable sleep, so signals wait for its return) while the vfork
/// child reads one byte from stdin, then runs on for `argv[1]` ms and returns 7 from
/// `after` if its SIGUSR1 or SIGCONT handler ran, else 3.
const VFORK_SIGNAL_FIXTURE: &str = r#"#include <signal.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>
static volatile sig_atomic_t got;
static void on_signal(int sig) { (void)sig; got = 1; }
__attribute__((noinline)) int after(void) { return got ? 7 : 3; }
int main(int argc, char **argv) {
    char c;
    long ms = argc > 1 ? atol(argv[1]) : 0;
    struct timespec t0, t1;
    signal(SIGUSR1, on_signal);
    signal(SIGCONT, on_signal);
    if (vfork() == 0) {
        if (read(0, &c, 1) != 1) _exit(1);
        _exit(0);
    }
    clock_gettime(CLOCK_MONOTONIC, &t0);
    do {
        usleep(1000);
        clock_gettime(CLOCK_MONOTONIC, &t1);
    } while ((t1.tv_sec - t0.tv_sec) * 1000 + (t1.tv_nsec - t0.tv_nsec) / 1000000 < ms);
    return after();
}
"#;

/// `VFORK_SIGNAL_FIXTURE` run for `ms` after its vfork, attached while it sleeps in
/// `vfork`: `send(pid)` runs once it is traced, then the vfork child is let go. Returns
/// the state, the child, `attach`'s result and how long attach took after the release.
async fn attach_around_vfork(
    name: &str,
    ms: u32,
    send: impl FnOnce(i32),
) -> (
    Arc<Mutex<AppState>>,
    std::process::Child,
    Value,
    std::time::Duration,
) {
    use std::io::Write;
    let (state, root) = pthread_state(name, "vsig", VFORK_SIGNAL_FIXTURE).await;
    let mut child = std::process::Command::new(root.join("vsig"))
        .arg(ms.to_string())
        .current_dir(&root)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("spawn vsig");
    let pid = child.id() as i32;
    let vfork_nr = libc::SYS_vfork.to_string();
    let started = std::time::Instant::now();
    while std::fs::read_to_string(format!("/proc/{pid}/syscall"))
        .unwrap_or_default()
        .split_whitespace()
        .next()
        != Some(vfork_nr.as_str())
    {
        assert!(
            started.elapsed().as_secs() < 10,
            "pid {pid} never reached vfork"
        );
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    // attach waits for the SIGSTOP, which comes only once the vfork child is gone.
    let attach = tokio::spawn({
        let state = state.clone();
        async move { call_tool("attach", json!({ "pid": pid }), &state).await }
    });
    while proc_status(pid.into(), "TracerPid:").as_deref() == Some("0") {
        assert!(started.elapsed().as_secs() < 10, "pid {pid} never traced");
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    send(pid);
    let released = std::time::Instant::now();
    child.stdin.take().unwrap().write_all(b"g").unwrap();
    let attached = tokio::time::timeout(std::time::Duration::from_secs(20), attach)
        .await
        .expect("attach returned once the vfork child exited")
        .unwrap()
        .expect("attach");
    (state, child, attached, released.elapsed())
}

/// Continue to the breakpoint on `after` (no SIGSTOP stop on the way), then to the
/// exit: 7 if a handler ran.
async fn after_then_exit_code(state: &Arc<Mutex<AppState>>, attached: &Value) -> Value {
    tool(state, "set_breakpoint", json!({ "addr": "after" })).await;
    let stop = cont(state).await;
    assert_eq!(
        stop["stop_reason"]["kind"], "breakpoint",
        "{attached} then {stop}"
    );
    assert!(
        text(&stop["stop_reason"]["location"]).starts_with("after"),
        "{stop}"
    );
    let exit = cont(state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    exit["stop_reason"]["exit_code"].clone()
}

/// To the thread itself (private queue, like the attach SIGSTOP): dequeued first.
fn tgkill_usr1(pid: i32) {
    unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, libc::SIGUSR1) };
}

/// A signal queued to the target before the attach SIGSTOP comes out first (#588):
/// attach passes it and delivers it on the first resume, and that resume does not
/// report the SIGSTOP. Deterministic: the target sleeps in `vfork` while the attach
/// queues its SIGSTOP and the test a SIGUSR1 (lower-numbered, so dequeued first), and
/// both wait for the vfork child to let it go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_passes_a_signal_queued_before_its_sigstop_and_delivers_it() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, mut child, attached, _) =
        attach_around_vfork("debug-attach-queued-signal", 0, tgkill_usr1).await;
    // The handler ran: SIGUSR1 was delivered, not dropped.
    assert_eq!(after_then_exit_code(&state, &attached).await, 7);
    assert_eq!(
        attached["signals_on_resume"],
        json!(["SIGUSR1"]),
        "{attached}"
    );
    let _ = child.wait();
}

/// A SIGCONT sent around the attach discards the queued attach SIGSTOP: attach keeps
/// the signal stop at hand as its own instead of waiting for a SIGSTOP that never comes
/// while the target runs on. The vfork child's SIGCHLD (shared queue, like the
/// SIGCONT, and lower-numbered) comes first; the SIGCONT stop follows on the first
/// `continue`, and it reaches the handler. No SIGSTOP stop at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_does_not_wait_for_a_sigstop_a_sigcont_discarded() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, mut child, attached, took) =
        attach_around_vfork("debug-attach-sigcont", 3000, |pid| unsafe {
            libc::kill(pid, libc::SIGCONT);
        })
        .await;
    assert!(
        took < std::time::Duration::from_secs(1),
        "attach took {took:?}: {attached}"
    );
    tool(&state, "set_breakpoint", json!({ "addr": "after" })).await;
    let mut stops = Vec::new();
    let exit = loop {
        let stop = cont(&state).await;
        let reason = &stop["stop_reason"];
        assert_ne!(
            reason["signal"], "SIGSTOP",
            "{attached} then {stops:?} {stop}"
        );
        stops.push(stop.to_string());
        match text(&reason["kind"]) {
            "signal" | "breakpoint" if stops.len() < 6 => {}
            _ => break stop,
        }
    };
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{stops:?}");
    // The SIGCONT handler ran: delivered, not dropped.
    assert_eq!(exit["stop_reason"]["exit_code"], 7, "{stops:?}");
    let _ = child.wait();
}

/// A signal held at attach goes with a detach before any resume: not lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_right_after_attach_delivers_the_held_signal() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, mut child, attached, _) =
        attach_around_vfork("debug-attach-detach-signal", 0, tgkill_usr1).await;
    assert_eq!(
        attached["signals_on_resume"],
        json!(["SIGUSR1"]),
        "{attached}"
    );
    tool(&state, "detach", json!({})).await;
    let status = child.wait().expect("wait vsig");
    assert_eq!(
        status.code(),
        Some(7),
        "the SIGUSR1 handler ran: {status:?}"
    );
}

/// Built as `xl` (the launcher) and `xn` (`-DNEW`, the image it execs). `xl <MiB>
/// <path>` dirties that much memory, writes one byte to stdout and execs `path`: the
/// old image's teardown in `execve` holds `cred_guard_mutex` long enough that an
/// attach sent on that byte waits on the mutex and lands once the new image is mapped,
/// before the exec is reported.
const EXEC_ATTACH_FIXTURE: &str = r#"#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
__attribute__((noinline)) int after_exec(void) { return 5; }
int main(int argc, char **argv) {
#ifdef NEW
    (void)argc; (void)argv;
    /* An attach that comes late, under load, still stops it before after_exec. */
    usleep(300000);
    return after_exec();
#else
    if (argc < 3) return 1;
    size_t len = (size_t)atoi(argv[1]) << 20;
    char *p = mmap(0, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) return 1;
    madvise(p, len, MADV_NOHUGEPAGE);
    memset(p, 1, len);
    if (write(1, "r", 1) != 1) return 1;
    execv(argv[2], argv + 2);
    return 1;
#endif
}
"#;

/// Attach in the middle of `execve` (#588): the legacy exec SIGTRAP comes before the
/// attach SIGSTOP. attach must report the new image and absorb both, so the first
/// `continue` runs to the next breakpoint with no SIGSTOP stop. Every attempt that
/// attached once the exec had begun checks that; attempts that attached before it are
/// dropped. At least one must have attached mid-exec (`exec_during_attach`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_mid_exec_absorbs_the_exec_sigtrap_and_its_own_sigstop() {
    use std::io::Read;
    const ATTEMPTS: usize = 16;
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("debug-attach-mid-exec", "xl", EXEC_ATTACH_FIXTURE).await;
    let status = std::process::Command::new("gcc")
        .args(["-O0", "-g", "-DNEW", "-o", "xn", "xl.c"])
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success(), "xn fixture build failed");
    let new_image = root.join("xn");
    let (mut mid_exec, mut after_exec) = (0, 0);
    for attempt in 0..ATTEMPTS {
        let mut child = std::process::Command::new(root.join("xl"))
            .arg("384")
            .arg(&new_image)
            .current_dir(&root)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn xl");
        let mut ready = [0u8; 1];
        child.stdout.take().unwrap().read_exact(&mut ready).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1));
        let attached = tool(&state, "attach", json!({ "pid": child.id() as i64 })).await;
        let exe = std::fs::read_link(format!("/proc/{}/exe", child.id())).unwrap_or_default();
        if !exe.ends_with("xn") {
            // Attached before the exec began: not this case.
            tool(&state, "reset", json!({})).await;
            let _ = child.wait();
            continue;
        }
        after_exec += 1;
        if attached["exec_during_attach"] == true {
            mid_exec += 1;
        }
        tool(&state, "set_breakpoint", json!({ "addr": "after_exec" })).await;
        let stop = cont(&state).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "breakpoint",
            "attempt {attempt}: {attached} then {stop}"
        );
        let exit = cont(&state).await;
        assert_eq!(
            exit["stop_reason"]["exit_code"], 5,
            "attempt {attempt}: {exit}"
        );
        // Reported in the new image.
        assert!(
            Path::new(text(&attached["binary"])).ends_with("xn"),
            "attempt {attempt}: {attached}"
        );
        let _ = child.wait();
        if mid_exec > 0 {
            break;
        }
    }
    eprintln!("attach mid-exec: {mid_exec} of {after_exec} attaches after the exec began");
    assert!(
        mid_exec > 0,
        "no attach landed mid-exec in {ATTEMPTS} attempts ({after_exec} after the exec)"
    );
}

/// Two workers each call `tick(1..=6)`.
const TWO_TICKERS_FIXTURE: &str = r#"#include <pthread.h>
#include <stdio.h>
volatile int ticks;
__attribute__((noinline)) void tick(int i) {
    __atomic_add_fetch(&ticks, i, __ATOMIC_SEQ_CST);
}
void *worker(void *arg) {
    (void)arg;
    for (int i = 1; i <= 6; i++) {
        tick(i);
    }
    return NULL;
}
int main(void) {
    pthread_t t[2];
    for (int i = 0; i < 2; i++) pthread_create(&t[i], NULL, worker, NULL);
    for (int i = 0; i < 2; i++) pthread_join(t[i], NULL);
    printf("ticks=%d\n", ticks);
    return 0;
}
"#;

/// One breakpoint stop on `tick` with a hardware and a software breakpoint there (#578):
/// kind, breakpoint_id, also_hit, tid and the (hardware, software) hit counts at the stop.
#[derive(Debug)]
struct SiteStop {
    kind: String,
    id: Value,
    also_hit: Value,
    tid: i64,
    hits: (u64, u64),
}

/// `continue` to a clean exit; every breakpoint stop must sit on `tick` (RIP on it).
async fn site_stops_to_exit(
    state: &Arc<Mutex<AppState>>,
    tick: u64,
    (hw, sw): (u64, u64),
    stdout: &str,
    most: usize,
) -> Vec<SiteStop> {
    let mut stops = Vec::new();
    loop {
        let stop = cont(state).await;
        let reason = &stop["stop_reason"];
        match text(&reason["kind"]) {
            kind @ ("breakpoint" | "hardware_breakpoint") => {
                let regs = tool(state, "get_regs", json!({})).await;
                assert_eq!(regs["regs"]["rip"].as_u64(), Some(tick), "{stop}");
                let hits = {
                    let app = state.lock().await;
                    let count = |id| app.session.hit_count(id).expect("breakpoint exists");
                    (count(hw), count(sw))
                };
                stops.push(SiteStop {
                    kind: kind.to_string(),
                    id: reason["breakpoint_id"].clone(),
                    also_hit: reason["also_hit"].clone(),
                    tid: reason["tid"].as_i64().unwrap_or_default(),
                    hits,
                });
            }
            "exiting" | "thread_exiting" => {}
            "exited" => {
                assert_eq!(reason["exit_code"], 0, "{stop}");
                break;
            }
            _ => panic!("unexpected stop after {stops:?}: {stop}"),
        }
        assert!(stops.len() <= most, "{stops:?}");
    }
    let out = tool(state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], stdout, "{out}");
    stops
}

/// `(kind, breakpoint_id, also_hit, hits)` of each stop.
fn site_rows(stops: &[SiteStop]) -> Vec<(&str, Value, Value, (u64, u64))> {
    stops
        .iter()
        .map(|s| (s.kind.as_str(), s.id.clone(), s.also_hit.clone(), s.hits))
        .collect()
}

/// Launch `bin` built from `src` with `stop_at_exit`, then plant a hardware and a
/// software breakpoint on `tick` in the given order. Returns state, `tick` and the
/// (hardware, software) ids.
async fn hw_and_sw_on_tick(
    name: &str,
    (bin, src): (&str, &str),
    stop_at_exit: &str,
    hw_first: bool,
    hw_condition: Option<&str>,
) -> (Arc<Mutex<AppState>>, u64, (u64, u64)) {
    let (state, _root) = pthread_state(name, bin, src).await;
    tool(
        &state,
        "launch",
        json!({ "binary": bin, "stop_at_exit": stop_at_exit }),
    )
    .await;
    let tick = symbol_addr(&state, "tick").await;
    let mut hw_args = json!({ "addr": "tick", "kind": "hardware" });
    if let Some(cond) = hw_condition {
        hw_args["condition"] = json!(cond);
    }
    let sw_args = json!({ "addr": tick });
    let (hw, sw) = if hw_first {
        let hw = tool(&state, "set_breakpoint", hw_args).await;
        (hw, tool(&state, "set_breakpoint", sw_args).await)
    } else {
        let sw = tool(&state, "set_breakpoint", sw_args).await;
        (tool(&state, "set_breakpoint", hw_args).await, sw)
    };
    assert_eq!(hw["kind"], "hardware", "{hw}");
    assert_eq!(sw["kind"], "software", "{sw}");
    let ids = (hw["id"].as_u64().unwrap(), sw["id"].as_u64().unwrap());
    (state, tick, ids)
}

/// A hardware and a software breakpoint at one address (#578): each trip through the
/// site is one stop on it, reporting the lower id with the other in `also_hit`, and
/// counts one hit for each. The step-off runs the real instruction with the hardware
/// slot masked, so the target runs all six ticks to a clean exit, in every
/// `stop_at_exit` mode and whichever breakpoint was set first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hardware_and_software_breakpoint_share_an_address() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads", "never"] {
        for hw_first in [true, false] {
            let name = format!("debug-hw-sw-{mode}-{hw_first}");
            let fixture = ("ticker", TICKER_FIXTURE);
            let (state, tick, (hw, sw)) =
                hw_and_sw_on_tick(&name, fixture, mode, hw_first, None).await;
            let stops = site_stops_to_exit(&state, tick, (hw, sw), "ticks=21\n", 6).await;
            let (kind, id, other) = if hw_first {
                ("hardware_breakpoint", hw, sw)
            } else {
                ("breakpoint", sw, hw)
            };
            let want: Vec<_> = (1..=6u64)
                .map(|n| (kind, json!(id), json!([other]), (n, n)))
                .collect();
            assert_eq!(site_rows(&stops), want, "{mode} hw_first={hw_first}");
        }
    }
}

/// The hardware id's condition is its own (#578): a false one leaves the software id to
/// report the stop, and both still count every trip.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hardware_and_software_breakpoint_conditions_at_one_address() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let fixture = ("ticker", TICKER_FIXTURE);
    let cond = Some("rdi == 3");
    let (state, tick, (hw, sw)) =
        hw_and_sw_on_tick("debug-hw-sw-cond", fixture, "process", true, cond).await;
    let stops = site_stops_to_exit(&state, tick, (hw, sw), "ticks=21\n", 6).await;
    let want: Vec<_> = (1..=6u64)
        .map(|n| match n {
            3 => ("hardware_breakpoint", json!(hw), json!([sw]), (n, n)),
            _ => ("breakpoint", json!(sw), Value::Null, (n, n)),
        })
        .collect();
    assert_eq!(site_rows(&stops), want);
}

/// Two threads through a site with a hardware and a software breakpoint (#578): twelve
/// stops, six per worker, each counting one hit for both ids, and a clean exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hardware_and_software_breakpoint_share_an_address_across_threads() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        let name = format!("debug-hw-sw-mt-{mode}");
        let fixture = ("tickers", TWO_TICKERS_FIXTURE);
        let (state, tick, (hw, sw)) = hw_and_sw_on_tick(&name, fixture, mode, true, None).await;
        let stops = site_stops_to_exit(&state, tick, (hw, sw), "ticks=42\n", 12).await;
        let want: Vec<_> = (1..=12u64)
            .map(|n| ("hardware_breakpoint", json!(hw), json!([sw]), (n, n)))
            .collect();
        assert_eq!(site_rows(&stops), want, "{mode}");
        let mut per_tid = std::collections::BTreeMap::<i64, usize>::new();
        for s in &stops {
            *per_tid.entry(s.tid).or_default() += 1;
        }
        let per_tid: Vec<usize> = per_tid.into_values().collect();
        assert_eq!(per_tid, [6, 6], "{mode}: {stops:?}");
    }
}

/// `step` until the current thread's RIP is back on `tick` (#596), at most 200 times;
/// every step before that must be a plain one. Returns the step that landed there.
async fn step_back_onto(state: &Arc<Mutex<AppState>>, tick: u64) -> Value {
    for _ in 0..200 {
        let step = tool(state, "step", json!({})).await;
        let regs = tool(state, "get_regs", json!({})).await;
        if regs["regs"]["rip"].as_u64() == Some(tick) {
            return step;
        }
        let reason = &step["stop_reason"];
        let plain = match text(&reason["kind"]) {
            "step" => true,
            "signal" => reason["signal"] == "SIGTRAP",
            _ => false,
        };
        assert!(plain, "{step}");
    }
    panic!("200 steps never came back to tick");
}

/// The hit counts of breakpoints `a` and `b` on the active target.
async fn hits_of(state: &Arc<Mutex<AppState>>, (a, b): (u64, u64)) -> (u64, u64) {
    let app = state.lock().await;
    let count = |id| app.session.hit_count(id).expect("breakpoint exists");
    (count(a), count(b))
}

/// Leave the stop a step made on `tick`. `step` runs the instruction there (`push
/// rbp`) once, without a hit: RIP one byte on. `continue` stops on the next call's pass
/// (`rdi` 3), never on the same one again.
async fn leave_landing(state: &Arc<Mutex<AppState>>, tick: u64, by_step: bool) -> Value {
    if by_step {
        let step = tool(state, "step", json!({})).await;
        assert_eq!(step["stop_reason"]["kind"], "step", "{step}");
        let regs = tool(state, "get_regs", json!({})).await;
        assert_eq!(regs["regs"]["rip"].as_u64(), Some(tick + 1), "{regs}");
        step
    } else {
        let stop = cont(state).await;
        let regs = tool(state, "get_regs", json!({})).await;
        assert_eq!(regs["regs"]["rip"].as_u64(), Some(tick), "{stop} {regs}");
        assert_eq!(regs["regs"]["rdi"].as_u64(), Some(3), "{stop} {regs}");
        stop
    }
}

/// A `step` that lands on an armed software breakpoint (#596): from the hit on `tick`,
/// step until RIP is back on `tick` (the `call` of the next tick). That step is a hit
/// of the breakpoint, counted once, with RIP on `tick` (no rewind). The next `step`
/// runs `push rbp` once without counting again; or `continue` stops on the third call.
/// The target then runs to a clean exit with `ticks=21`: before the fix the `push` ran
/// twice and `tick`'s `ret` jumped into libc (SIGSEGV).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_onto_software_breakpoint_is_one_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        for by_step in [true, false] {
            let ctx = format!("{mode} by_step={by_step}");
            let name = format!("debug-step-onto-sw-{mode}-{by_step}");
            let (state, tick) = sw_on_tick(&name, ("ticker", TICKER_FIXTURE), mode).await;
            let first = cont(&state).await;
            assert_eq!(first["stop_reason"]["kind"], "breakpoint", "{ctx}: {first}");
            let id = first["stop_reason"]["breakpoint_id"].as_u64().expect("id");
            assert_eq!(hits_of(&state, (id, id)).await, (1, 1), "{ctx}");
            let landed = step_back_onto(&state, tick).await;
            let reason = &landed["stop_reason"];
            assert_eq!(reason["kind"], "breakpoint", "{ctx}: {landed}");
            assert_eq!(reason["breakpoint_id"], id, "{ctx}: {landed}");
            assert_eq!(reason["also_hit"], Value::Null, "{ctx}: {landed}");
            assert_eq!(hits_of(&state, (id, id)).await, (2, 2), "{ctx}");
            let left = leave_landing(&state, tick, by_step).await;
            let (from, most) = if by_step {
                assert_eq!(hits_of(&state, (id, id)).await, (2, 2), "{ctx}: {left}");
                (3, 4)
            } else {
                assert_eq!(left["stop_reason"]["kind"], "breakpoint", "{ctx}: {left}");
                assert_eq!(hits_of(&state, (id, id)).await, (3, 3), "{ctx}: {left}");
                (4, 3)
            };
            let stops = site_stops_to_exit(&state, tick, (id, id), "ticks=21\n", most).await;
            let want: Vec<_> = (from..=6u64)
                .map(|n| ("breakpoint", json!(id), Value::Null, (n, n)))
                .collect();
            assert_eq!(site_rows(&stops), want, "{ctx}");
        }
    }
}

/// The same with a hardware execute breakpoint on `tick` too (#596 on #578's site): the
/// landing step is one hit of both ids, reported as a stop on that site under
/// `continue` is (the lower id, the other in `also_hit`). The next `step` runs `push
/// rbp` once with the DR slot masked, and the target runs to a clean exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_onto_hardware_and_software_breakpoint_is_one_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        for hw_first in [true, false] {
            let ctx = format!("{mode} hw_first={hw_first}");
            let name = format!("debug-step-onto-hw-sw-{mode}-{hw_first}");
            let fixture = ("ticker", TICKER_FIXTURE);
            let (state, tick, (hw, sw)) =
                hw_and_sw_on_tick(&name, fixture, mode, hw_first, None).await;
            let (kind, id, other) = if hw_first {
                ("hardware_breakpoint", hw, sw)
            } else {
                ("breakpoint", sw, hw)
            };
            let first = cont(&state).await;
            assert_eq!(first["stop_reason"]["kind"], kind, "{ctx}: {first}");
            assert_eq!(hits_of(&state, (hw, sw)).await, (1, 1), "{ctx}");
            let landed = step_back_onto(&state, tick).await;
            let reason = &landed["stop_reason"];
            assert_eq!(reason["kind"], kind, "{ctx}: {landed}");
            assert_eq!(reason["breakpoint_id"], id, "{ctx}: {landed}");
            assert_eq!(reason["also_hit"], json!([other]), "{ctx}: {landed}");
            assert_eq!(hits_of(&state, (hw, sw)).await, (2, 2), "{ctx}");
            leave_landing(&state, tick, true).await;
            assert_eq!(hits_of(&state, (hw, sw)).await, (2, 2), "{ctx}");
            let stops = site_stops_to_exit(&state, tick, (hw, sw), "ticks=21\n", 4).await;
            let want: Vec<_> = (3..=6u64)
                .map(|n| (kind, json!(id), json!([other]), (n, n)))
                .collect();
            assert_eq!(site_rows(&stops), want, "{ctx}");
        }
    }
}

/// A step that lands on a site whose ids would not stop there (#596): a false
/// condition and a `log` action. The hit is counted and logged, the step is reported
/// as a plain step (with `logged`), and the next `step` runs `push rbp` once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_onto_conditional_breakpoint_counts_without_stopping() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-onto-cond", "ticker", TICKER_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "ticker" })).await;
    let tick = symbol_addr(&state, "tick").await;
    let cond = json!({ "addr": tick, "condition": "rdi != 2" });
    let id = tool(&state, "set_breakpoint", cond).await["id"]
        .as_u64()
        .expect("id");
    let log = json!({ "addr": tick, "action": "log" });
    let log = tool(&state, "set_breakpoint", log).await["id"]
        .as_u64()
        .expect("log id");
    let first = cont(&state).await;
    assert_eq!(first["stop_reason"]["breakpoint_id"], id, "{first}");
    assert_eq!(hits_of(&state, (id, log)).await, (1, 1));
    let landed = step_back_onto(&state, tick).await;
    let reason = &landed["stop_reason"];
    assert_eq!(reason["kind"], "step", "{landed}");
    assert_eq!(reason["signal"], "SIGTRAP", "{landed}");
    assert_eq!(reason["breakpoint_id"], Value::Null, "{landed}");
    assert_eq!(reason["logged"]["logged_hits"], 1, "{landed}");
    assert_eq!(hits_of(&state, (id, log)).await, (2, 2));
    leave_landing(&state, tick, true).await;
    assert_eq!(hits_of(&state, (id, log)).await, (2, 2));
    let stops = site_stops_to_exit(&state, tick, (id, log), "ticks=21\n", 4).await;
    let want: Vec<_> = (3..=6u64)
        .map(|n| ("breakpoint", json!(id), Value::Null, (n, n)))
        .collect();
    assert_eq!(site_rows(&stops), want);
}

/// `continue` to a clean exit printing `stdout`, at most `most` stops; returns the hit
/// counts of `ids` at the last stop before the exit.
async fn hits_at_exit(
    state: &Arc<Mutex<AppState>>,
    ids: &[u64],
    stdout: &str,
    most: usize,
) -> Vec<u64> {
    let mut last = Vec::new();
    for _ in 0..most {
        let stop = cont(state).await;
        let reason = &stop["stop_reason"];
        match text(&reason["kind"]) {
            "exited" => {
                assert_eq!(reason["exit_code"], 0, "{stop}");
                let out = tool(state, "read_output", json!({})).await;
                assert_eq!(out["stdout"]["text"], stdout, "{out}");
                return last;
            }
            "breakpoint" | "hardware_breakpoint" | "watchpoint" | "exiting" => {}
            _ => panic!("unexpected stop: {stop}"),
        }
        let app = state.lock().await;
        last = ids
            .iter()
            .map(|id| app.session.hit_count(*id).expect("breakpoint exists"))
            .collect();
    }
    panic!("no exit within {most} stops");
}

/// A hardware and a software breakpoint on `tick`, a step lands on it (#596), then
/// one of them is removed. The landing counted the hardware hit and left RF set, as
/// the CPU does after that breakpoint's own trap: with the software id (and its
/// step-off) gone, the next `step` or `continue` runs `push rbp` without tripping the
/// hardware slot again on the same pass. Either way the kept id counts six hits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_onto_hardware_and_software_breakpoint_then_remove_one() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for remove_sw in [true, false] {
        for by_step in [true, false] {
            let ctx = format!("remove_sw={remove_sw} by_step={by_step}");
            let name = format!("debug-step-onto-hw-sw-rm-{remove_sw}-{by_step}");
            let fixture = ("ticker", TICKER_FIXTURE);
            let (state, tick, (hw, sw)) =
                hw_and_sw_on_tick(&name, fixture, "process", true, None).await;
            cont(&state).await;
            step_back_onto(&state, tick).await;
            assert_eq!(hits_of(&state, (hw, sw)).await, (2, 2), "{ctx}");
            let (gone, kept) = if remove_sw { (sw, hw) } else { (hw, sw) };
            tool(&state, "remove_breakpoint", json!({ "id": gone })).await;
            // With the software ids gone there is no step-off: a plain step.
            let left = if by_step && remove_sw {
                let step = tool(&state, "step", json!({})).await;
                assert_eq!(step["stop_reason"]["signal"], "SIGTRAP", "{ctx}: {step}");
                assert_eq!(step["stop_reason"]["breakpoint_id"], Value::Null, "{step}");
                let regs = tool(&state, "get_regs", json!({})).await;
                assert_eq!(regs["regs"]["rip"].as_u64(), Some(tick + 1), "{regs}");
                step
            } else {
                leave_landing(&state, tick, by_step).await
            };
            let want = if by_step { 2 } else { 3 };
            assert_eq!(hits_of(&state, (kept, kept)).await.0, want, "{ctx}: {left}");
            let last = hits_at_exit(&state, &[kept], "ticks=21\n", 8).await;
            assert_eq!(last, [6], "{ctx}");
        }
    }
}

/// A breakpoint's step-off that lands on the next armed site (#596): breakpoints on
/// `tick` and `tick+1`. The `step` off `tick` is a hit of `tick+1`, counted once; the
/// next `step` runs that instruction once, and both count six hits by the exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_off_landing_on_the_next_site_is_one_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-off-land", "ticker", TICKER_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "ticker" })).await;
    let tick = symbol_addr(&state, "tick").await;
    let b1 = tool(&state, "set_breakpoint", json!({ "addr": tick })).await["id"]
        .as_u64()
        .expect("id");
    let b2 = tool(&state, "set_breakpoint", json!({ "addr": tick + 1 })).await["id"]
        .as_u64()
        .expect("id");
    let first = cont(&state).await;
    assert_eq!(first["stop_reason"]["breakpoint_id"], b1, "{first}");
    let step = tool(&state, "step", json!({})).await;
    let reason = &step["stop_reason"];
    assert_eq!(reason["kind"], "breakpoint", "{step}");
    assert_eq!(reason["breakpoint_id"], b2, "{step}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rip"].as_u64(), Some(tick + 1), "{regs}");
    assert_eq!(hits_of(&state, (b1, b2)).await, (1, 1));
    let step = tool(&state, "step", json!({})).await;
    assert_eq!(step["stop_reason"]["kind"], "step", "{step}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_ne!(regs["regs"]["rip"].as_u64(), Some(tick + 1), "{regs}");
    assert_eq!(hits_of(&state, (b1, b2)).await, (1, 1));
    let last = hits_at_exit(&state, &[b1, b2], "ticks=21\n", 12).await;
    assert_eq!(last, [6, 6]);
}

const SIGNAL_HANDLER_FIXTURE: &str = r#"#include <signal.h>
#include <stdio.h>
#include <unistd.h>
volatile int handled;
void on_usr1(int s) { (void)s; handled++; }
int main(void) {
    signal(SIGUSR1, on_usr1);
    kill(getpid(), SIGUSR1);
    kill(getpid(), SIGUSR1);
    printf("handled=%d\n", handled);
    return 0;
}
"#;

/// A `step` from a signal stop enters the handler (#596): with a breakpoint on the
/// handler, that is a hit of it, though the trap is not a TRAP_TRACE one. The next
/// `step` runs the handler's first instruction once, and the second signal's handler
/// run hits it again: two hits and `handled=2`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_into_signal_handler_onto_breakpoint_is_one_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-sig-land", "sig", SIGNAL_HANDLER_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "sig" })).await;
    let handler = symbol_addr(&state, "on_usr1").await;
    let id = tool(&state, "set_breakpoint", json!({ "addr": handler })).await["id"]
        .as_u64()
        .expect("id");
    let first = cont(&state).await;
    assert_eq!(first["stop_reason"]["signal"], "SIGUSR1", "{first}");
    let step = tool(&state, "step", json!({})).await;
    let reason = &step["stop_reason"];
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rip"].as_u64(), Some(handler), "{step} {regs}");
    assert_eq!(reason["kind"], "breakpoint", "{step}");
    assert_eq!(reason["breakpoint_id"], id, "{step}");
    assert_eq!(hits_of(&state, (id, id)).await, (1, 1));
    let step = tool(&state, "step", json!({})).await;
    assert_eq!(step["stop_reason"]["kind"], "step", "{step}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rip"].as_u64(), Some(handler + 1), "{regs}");
    let mut last = Vec::new();
    for _ in 0..6 {
        let stop = cont(&state).await;
        let reason = &stop["stop_reason"];
        match text(&reason["kind"]) {
            "exited" => {
                assert_eq!(reason["exit_code"], 0, "{stop}");
                break;
            }
            // The second SIGUSR1 stop, then its handler's hit.
            "signal" => assert_eq!(reason["signal"], "SIGUSR1", "{stop}"),
            "exiting" => {}
            "breakpoint" => last.push(hits_of(&state, (id, id)).await.0),
            _ => panic!("unexpected stop: {stop}"),
        }
    }
    assert_eq!(last, [2]);
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "handled=2\n", "{out}");
}

/// A `step` that both trips a data watchpoint and lands on an armed site (#596): the
/// `call` into `tick` writes the watched return-address slot. The watchpoint is the
/// stop reported, with the breakpoint in `also_hit` and its hit counted; the next
/// `step` (or `continue`) runs `push rbp` once, and `tick` counts six hits by the exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_onto_breakpoint_that_trips_a_watchpoint_is_one_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for by_step in [true, false] {
        let name = format!("debug-step-watch-land-{by_step}");
        let (state, tick) = sw_on_tick(&name, ("ticker", TICKER_FIXTURE), "process").await;
        let first = cont(&state).await;
        let id = first["stop_reason"]["breakpoint_id"].as_u64().expect("id");
        let regs = tool(&state, "get_regs", json!({})).await;
        let rsp = regs["regs"]["rsp"].as_u64().expect("rsp");
        let w = json!({ "addr": rsp, "kind": "watch_write", "len": 8 });
        let w = tool(&state, "set_breakpoint", w).await["id"]
            .as_u64()
            .expect("watch id");
        let landed = step_back_onto(&state, tick).await;
        let reason = &landed["stop_reason"];
        assert_eq!(reason["kind"], "watchpoint", "{landed}");
        assert_eq!(reason["breakpoint_id"], w, "{landed}");
        assert_eq!(reason["also_hit"], json!([id]), "{landed}");
        assert_eq!(hits_of(&state, (id, w)).await, (2, 1));
        if by_step {
            leave_landing(&state, tick, true).await;
            assert_eq!(hits_of(&state, (id, w)).await, (2, 1));
        }
        let last = hits_at_exit(&state, &[id], "ticks=21\n", 200).await;
        assert_eq!(last, [6], "by_step={by_step}");
    }
}

/// What `push_watch_to_exit` saw: breakpoint stops per tid, and each watchpoint stop as
/// `(tid, old_hex, new_hex)`.
#[derive(Debug, Default)]
struct PushWatch {
    breakpoint_stops: std::collections::BTreeMap<i64, usize>,
    watch_hits: Vec<(i64, Value, Value)>,
}

/// `continue` to a clean exit through breakpoint stops on `tick` (#598). At the first
/// one, a write watchpoint goes on `[rsp-8]`: the slot the stopped thread's `push rbp`
/// at `tick` writes, which is the instruction the breakpoint's step-off runs. From then
/// on, the stop after each of that thread's breakpoint stops must be the watch hit, with
/// `pc_after` one byte into `tick` and the thread's `rbp` as the new value. After six
/// hits the watchpoint is removed (the exit path writes that stack slot as well).
async fn push_watch_to_exit(
    state: &Arc<Mutex<AppState>>,
    tick: u64,
    stop_kind: &str,
    also_hit: Value,
    stdout: &str,
) -> PushWatch {
    let mut seen = PushWatch::default();
    // (watch id, watched tid, the bytes the next hit must report as old).
    let mut watch: Option<(u64, i64, Value)> = None;
    // The watched thread's `rbp` at its last breakpoint stop, while its hit is due.
    let mut due: Option<u64> = None;
    loop {
        let stop = cont(state).await;
        let reason = &stop["stop_reason"];
        let kind = text(&reason["kind"]);
        let tid = reason["tid"].as_i64().unwrap_or_default();
        if let Some(rbp) = due.take() {
            let (id, watched, old) = watch.as_mut().expect("a hit is due on a watch");
            assert_eq!(kind, "watchpoint", "after {seen:?}: {stop}");
            assert_eq!(tid, *watched, "{stop}");
            let w = &reason["watch"];
            assert_eq!(reason["breakpoint_id"], *id, "{stop}");
            assert_eq!(w["pc_after"].as_u64(), Some(tick + 1), "{stop}");
            assert_eq!(w["old_hex"], *old, "{stop}");
            let n = seen.watch_hits.len() as u64 + 1;
            assert_eq!(w["hit_count"].as_u64(), Some(n), "{stop}");
            let new = json!(hex::encode(rbp.to_le_bytes()));
            assert_eq!(w["new_hex"], new, "{stop}");
            let regs = tool(state, "get_regs", json!({})).await;
            assert_eq!(regs["regs"]["rip"].as_u64(), Some(tick + 1), "{regs}");
            seen.watch_hits
                .push((tid, w["old_hex"].clone(), w["new_hex"].clone()));
            *old = new;
            if seen.watch_hits.len() == 6 {
                let id = *id;
                tool(state, "remove_breakpoint", json!({ "id": id })).await;
            }
            continue;
        }
        match kind {
            k if k == stop_kind => {
                assert_eq!(reason["also_hit"], also_hit, "{stop}");
                let regs = tool(state, "get_regs", json!({})).await;
                assert_eq!(regs["regs"]["rip"].as_u64(), Some(tick), "{regs}");
                *seen.breakpoint_stops.entry(tid).or_default() += 1;
                if watch.is_none() {
                    let rsp = regs["regs"]["rsp"].as_u64().expect("rsp");
                    let w = tool(
                        state,
                        "set_breakpoint",
                        json!({ "addr": rsp - 8, "kind": "watch_write", "len": 8 }),
                    )
                    .await;
                    assert_eq!(w["kind"], "watch_write", "{w}");
                    let id = w["id"].as_u64().expect("watch id");
                    watch = Some((id, tid, w["current_hex"].clone()));
                }
                let watched = watch.as_ref().map(|w| w.1);
                if watched == Some(tid) && seen.watch_hits.len() < 6 {
                    due = regs["regs"]["rbp"].as_u64();
                    assert!(due.is_some(), "{regs}");
                }
            }
            "exiting" | "thread_exiting" => {}
            "exited" => {
                assert_eq!(reason["exit_code"], 0, "{stop}");
                break;
            }
            _ => panic!("unexpected stop after {seen:?}: {stop}"),
        }
        let total: usize = seen.breakpoint_stops.values().sum();
        assert!(total <= 12, "{seen:?}");
    }
    let out = tool(state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], stdout, "{out}");
    seen
}

/// Launch `bin` built from `src` with `stop_at_exit` and a software breakpoint on
/// `tick`. Returns state and `tick`.
async fn sw_on_tick(
    name: &str,
    (bin, src): (&str, &str),
    stop_at_exit: &str,
) -> (Arc<Mutex<AppState>>, u64) {
    let (state, _root) = pthread_state(name, bin, src).await;
    tool(
        &state,
        "launch",
        json!({ "binary": bin, "stop_at_exit": stop_at_exit }),
    )
    .await;
    let tick = symbol_addr(&state, "tick").await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": tick })).await;
    assert_eq!(bp["kind"], "software", "{bp}");
    (state, tick)
}

/// The six hits of the watchpoint, all on one thread: the first old value is what the
/// slot held when the watchpoint was set, every later one the previous hit's new value.
fn assert_six_push_hits(seen: &PushWatch, ctx: &str) {
    assert_eq!(seen.watch_hits.len(), 6, "{ctx}: {seen:?}");
    for pair in seen.watch_hits.windows(2) {
        assert_eq!(pair[0].0, pair[1].0, "{ctx}: {seen:?}");
        assert_eq!(pair[1].1, pair[0].2, "{ctx}: {seen:?}");
    }
}

/// A software breakpoint's step-off that writes a watched address (#598): `push rbp` at
/// `tick` under the int3, `watch_write` on `[rsp-8]`. Each pass reports the breakpoint
/// and then the watch hit, with `pc_after` past the `push` and the right old and new
/// bytes; int3 is back after it, so the next pass stops on it again, and the target
/// runs all six ticks to a clean exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn software_breakpoint_step_off_reports_its_watchpoint_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        let name = format!("debug-sw-watch-{mode}");
        let fixture = ("ticker", TICKER_FIXTURE);
        let (state, tick) = sw_on_tick(&name, fixture, mode).await;
        let seen = push_watch_to_exit(&state, tick, "breakpoint", Value::Null, "ticks=21\n").await;
        let per_tid: Vec<usize> = seen.breakpoint_stops.values().copied().collect();
        assert_eq!(per_tid, [6], "{mode}: {seen:?}");
        assert_six_push_hits(&seen, mode);
    }
}

/// The same with a hardware execute breakpoint on `tick` too (#578's path): its stop
/// takes the int3 hit, and the step-off, run with that DR slot masked, reports the
/// watch hit instead of losing it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hardware_and_software_breakpoint_step_off_reports_its_watchpoint_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        let name = format!("debug-hw-sw-watch-{mode}");
        let fixture = ("ticker", TICKER_FIXTURE);
        let (state, tick, (_, sw)) = hw_and_sw_on_tick(&name, fixture, mode, true, None).await;
        let kind = "hardware_breakpoint";
        let seen = push_watch_to_exit(&state, tick, kind, json!([sw]), "ticks=21\n").await;
        let per_tid: Vec<usize> = seen.breakpoint_stops.values().copied().collect();
        assert_eq!(per_tid, [6], "{mode}: {seen:?}");
        assert_six_push_hits(&seen, mode);
    }
}

/// Two workers through a software breakpoint, one worker's `push` slot watched (#598):
/// six watch hits on that worker, six breakpoint stops on each, and a clean exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn software_breakpoint_step_off_reports_its_watchpoint_hit_across_threads() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        let name = format!("debug-sw-watch-mt-{mode}");
        let fixture = ("tickers", TWO_TICKERS_FIXTURE);
        let (state, tick) = sw_on_tick(&name, fixture, mode).await;
        let seen = push_watch_to_exit(&state, tick, "breakpoint", Value::Null, "ticks=42\n").await;
        let per_tid: Vec<usize> = seen.breakpoint_stops.values().copied().collect();
        assert_eq!(per_tid, [6, 6], "{mode}: {seen:?}");
        assert_six_push_hits(&seen, mode);
    }
}

/// One 16-byte `movaps` store over `gh.a` and `gh.b` per pass (#602). `store16` is that
/// instruction and a `ret`; pass `i` (in `rdi`) writes `a = i` and `b = 100 + i`.
const WIDE_STORE_FIXTURE: &str = r#"#include <emmintrin.h>
#include <stdio.h>
struct pair { long a; long b; };
struct pair gh __attribute__((aligned(16)));
void store16(long i, __m128i v);
__asm__(".text\n"
        ".globl store16\n"
        ".type store16, @function\n"
        "store16:\n"
        "    movaps %xmm0, gh(%rip)\n"
        "    ret\n"
        ".size store16, .-store16\n");
int main(void) {
    for (long i = 1; i <= 6; i++) {
        store16(i, _mm_set_epi64x(100 + i, i));
    }
    printf("a=%ld b=%ld\n", gh.a, gh.b);
    return 0;
}
"#;

/// `movaps %xmm0, gh(%rip)`: `0f 29 05` and a 32-bit displacement.
const MOVAPS_LEN: u64 = 7;

/// `set_breakpoint` with `args`; returns the new id.
async fn set_breakpoint_id(state: &Arc<Mutex<AppState>>, args: Value) -> u64 {
    let bp = tool(state, "set_breakpoint", args).await;
    bp["id"].as_u64().unwrap_or_else(|| panic!("{bp}"))
}

/// Launch the wide-store fixture with `stop_at_exit` and put an 8-byte `watch_write` on
/// `gh.a` and on `gh.b`, `a_extra` and `b_extra` merged into their arguments. Returns
/// state, `store16` and the (a, b) watch ids.
async fn wide_store_watched(
    name: &str,
    stop_at_exit: &str,
    a_extra: Value,
    b_extra: Value,
) -> (Arc<Mutex<AppState>>, u64, (u64, u64)) {
    let (state, _root) = pthread_state(name, "wide", WIDE_STORE_FIXTURE).await;
    let launch = json!({ "binary": "wide", "stop_at_exit": stop_at_exit });
    tool(&state, "launch", launch).await;
    let store16 = symbol_addr(&state, "store16").await;
    let mut ids = Vec::new();
    for (addr, extra) in [("gh", a_extra), ("gh+8", b_extra)] {
        let mut args = json!({ "addr": addr, "kind": "watch_write", "len": 8 });
        for (k, v) in extra.as_object().into_iter().flatten() {
            args[k] = v.clone();
        }
        ids.push(set_breakpoint_id(&state, args).await);
    }
    (state, store16, (ids[0], ids[1]))
}

/// What sits on `store16` besides the watchpoints: nothing (the plain watch trap), a
/// software breakpoint (the watch trap comes from its step-off), or a hardware and a
/// software one (#578: the hardware stop takes the int3 hit, the step-off is masked).
#[derive(Clone, Copy, Debug)]
enum WideSite {
    Plain,
    Software,
    HardwareAndSoftware,
}

/// Plant `site` on `store16`; returns the breakpoint stop it makes there:
/// `(kind, breakpoint_id, also_hit)`.
async fn plant_wide_site(
    state: &Arc<Mutex<AppState>>,
    store16: u64,
    site: WideSite,
) -> Option<(&'static str, u64, Value)> {
    match site {
        WideSite::Plain => None,
        WideSite::Software => {
            let sw = set_breakpoint_id(state, json!({ "addr": store16 })).await;
            Some(("breakpoint", sw, Value::Null))
        }
        WideSite::HardwareAndSoftware => {
            let hw = json!({ "addr": store16, "kind": "hardware" });
            let hw = set_breakpoint_id(state, hw).await;
            let sw = set_breakpoint_id(state, json!({ "addr": store16 })).await;
            Some(("hardware_breakpoint", hw, json!([sw])))
        }
    }
}

/// One stop of the wide-store fixture: its stop reason, the (a, b) watch hit counts and
/// RIP at that stop.
#[derive(Debug)]
struct WideStop {
    reason: Value,
    hits: (u64, u64),
    rip: u64,
}

/// `continue` to a clean exit printing `a=6 b=106`, at most `most` stops besides the
/// exit stops.
async fn wide_stops_to_exit(
    state: &Arc<Mutex<AppState>>,
    watches: (u64, u64),
    most: usize,
) -> Vec<WideStop> {
    let mut stops = Vec::new();
    loop {
        let stop = cont(state).await;
        let reason = stop["stop_reason"].clone();
        match text(&reason["kind"]) {
            "exiting" | "thread_exiting" => continue,
            "exited" => {
                assert_eq!(reason["exit_code"], 0, "{stop}");
                break;
            }
            _ => {}
        }
        let regs = tool(state, "get_regs", json!({})).await;
        let rip = regs["regs"]["rip"].as_u64().expect("rip");
        let hits = hits_of(state, watches).await;
        stops.push(WideStop { reason, hits, rip });
        assert!(stops.len() <= most, "{stops:?}");
    }
    let out = tool(state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "a=6 b=106\n", "{out}");
    stops
}

/// A field of the wide-store fixture after pass `n` (0: before the first pass), as a
/// watch reports its bytes.
fn wide_field(base: u64, n: u64) -> Value {
    let v = if n == 0 { 0 } else { base + n };
    json!(hex::encode(v.to_le_bytes()))
}

/// `w` is pass `n`'s write of watch `id` on the field at `base` (`a`: 0, `b`: 100):
/// its own old and new bytes, `hit_count` `n` and `pc_after` past the store.
fn assert_wide_detail(w: &Value, (id, base): (u64, u64), n: u64, store16: u64, ctx: &str) {
    assert_eq!(w["breakpoint_id"], id, "{ctx}: {w}");
    assert_eq!(w["old_hex"], wide_field(base, n - 1), "{ctx} pass {n}: {w}");
    assert_eq!(w["new_hex"], wide_field(base, n), "{ctx} pass {n}: {w}");
    assert_eq!(w["changed"], true, "{ctx}: {w}");
    assert_eq!(w["hit_count"], n, "{ctx}: {w}");
    let pc_after = Some(store16 + MOVAPS_LEN);
    assert_eq!(w["pc_after"].as_u64(), pc_after, "{ctx}: {w}");
}

/// The watchpoint stops among `stops`.
fn watch_stops(stops: &[WideStop]) -> Vec<&WideStop> {
    stops
        .iter()
        .filter(|s| s.reason["kind"] == "watchpoint")
        .collect()
}

/// A 16-byte store over two watched fields (#602) is one stop per pass, plain or from
/// a breakpoint's step-off (with a hardware breakpoint there too): the lower id is
/// reported with the other in `also_hit`, both count every pass, and `watch` and
/// `watches` carry each id's own old and new bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wide_store_over_two_watchpoints_is_one_stop_counting_both() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let sites = [
        WideSite::Plain,
        WideSite::Software,
        WideSite::HardwareAndSoftware,
    ];
    for mode in ["process", "threads"] {
        for site in sites {
            let ctx = format!("{mode} {site:?}");
            let name = format!("debug-wide-{mode}-{site:?}").to_lowercase();
            let (state, store16, (a, b)) =
                wide_store_watched(&name, mode, json!({}), json!({})).await;
            let bp = plant_wide_site(&state, store16, site).await;
            let stops = wide_stops_to_exit(&state, (a, b), 12).await;
            let mut n = 0;
            for s in &stops {
                let r = &s.reason;
                if r["kind"] != "watchpoint" {
                    let Some((kind, id, also_hit)) = &bp else {
                        panic!("{ctx}: {s:?}");
                    };
                    assert_eq!(r["kind"], *kind, "{ctx}: {s:?}");
                    assert_eq!(r["breakpoint_id"], *id, "{ctx}: {s:?}");
                    assert_eq!(r["also_hit"], *also_hit, "{ctx}: {s:?}");
                    assert_eq!(s.rip, store16, "{ctx}: {s:?}");
                    assert_eq!(s.hits, (n, n), "{ctx}: {s:?}");
                    continue;
                }
                n += 1;
                assert_eq!(r["breakpoint_id"], a, "{ctx}: {s:?}");
                assert_eq!(r["also_hit"], json!([b]), "{ctx}: {s:?}");
                assert_eq!(s.rip, store16 + MOVAPS_LEN, "{ctx}: {s:?}");
                assert_eq!(s.hits, (n, n), "{ctx}: {s:?}");
                assert_wide_detail(&r["watch"], (a, 0), n, store16, &ctx);
                let all = r["watches"].as_array().expect("watches");
                assert_eq!(all.len(), 2, "{ctx}: {s:?}");
                assert_wide_detail(&all[0], (a, 0), n, store16, &ctx);
                assert_wide_detail(&all[1], (b, 100), n, store16, &ctx);
            }
            assert_eq!(n, 6, "{ctx}: {stops:?}");
            let want = if bp.is_some() { 12 } else { 6 };
            assert_eq!(stops.len(), want, "{ctx}: {stops:?}");
        }
    }
}

/// Each watchpoint's condition is its own (#602): `a`'s holds on pass 3 only, so `b`
/// reports the other passes alone; with `b`'s holding on pass 5 only, passes 1, 2, 4
/// and 6 resume by themselves. Both ids count every pass either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wide_store_evaluates_each_watchpoints_condition() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for site in [WideSite::Plain, WideSite::Software] {
        let ctx = format!("one false {site:?}");
        let name = format!("debug-wide-cond-{site:?}").to_lowercase();
        let a_cond = json!({ "condition": "rdi == 3" });
        let (state, store16, (a, b)) =
            wide_store_watched(&name, "process", a_cond, json!({})).await;
        plant_wide_site(&state, store16, site).await;
        let stops = wide_stops_to_exit(&state, (a, b), 12).await;
        let hits = watch_stops(&stops);
        assert_eq!(hits.len(), 6, "{ctx}: {stops:?}");
        for (s, n) in hits.iter().zip(1u64..) {
            let r = &s.reason;
            assert_eq!(s.hits, (n, n), "{ctx}: {s:?}");
            if n == 3 {
                assert_eq!(r["breakpoint_id"], a, "{ctx}: {s:?}");
                assert_eq!(r["also_hit"], json!([b]), "{ctx}: {s:?}");
                assert_wide_detail(&r["watch"], (a, 0), n, store16, &ctx);
                let all = r["watches"].as_array().expect("watches");
                assert_wide_detail(&all[1], (b, 100), n, store16, &ctx);
            } else {
                assert_eq!(r["breakpoint_id"], b, "{ctx}: {s:?}");
                assert_eq!(r["also_hit"], Value::Null, "{ctx}: {s:?}");
                assert_eq!(r["watches"], Value::Null, "{ctx}: {s:?}");
                assert_wide_detail(&r["watch"], (b, 100), n, store16, &ctx);
            }
        }

        let ctx = format!("both false {site:?}");
        let name = format!("debug-wide-cond2-{site:?}").to_lowercase();
        let a_cond = json!({ "condition": "rdi == 3" });
        let b_cond = json!({ "condition": "rdi == 5" });
        let (state, store16, (a, b)) = wide_store_watched(&name, "process", a_cond, b_cond).await;
        plant_wide_site(&state, store16, site).await;
        let stops = wide_stops_to_exit(&state, (a, b), 12).await;
        let hits = watch_stops(&stops);
        assert_eq!(hits.len(), 2, "{ctx}: {stops:?}");
        let want = [(3, a, 0, 2), (5, b, 100, 1)];
        for (s, (n, id, base, skipped)) in hits.iter().zip(want) {
            let r = &s.reason;
            assert_eq!(s.hits, (n, n), "{ctx}: {s:?}");
            assert_eq!(r["breakpoint_id"], id, "{ctx}: {s:?}");
            assert_eq!(r["also_hit"], Value::Null, "{ctx}: {s:?}");
            assert_eq!(r["watches"], Value::Null, "{ctx}: {s:?}");
            assert_wide_detail(&r["watch"], (id, base), n, store16, &ctx);
            if matches!(site, WideSite::Plain) {
                let skips = &r["logged"]["condition_false_hits"];
                assert_eq!(*skips, skipped, "{ctx}: {s:?}");
            }
        }
    }
}

/// A logging watchpoint on `gh.a` beside a stopping one on `gh.b` (#602): every pass
/// stops on `b` alone and logs `a`'s hit with `a`'s own bytes. With both logging, no
/// pass stops on them and each id logs six rows of its own field.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wide_store_logs_a_watchpoint_beside_a_stopping_one() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for site in [WideSite::Plain, WideSite::Software] {
        for both_log in [false, true] {
            let ctx = format!("{site:?} both_log={both_log}");
            let name = format!("debug-wide-log-{site:?}-{both_log}").to_lowercase();
            let log = json!({ "action": "log" });
            let b_extra = if both_log { log.clone() } else { json!({}) };
            let (state, store16, (a, b)) = wide_store_watched(&name, "process", log, b_extra).await;
            plant_wide_site(&state, store16, site).await;
            let stops = wide_stops_to_exit(&state, (a, b), 12).await;
            let hits = watch_stops(&stops);
            let want = if both_log { 0 } else { 6 };
            assert_eq!(hits.len(), want, "{ctx}: {stops:?}");
            for (s, n) in hits.iter().zip(1u64..) {
                let r = &s.reason;
                assert_eq!(s.hits, (n, n), "{ctx}: {s:?}");
                assert_eq!(r["breakpoint_id"], b, "{ctx}: {s:?}");
                assert_eq!(r["also_hit"], Value::Null, "{ctx}: {s:?}");
                assert_eq!(r["watches"], Value::Null, "{ctx}: {s:?}");
                assert_eq!(r["logged"]["logged_hits"], 1, "{ctx}: {s:?}");
                assert_wide_detail(&r["watch"], (b, 100), n, store16, &ctx);
            }
            let logging = if both_log {
                vec![(a, 0), (b, 100)]
            } else {
                vec![(a, 0)]
            };
            let all = tool(&state, "hit_log", json!({})).await;
            let total = all["rows"].as_array().map(Vec::len);
            assert_eq!(total, Some(6 * logging.len()), "{ctx}: {all}");
            for (id, base) in logging {
                let log = tool(&state, "hit_log", json!({ "breakpoint_id": id })).await;
                let rows = log["rows"].as_array().expect("rows");
                assert_eq!(rows.len(), 6, "{ctx}: {log}");
                for (row, n) in rows.iter().zip(1u64..) {
                    assert_eq!(row["old_hex"], wide_field(base, n - 1), "{ctx}: {row}");
                    assert_eq!(row["new_hex"], wide_field(base, n), "{ctx}: {row}");
                }
            }
        }
    }
}

/// A `step` off a breakpoint on the store that hits both watchpoints and lands on the
/// armed `ret` site (#602 with #596): one watchpoint stop on the lower id, the other
/// watch and the `ret` breakpoint in `also_hit`, every id counting once per pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_off_onto_a_breakpoint_over_two_watchpoints_is_one_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        let name = format!("debug-wide-step-{mode}");
        let (state, store16, (a, b)) = wide_store_watched(&name, mode, json!({}), json!({})).await;
        let entry = set_breakpoint_id(&state, json!({ "addr": store16 })).await;
        let ret = json!({ "addr": store16 + MOVAPS_LEN });
        let ret = set_breakpoint_id(&state, ret).await;
        for n in 1..=6u64 {
            let stop = cont(&state).await;
            assert_eq!(
                stop["stop_reason"]["breakpoint_id"], entry,
                "{mode}: {stop}"
            );
            let step = tool(&state, "step", json!({})).await;
            let r = &step["stop_reason"];
            assert_eq!(r["kind"], "watchpoint", "{mode}: {step}");
            assert_eq!(r["breakpoint_id"], a, "{mode}: {step}");
            assert_eq!(r["also_hit"], json!([b, ret]), "{mode}: {step}");
            assert_wide_detail(&r["watch"], (a, 0), n, store16, mode);
            let all = r["watches"].as_array().expect("watches");
            assert_eq!(all.len(), 2, "{mode}: {step}");
            assert_wide_detail(&all[1], (b, 100), n, store16, mode);
            let regs = tool(&state, "get_regs", json!({})).await;
            let rip = regs["regs"]["rip"].as_u64();
            assert_eq!(rip, Some(store16 + MOVAPS_LEN), "{mode}: {regs}");
            assert_eq!(hits_of(&state, (a, b)).await, (n, n), "{mode}");
            assert_eq!(hits_of(&state, (entry, ret)).await, (n, n), "{mode}");
        }
        let rest = wide_stops_to_exit(&state, (a, b), 0).await;
        assert!(rest.is_empty(), "{mode}: {rest:?}");
    }
}

/// Launch the wide-store fixture with `stop_at_exit` `mode`, a `watch_write` on `gh.a`
/// and a hardware execute breakpoint (with `hw_extra`) on the `ret` after the store,
/// in that order or (`hw_first`) the other. Returns state, `store16` and the (watch,
/// hardware) ids.
async fn watch_and_hw_on_ret(
    name: &str,
    mode: &str,
    hw_first: bool,
    hw_extra: Value,
) -> (Arc<Mutex<AppState>>, u64, (u64, u64)) {
    let (state, _root) = pthread_state(name, "wide", WIDE_STORE_FIXTURE).await;
    let launch = json!({ "binary": "wide", "stop_at_exit": mode });
    tool(&state, "launch", launch).await;
    let store16 = symbol_addr(&state, "store16").await;
    let watch = json!({ "addr": "gh", "kind": "watch_write", "len": 8 });
    let mut hw = json!({ "addr": store16 + MOVAPS_LEN, "kind": "hardware" });
    for (k, v) in hw_extra.as_object().into_iter().flatten() {
        hw[k] = v.clone();
    }
    let ids = if hw_first {
        let h = set_breakpoint_id(&state, hw).await;
        (set_breakpoint_id(&state, watch).await, h)
    } else {
        let w = set_breakpoint_id(&state, watch).await;
        (w, set_breakpoint_id(&state, hw).await)
    };
    (state, store16, ids)
}

/// A hardware execute breakpoint on the instruction after a watched store (#607) trips
/// in the watch's own trap (on Intel DR6 names both and the kernel sets RF; on AMD it
/// names only the watch and Petard takes the hit and sets RF, #643): one stop per pass that
/// reports both ids, the lower as `breakpoint_id`, each counting every pass, in either
/// set order and both stop modes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hw_breakpoint_after_a_watched_store_is_one_stop_with_the_watch() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        for hw_first in [false, true] {
            let ctx = format!("{mode} hw_first={hw_first}");
            let name = format!("debug-wide-hw-ret-{mode}-{hw_first}");
            let (state, store16, (w, hw)) =
                watch_and_hw_on_ret(&name, mode, hw_first, json!({})).await;
            let (kind, first, other) = if hw_first {
                ("hardware_breakpoint", hw, w)
            } else {
                ("watchpoint", w, hw)
            };
            let stops = wide_stops_to_exit(&state, (w, hw), 6).await;
            assert_eq!(stops.len(), 6, "{ctx}: {stops:?}");
            for (s, n) in stops.iter().zip(1u64..) {
                let r = &s.reason;
                assert_eq!(r["kind"], kind, "{ctx}: {s:?}");
                assert_eq!(r["breakpoint_id"], first, "{ctx}: {s:?}");
                assert_eq!(r["also_hit"], json!([other]), "{ctx}: {s:?}");
                assert_eq!(r["watches"], Value::Null, "{ctx}: {s:?}");
                assert_eq!(s.rip, store16 + MOVAPS_LEN, "{ctx}: {s:?}");
                assert_eq!(s.hits, (n, n), "{ctx}: {s:?}");
                assert_wide_detail(&r["watch"], (w, 0), n, store16, &ctx);
            }
        }
    }
}

/// The hardware breakpoint after the store with a false condition (#607): every pass
/// still stops on the watch alone, and the breakpoint's hit is counted each time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hw_breakpoint_after_a_watched_store_with_a_false_condition_still_counts() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for hw_first in [false, true] {
        let ctx = format!("hw_first={hw_first}");
        let name = format!("debug-wide-hw-ret-cond-{hw_first}");
        let cond = json!({ "condition": "rdi == 100" });
        let (state, store16, (w, hw)) = watch_and_hw_on_ret(&name, "process", hw_first, cond).await;
        let stops = wide_stops_to_exit(&state, (w, hw), 6).await;
        assert_eq!(stops.len(), 6, "{ctx}: {stops:?}");
        for (s, n) in stops.iter().zip(1u64..) {
            let r = &s.reason;
            assert_eq!(r["kind"], "watchpoint", "{ctx}: {s:?}");
            assert_eq!(r["breakpoint_id"], w, "{ctx}: {s:?}");
            assert_eq!(r["also_hit"], Value::Null, "{ctx}: {s:?}");
            assert_eq!(s.rip, store16 + MOVAPS_LEN, "{ctx}: {s:?}");
            assert_eq!(s.hits, (n, n), "{ctx}: {s:?}");
            assert_wide_detail(&r["watch"], (w, 0), n, store16, &ctx);
        }
    }
}

/// A hardware and a software breakpoint on the `ret` after a watched store (#607): the
/// watch trap takes both hits, so each pass is one stop naming all three ids, and the
/// next resume steps off the `ret` without a second stop or count.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hw_and_sw_breakpoint_after_a_watched_store_count_once_each() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        let name = format!("debug-wide-hwsw-ret-{mode}");
        let (state, store16, (w, hw)) = watch_and_hw_on_ret(&name, mode, false, json!({})).await;
        let sw = json!({ "addr": store16 + MOVAPS_LEN });
        let sw = set_breakpoint_id(&state, sw).await;
        // `hits`: the breakpoints'; the watch's own is in its detail.
        let stops = wide_stops_to_exit(&state, (hw, sw), 6).await;
        assert_eq!(stops.len(), 6, "{mode}: {stops:?}");
        for (s, n) in stops.iter().zip(1u64..) {
            let r = &s.reason;
            assert_eq!(r["kind"], "watchpoint", "{mode}: {s:?}");
            assert_eq!(r["breakpoint_id"], w, "{mode}: {s:?}");
            assert_eq!(r["also_hit"], json!([hw, sw]), "{mode}: {s:?}");
            assert_eq!(s.rip, store16 + MOVAPS_LEN, "{mode}: {s:?}");
            assert_eq!(s.hits, (n, n), "{mode}: {s:?}");
            assert_wide_detail(&r["watch"], (w, 0), n, store16, mode);
        }
    }
}

/// A `step` off a breakpoint on the store onto a hardware breakpoint on the `ret`
/// (#607 with #596 and #598): the single-step trap names the watch alone (DR6.BS and
/// its B<n>, no RF), so the step reports the watchpoint and the hardware breakpoint
/// fires once on the next `continue`; each counts once per pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_off_a_watched_store_onto_a_hw_breakpoint_is_one_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for mode in ["process", "threads"] {
        let name = format!("debug-wide-hw-step-{mode}");
        let (state, store16, (w, hw)) = watch_and_hw_on_ret(&name, mode, false, json!({})).await;
        let entry = set_breakpoint_id(&state, json!({ "addr": store16 })).await;
        for n in 1..=6u64 {
            let stop = cont(&state).await;
            let r = &stop["stop_reason"];
            assert_eq!(r["breakpoint_id"], entry, "{mode} pass {n}: {stop}");
            let step = tool(&state, "step", json!({})).await;
            let r = &step["stop_reason"];
            assert_eq!(r["kind"], "watchpoint", "{mode} pass {n}: {step}");
            assert_eq!(r["breakpoint_id"], w, "{mode} pass {n}: {step}");
            assert_eq!(r["also_hit"], Value::Null, "{mode} pass {n}: {step}");
            assert_wide_detail(&r["watch"], (w, 0), n, store16, mode);
            assert_eq!(
                hits_of(&state, (w, hw)).await,
                (n, n - 1),
                "{mode} pass {n}"
            );
            let stop = cont(&state).await;
            let r = &stop["stop_reason"];
            assert_eq!(r["kind"], "hardware_breakpoint", "{mode} pass {n}: {stop}");
            assert_eq!(r["breakpoint_id"], hw, "{mode} pass {n}: {stop}");
            assert_eq!(hits_of(&state, (w, hw)).await, (n, n), "{mode} pass {n}");
        }
        let rest = wide_stops_to_exit(&state, (w, hw), 0).await;
        assert!(rest.is_empty(), "{mode}: {rest:?}");
    }
}

/// A logging hardware breakpoint on the `ret` after a watched store (#607) logs its own
/// hits: at `store16+0x7`, without the watch's bytes or a `watch_changes` entry. The
/// watch's rows (when it logs too) keep the store's pc and their own bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hw_breakpoint_after_a_watched_store_logs_its_own_rows() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for watch_logs in [false, true] {
        let ctx = format!("watch_logs={watch_logs}");
        let log = json!({ "action": "log" });
        let (state, store16, (w, hw)) = watch_and_hw_on_ret(
            &format!("debug-wide-hw-log-{watch_logs}"),
            "process",
            false,
            log.clone(),
        )
        .await;
        if watch_logs {
            tool(&state, "remove_breakpoint", json!({ "id": w })).await;
        }
        let w = if watch_logs {
            let watch = json!({ "addr": "gh", "kind": "watch_write", "len": 8, "action": "log" });
            set_breakpoint_id(&state, watch).await
        } else {
            w
        };
        let stops = wide_stops_to_exit(&state, (w, hw), 6).await;
        assert_eq!(
            stops.len(),
            if watch_logs { 0 } else { 6 },
            "{ctx}: {stops:?}"
        );
        for (s, n) in stops.iter().zip(1u64..) {
            let r = &s.reason;
            assert_eq!(r["kind"], "watchpoint", "{ctx}: {s:?}");
            assert_eq!(r["breakpoint_id"], w, "{ctx}: {s:?}");
            assert_eq!(r["also_hit"], Value::Null, "{ctx}: {s:?}");
            assert_eq!(r["logged"]["logged_hits"], 1, "{ctx}: {s:?}");
            assert_wide_detail(&r["watch"], (w, 0), n, store16, &ctx);
        }
        let rows = tool(&state, "hit_log", json!({ "breakpoint_id": hw })).await;
        let rows = rows["rows"].as_array().expect("rows").clone();
        assert_eq!(rows.len(), 6, "{ctx}: {rows:?}");
        for row in &rows {
            assert!(text(&row["at"]).starts_with("store16+0x7"), "{ctx}: {row}");
            assert_eq!(row["old_hex"], Value::Null, "{ctx}: {row}");
            assert_eq!(row["new_hex"], Value::Null, "{ctx}: {row}");
        }
        let summary = tool(&state, "hit_summary", json!({})).await;
        let changes = summary["watch_changes"].as_array().expect("watch_changes");
        let ids: Vec<&Value> = changes.iter().map(|c| &c["breakpoint_id"]).collect();
        assert!(ids.iter().all(|id| **id == w), "{ctx}: {summary}");
        assert_eq!(
            changes.len(),
            if watch_logs { 6 } else { 0 },
            "{ctx}: {summary}"
        );
        if watch_logs {
            let log = tool(&state, "hit_log", json!({ "breakpoint_id": w })).await;
            let rows = log["rows"].as_array().expect("rows");
            assert_eq!(rows.len(), 6, "{ctx}: {log}");
            for (row, n) in rows.iter().zip(1u64..) {
                assert!(text(&row["at"]).starts_with("store16+0x6"), "{ctx}: {row}");
                assert_eq!(row["old_hex"], wide_field(0, n - 1), "{ctx}: {row}");
                assert_eq!(row["new_hex"], wide_field(0, n), "{ctx}: {row}");
            }
        }
    }
}

// #618: `signal_events` on the IR process node keeps the last 64 events, as
// `forced_returns` does, however often the agent changes the policy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_events_keep_the_last_64() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, pid) = signal_policy_target("debug-sigpol-cap", "usr1").await;
    for i in 0..70 {
        tool(
            &state,
            "signal_policy",
            json!({ "signals": ["SIGUSR1"], "stop": i % 2 == 0 }),
        )
        .await;
    }
    let (events, _) = process_signal_props(&state, pid).await;
    let events = events.as_array().expect("signal_events");
    assert_eq!(events.len(), 64, "{events:?}");
    // The oldest six went: the last kept is the 70th change (i = 69, stop=false), the
    // first kept the 7th (i = 6, stop=true).
    assert_eq!(events[63]["stop"], false, "{events:?}");
    assert_eq!(events[0]["stop"], true, "{events:?}");
    tool(&state, "reset", json!({})).await;
}

/// `kill -STOP` from another process: SIGSTOPs from this one are Petard's own. With
/// `tid`, to that thread (`tgkill`).
fn foreign_sigstop(pid: i32, tid: Option<i64>) {
    // SAFETY: the helper only makes a raw syscall and exits.
    let sender = unsafe { libc::fork() };
    assert!(sender >= 0, "fork");
    if sender == 0 {
        let rc = match tid {
            Some(tid) => unsafe { libc::syscall(libc::SYS_tgkill, pid, tid, libc::SIGSTOP) },
            None => unsafe { libc::kill(pid, libc::SIGSTOP) as libc::c_long },
        };
        unsafe { libc::_exit(rc as i32) };
    }
    let mut sent = -1;
    unsafe { libc::waitpid(sender, &mut sent, 0) };
    assert_eq!(sent, 0, "SIGSTOP from the helper");
}

/// Every thread of `pid` untraced and in a job-control stop, within 5 s: a user's
/// SIGSTOP kept by `detach`. Then the user's SIGCONT.
fn stopped_untraced_then_continued(pid: i32) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let rows = thread_rows(pid);
        if !rows.is_empty() && rows.iter().all(|r| r.1 == 'T' && r.2 == 0) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the user's stop was lost: {rows:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    unsafe { libc::kill(pid, libc::SIGCONT) };
}

/// #614: `detach {signal: "suppress"}` at a user's SIGSTOP drops that stop: the process
/// is let go running, not stopped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_suppress_drops_a_users_sigstop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("detach-suppress-sigstop", "mw", MULTI_WORKER_FIXTURE).await;
    let mut target = PipedTarget::spawn(&root, "mw");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    bounded(&state, "attach", json!({ "pid": pid }), pid).await;
    let cont = tokio::spawn({
        let state = state.clone();
        async move { call_tool("continue", json!({ "timeout_ms": 5000 }), &state).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    foreign_sigstop(pid, None);
    let stop = cont.await.unwrap().expect("continue");
    assert_eq!(stop["stop_reason"]["signal"], "SIGSTOP", "{stop}");
    let detached = bounded(&state, "detach", json!({ "signal": "suppress" }), pid).await;
    assert_eq!(
        detached["signal_action"]["kind"], "signal_suppressed",
        "{detached}"
    );
    assert_eq!(detached["signal_action"]["signal"], "SIGSTOP", "{detached}");
    target.runs_untraced();
}

/// Main waits for a file `usr1-now` in its directory, then raises SIGUSR1 (handled). A
/// worker waits for `go`, then parks in `vfork` until its child reads a byte from
/// stdin, then prints `back`. (While a vfork child shares the memory Petard lifts every
/// int3, so the main thread stops on a signal, not a breakpoint.)
const MERGED_SIGSTOP_FIXTURE: &str = r#"#include <pthread.h>
#include <signal.h>
#include <unistd.h>

volatile int go;

static void on_usr1(int sig) { (void)sig; }

static void *worker(void *arg) {
    char c;
    (void)arg;
    while (!go)
        usleep(1000);
    if (vfork() == 0) {
        if (read(0, &c, 1) != 1) _exit(1);
        _exit(0);
    }
    if (write(1, "back\n", 5) != 5) return 0;
    for (;;)
        usleep(2000);
}

int main(void) {
    pthread_t t;
    signal(SIGUSR1, on_usr1);
    pthread_create(&t, 0, worker, 0);
    if (write(1, "ready\n", 6) != 6) return 1;
    while (access("usr1-now", F_OK) != 0)
        usleep(1000);
    raise(SIGUSR1);
    for (;;)
        usleep(2000);
}
"#;

/// #614: a user's SIGSTOP pending on a thread when Petard sends it its own to stop it
/// with the others: the two merge into one stop, whose siginfo is the user's. It is not
/// taken for Petard's: the next `continue` reports it, and `detach` keeps it.
/// Deterministic: the worker sleeps in `vfork` while both SIGSTOPs are queued.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_users_sigstop_merged_with_petards_is_kept() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("merged-user-sigstop", "ms", MERGED_SIGSTOP_FIXTURE).await;
    let mut target = PipedTarget::spawn(&root, "ms");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    bounded(&state, "attach", json!({ "pid": pid }), pid).await;
    bounded(
        &state,
        "write_memory",
        json!({ "addr": "go", "data": "01000000" }),
        pid,
    )
    .await;
    let cont = tokio::spawn({
        let state = state.clone();
        async move { call_tool("continue", json!({ "timeout_ms": 20000 }), &state).await }
    });
    let worker = worker_in_vfork(pid);
    foreign_sigstop(pid, Some(worker));
    // The main thread's SIGUSR1 stop: Petard then SIGSTOPs the worker too, and waits
    // for its stop.
    std::fs::write(root.join("usr1-now"), b"").unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    target.release();
    let stop = tokio::time::timeout(std::time::Duration::from_secs(20), cont)
        .await
        .expect("continue returned once the vfork child exited")
        .unwrap()
        .expect("continue");
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    assert_eq!(stop["stop_reason"]["tid"], pid, "{stop}");
    let stop = bounded(&state, "continue", json!({ "timeout_ms": 3000 }), pid).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGSTOP", "{stop}");
    assert_eq!(stop["stop_reason"]["tid"], worker, "{stop}");
    bounded(&state, "detach", json!({}), pid).await;
    stopped_untraced_then_continued(pid);
    target.expect_lines(&["back"]);
    target.runs_untraced();
}

/// #614: a user's SIGSTOP pending on a thread when it is attached: the attach's own
/// SIGSTOP merges into it, and the attach stop's siginfo is the user's. The first
/// `continue` reports it without resuming anything, and `detach` keeps it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_users_sigstop_merged_with_the_attach_stop_is_kept() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state(
        "attach-merged-user-sigstop",
        "wvs",
        WORKER_VFORK_STDIN_FIXTURE,
    )
    .await;
    let mut target = PipedTarget::spawn(&root, "wvs");
    let pid = target.pid();
    let worker = worker_in_vfork(pid);
    foreign_sigstop(pid, Some(worker));
    let attach = tokio::spawn({
        let state = state.clone();
        async move { call_tool("attach", json!({ "pid": pid }), &state).await }
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !thread_rows(pid).iter().any(|r| r.0 == worker && r.2 != 0) {
        assert!(std::time::Instant::now() < deadline, "worker never traced");
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    target.release();
    tokio::time::timeout(std::time::Duration::from_secs(20), attach)
        .await
        .expect("attach returned once the vfork child exited")
        .unwrap()
        .expect("attach");
    let stop = bounded(&state, "continue", json!({ "timeout_ms": 3000 }), pid).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGSTOP", "{stop}");
    assert_eq!(stop["stop_reason"]["tid"], worker, "{stop}");
    bounded(&state, "detach", json!({}), pid).await;
    stopped_untraced_then_continued(pid);
    target.expect_lines(&["back"]);
    target.runs_untraced();
}

/// `MERGED_SIGSTOP_FIXTURE` attached, its worker let go (`go`): `(target, pid, worker)`
/// with every thread stopped and the worker not yet in `vfork`.
async fn merged_fixture_attached(
    state: &Arc<Mutex<AppState>>,
    root: &Path,
) -> (PipedTarget, i32, i64) {
    let target = PipedTarget::spawn(root, "ms");
    let pid = target.pid();
    target.expect_lines(&["ready"]);
    bounded(state, "attach", json!({ "pid": pid }), pid).await;
    bounded(
        state,
        "write_memory",
        json!({ "addr": "go", "data": "01000000" }),
        pid,
    )
    .await;
    let worker = thread_rows(pid)
        .into_iter()
        .map(|r| r.0)
        .find(|&t| t != i64::from(pid))
        .expect("worker thread");
    (target, pid, worker)
}

/// #628: a stop that is not a timeout's no longer waits without bound for a thread that
/// cannot take its SIGSTOP. The main thread's SIGUSR1 stop comes while the worker sleeps
/// in `vfork` (`D`, its child waiting on stdin): `continue` returns within the 2 s grace
/// with the worker in `unstopped_tids`, the next `continue {timeout_ms}` within its
/// timeout, and once the vfork child exits the stop is collected and the target runs on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_with_a_thread_in_vfork_returns_in_bounded_time() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("bounded-all-stop", "ms", MERGED_SIGSTOP_FIXTURE).await;
    let (mut target, pid, worker) = merged_fixture_attached(&state, &root).await;
    let started = std::time::Instant::now();
    let cont = tokio::spawn({
        let state = state.clone();
        async move { call_tool("continue", json!({ "timeout_ms": 60000 }), &state).await }
    });
    assert_eq!(worker_in_vfork(pid), worker);
    std::fs::write(root.join("usr1-now"), b"").unwrap();
    let stop = tokio::time::timeout(std::time::Duration::from_secs(20), cont)
        .await
        .expect("continue wedged on the thread in vfork")
        .unwrap()
        .expect("continue");
    let elapsed = started.elapsed();
    let reason = &stop["stop_reason"];
    assert_eq!(reason["signal"], "SIGUSR1", "{stop}");
    assert_eq!(reason["tid"], pid, "{stop}");
    assert_eq!(reason["unstopped_tids"], json!([worker]), "{stop}");
    assert!(
        elapsed < std::time::Duration::from_secs(8),
        "{elapsed:?}: {stop}"
    );
    let summary = reason["thread_summary"].as_array().expect("thread_summary");
    let row = summary
        .iter()
        .find(|t| t["tid"] == worker)
        .expect("worker row");
    assert_eq!(row["state"], "D", "{stop}");
    // Still in `vfork`: the next `continue` collects, within its own timeout.
    let (again, ms) = timed(&state, "continue", json!({ "timeout_ms": 300 })).await;
    assert_eq!(again["stop_reason"]["kind"], "timeout", "{again}");
    assert_eq!(
        again["stop_reason"]["unstopped_tids"],
        json!([worker]),
        "{again}"
    );
    assert!(ms < 3000, "{ms} ms: {again}");
    target.release();
    // Out of `vfork` now: its stop is collected and the target runs again, to the
    // timeout, every thread stopped.
    while thread_rows(pid).iter().any(|r| r.1 == 'D') {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let (done, ms) = timed(&state, "continue", json!({ "timeout_ms": 500 })).await;
    assert_eq!(done["stop_reason"]["kind"], "timeout", "{done}");
    assert!(
        done["stop_reason"].get("unstopped_tids").is_none(),
        "{done}"
    );
    assert!(ms < 3000, "{ms} ms: {done}");
    bounded(&state, "detach", json!({}), pid).await;
    target.expect_lines(&["back"]);
    target.runs_untraced();
}

/// #628 (item 4 of #614's follow-ups): the merged-SIGSTOP hold of `absorb_bystander`.
/// The worker's `PTRACE_O_TRACEVFORKDONE` is cleared, as for a thread still under other
/// options, so it leaves `vfork` with no event stop and its first report is the SIGSTOP
/// stop itself, collected while the main thread's SIGUSR1 stop is taken: the user's
/// SIGSTOP, pending first, that Petard's merged into. Held, reported by the next
/// `continue`, and kept by `detach`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merged_sigstop_collected_beside_another_stop_is_kept() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) =
        pthread_state("merged-sigstop-bystander", "ms", MERGED_SIGSTOP_FIXTURE).await;
    let (mut target, pid, worker) = merged_fixture_attached(&state, &root).await;
    let options = nix::sys::ptrace::Options::PTRACE_O_TRACEEXEC
        | nix::sys::ptrace::Options::PTRACE_O_EXITKILL
        | nix::sys::ptrace::Options::PTRACE_O_TRACESYSGOOD
        | nix::sys::ptrace::Options::PTRACE_O_TRACECLONE
        | nix::sys::ptrace::Options::PTRACE_O_TRACEFORK
        | nix::sys::ptrace::Options::PTRACE_O_TRACEVFORK
        | nix::sys::ptrace::Options::PTRACE_O_TRACEEXIT;
    let w = nix::unistd::Pid::from_raw(worker as i32);
    crate::tracer::run(move || nix::sys::ptrace::setoptions(w, options))
        .await
        .unwrap()
        .expect("PTRACE_SETOPTIONS on the worker");
    let cont = tokio::spawn({
        let state = state.clone();
        async move { call_tool("continue", json!({ "timeout_ms": 20000 }), &state).await }
    });
    assert_eq!(worker_in_vfork(pid), worker);
    foreign_sigstop(pid, Some(worker));
    std::fs::write(root.join("usr1-now"), b"").unwrap();
    // Within the all-stop grace: Petard's SIGSTOP is queued behind the user's by then.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    target.release();
    let stop = tokio::time::timeout(std::time::Duration::from_secs(20), cont)
        .await
        .expect("continue returned")
        .unwrap()
        .expect("continue");
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    assert!(
        stop["stop_reason"].get("unstopped_tids").is_none(),
        "the worker's stop was collected: {stop}"
    );
    let stop = bounded(&state, "continue", json!({ "timeout_ms": 3000 }), pid).await;
    assert_eq!(stop["stop_reason"]["signal"], "SIGSTOP", "{stop}");
    assert_eq!(stop["stop_reason"]["tid"], worker, "{stop}");
    assert_ne!(
        stop["stop_reason"]["siginfo"]["sender_pid"].as_i64(),
        Some(std::process::id() as i64),
        "someone else's: {stop}"
    );
    bounded(&state, "detach", json!({}), pid).await;
    stopped_untraced_then_continued(pid);
    target.expect_lines(&["back"]);
    target.runs_untraced();
}

/// #628: the merged-SIGSTOP hold of `single_step_task`. The worker reports `VFORK_DONE`
/// with the user's SIGSTOP and Petard's merged and still queued; a `step` of the worker
/// takes it: the step ends there, reported as the user's SIGSTOP, and `detach` keeps it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merged_sigstop_taken_by_a_step_is_reported_and_kept() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("merged-sigstop-step", "ms", MERGED_SIGSTOP_FIXTURE).await;
    let (mut target, pid, worker) = merged_fixture_attached(&state, &root).await;
    let cont = tokio::spawn({
        let state = state.clone();
        async move { call_tool("continue", json!({ "timeout_ms": 20000 }), &state).await }
    });
    assert_eq!(worker_in_vfork(pid), worker);
    foreign_sigstop(pid, Some(worker));
    std::fs::write(root.join("usr1-now"), b"").unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    target.release();
    let stop = tokio::time::timeout(std::time::Duration::from_secs(20), cont)
        .await
        .expect("continue returned")
        .unwrap()
        .expect("continue");
    assert_eq!(stop["stop_reason"]["signal"], "SIGUSR1", "{stop}");
    bounded(&state, "select_thread", json!({ "tid": worker }), pid).await;
    // A step from the `VFORK_DONE` stop first ends with its trap at the syscall's
    // return, before any signal is taken; the next one takes the SIGSTOP.
    let mut step = bounded(&state, "step", json!({}), pid).await;
    if step["stop_reason"]["signal"] == "SIGTRAP" {
        step = bounded(&state, "step", json!({}), pid).await;
    }
    assert_eq!(step["stop_reason"]["kind"], "signal", "{step}");
    assert_eq!(step["stop_reason"]["signal"], "SIGSTOP", "{step}");
    assert_eq!(step["stop_reason"]["tid"], worker, "{step}");
    assert_ne!(
        step["stop_reason"]["siginfo"]["sender_pid"].as_i64(),
        Some(std::process::id() as i64),
        "someone else's: {step}"
    );
    bounded(&state, "detach", json!({}), pid).await;
    stopped_untraced_then_continued(pid);
    target.expect_lines(&["back"]);
    target.runs_untraced();
}

/// #628: the merged-SIGSTOP hold of a step-off. The thread sits on a breakpoint with the
/// user's SIGSTOP queued and Petard's merged behind it (`queue_own_sigstop_for_test`: the
/// SIGSTOP `stop_other_tasks` leaves queued when the thread traps as it is sent). The
/// step-off takes it: reported once as the user's, the instruction still runs (the hit
/// is not reported again), and no second SIGSTOP stop follows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merged_sigstop_taken_by_a_step_off_is_reported_once() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("merged-sigstop-step-off", "t622", STEP_OFF_622_FIXTURE).await;
    let pid = tool(&state, "launch", json!({ "binary": "t622" })).await["pid"]
        .as_i64()
        .unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "bump" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    foreign_sigstop(pid as i32, Some(pid));
    state
        .lock()
        .await
        .session
        .queue_own_sigstop_for_test(pid as i32);
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "signal", "{stop}");
    assert_eq!(stop["stop_reason"]["signal"], "SIGSTOP", "{stop}");
    assert_ne!(
        stop["stop_reason"]["siginfo"]["sender_pid"].as_i64(),
        Some(std::process::id() as i64),
        "someone else's: {stop}"
    );
    let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
    assert_ne!(rip, bp["addr"].as_u64(), "the step-off finished: {stop}");
    let mut reported = 1u64;
    let mut stop = cont(&state).await;
    while stop["stop_reason"]["kind"] == "breakpoint" {
        let hits = read_u64_at(&state, "hits").await;
        assert_eq!(hits, reported, "report {reported} repeats a hit: {stop}");
        reported += 1;
        stop = cont(&state).await;
    }
    assert_eq!(reported, 3, "{stop}");
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
}

/// #636. `thr`: a spinner thread (`tick`) and a thread making five `getpid` calls through
/// `do_getpid`, whose `syscall` is at `do_getpid+5` and `ret` at `do_getpid+7`. `calls
/// [us]`: 40 `do_getpid` calls. `tick [us]`: 20 `tick` calls. `read`: one blocking
/// `read` that only a signal ends (no SA_RESTART). Anything else: one `do_getpid` call.
/// `us`: an ITIMER_REAL storm of that period while the calls run. The handlers record
/// each real-time signal's number, `si_value` and `si_code`, and a SIGSEGV / SIGBUS's
/// `si_code` and sender.
const SIGNALS_636_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <pthread.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/time.h>
#include <unistd.h>
volatile unsigned long calls, ticks, c_alrm, c_segv, segv_code, segv_pid, n_rt;
volatile unsigned long last_ret, read_ret, thr_calls, stop_spin;
volatile unsigned long rt_sig[16], rt_val[16], rt_code[16];
long do_getpid(void);
long do_read(int fd, void *buf, long n);
__asm__(".text\n.globl do_getpid\n.type do_getpid,@function\ndo_getpid:\n mov $39, %eax\n syscall\n ret\n.size do_getpid,.-do_getpid\n");
__asm__(".text\n.globl do_read\n.type do_read,@function\ndo_read:\n xor %eax, %eax\n syscall\n ret\n.size do_read,.-do_read\n");
__attribute__((noinline)) void tick(void) { ticks++; }
static void on_sig(int sig, siginfo_t *si, void *uc) {
    (void)uc;
    if (sig == SIGALRM) {
        c_alrm++;
    } else if (sig == SIGSEGV || sig == SIGBUS) {
        c_segv++;
        segv_code = (unsigned long)(long)si->si_code;
        segv_pid = (unsigned long)si->si_pid;
    } else if (sig >= SIGRTMIN) {
        unsigned long i = n_rt++;
        if (i < 16) {
            rt_sig[i] = (unsigned long)sig;
            rt_val[i] = (unsigned long)si->si_value.sival_int;
            rt_code[i] = (unsigned long)(long)si->si_code;
        }
    }
}
static void timer_us(long us) {
    struct itimerval it = {{0, us}, {0, us}};
    setitimer(ITIMER_REAL, &it, NULL);
}
static void *spinner(void *arg) {
    (void)arg;
    while (!stop_spin) tick();
    return NULL;
}
static void *sys_thread(void *arg) {
    (void)arg;
    for (int i = 0; i < 5; i++) {
        last_ret = (unsigned long)do_getpid();
        thr_calls++;
    }
    return NULL;
}
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "one";
    long us = argc > 2 ? atol(argv[2]) : 0;
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_sig;
    sa.sa_flags = SA_SIGINFO | (strcmp(mode, "read") ? SA_RESTART : 0);
    int sigs[] = {SIGALRM, SIGSEGV, SIGBUS, SIGRTMIN, SIGRTMIN + 1, SIGRTMIN + 2};
    for (int i = 0; i < 6; i++) sigaction(sigs[i], &sa, NULL);
    if (!strcmp(mode, "thr")) {
        pthread_t a, b;
        pthread_create(&a, NULL, spinner, NULL);
        pthread_create(&b, NULL, sys_thread, NULL);
        pthread_join(b, NULL);
        stop_spin = 1;
        pthread_join(a, NULL);
        return 0;
    }
    if (us) timer_us(us);
    if (!strcmp(mode, "calls")) {
        for (int i = 0; i < 40; i++) {
            last_ret = (unsigned long)do_getpid();
            calls++;
        }
    } else if (!strcmp(mode, "tick")) {
        for (int i = 0; i < 20; i++) {
            tick();
            calls++;
        }
    } else if (!strcmp(mode, "read")) {
        int p[2];
        char c;
        if (pipe(p)) return 9;
        read_ret = (unsigned long)do_read(p[0], &c, 1);
    } else {
        last_ret = (unsigned long)do_getpid();
        calls++;
    }
    timer_us(0);
    return 0;
}
"#;

/// Queue real-time (or any) signal `sig` with `si_value` `value` to process `pid`, as
/// `sigqueue(3)` does: `SI_QUEUE` from this process.
fn sigqueue_636(pid: i64, sig: i32, value: u64) {
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let info = crate::siginfo::SigInfo::queued(sig, std::process::id() as i32, uid, value).raw();
    // SAFETY: plain integers and a valid siginfo_t that outlives the call.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_rt_sigqueueinfo,
            pid,
            sig,
            &info as *const libc::siginfo_t,
        )
    };
    assert_eq!(rc, 0, "rt_sigqueueinfo {sig}");
}

/// `n` consecutive u64s of the array `name` in the target.
async fn read_u64s_636(state: &Arc<Mutex<AppState>>, name: &str, n: usize) -> Vec<u64> {
    let read = tool(state, "read_memory", json!({ "addr": name, "len": 8 * n })).await;
    hex::decode(text(&read["data_hex"]))
        .unwrap()
        .chunks(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
        .collect()
}

/// One stop of `stops_to_exit_636`: kind, signal, `siginfo.value`, `siginfo.code_name`.
type Stop636 = (String, String, Option<u64>, String);

/// From `first`, `continue` until the target is `exiting` (at most `max` stops). Returns
/// every stop and the last one.
async fn stops_to_exit_636(
    state: &Arc<Mutex<AppState>>,
    first: Value,
    max: usize,
) -> (Vec<Stop636>, Value) {
    let mut seen = Vec::new();
    let mut stop = first;
    for _ in 0..max {
        let r = &stop["stop_reason"];
        let kind = text(&r["kind"]).to_string();
        seen.push((
            kind.clone(),
            text(&r["signal"]).to_string(),
            r["siginfo"]["value"].as_u64(),
            text(&r["siginfo"]["code_name"]).to_string(),
        ));
        if matches!(kind.as_str(), "exiting" | "exited" | "signaled") {
            break;
        }
        stop = cont(state).await;
    }
    (seen, stop)
}

/// The real-time signal `SIGRTMIN + n` by name, as Petard reports it.
fn rt_name_636(n: i32) -> String {
    if n == 0 {
        "SIGRTMIN".to_string()
    } else {
        format!("SIGRTMIN+{n}")
    }
}

// #636 (1): thread B stops on a `syscall` breakpoint, and `step` on thread A steps B off
// only up to its syscall-entry stop. B is shown as it is: about to make `getpid`, with
// its number and arguments, not yet executed; not as a call that returned -ENOSYS. A
// write to rax there is flagged (the call overwrites it), and a step of B runs the call.
// A SIGSTOP someone else sends, held at the same kind of stop, is reported with the call
// it is at.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_thread_left_at_syscall_entry_shows_the_call_not_yet_made() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-636-entry", "t636", SIGNALS_636_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "t636", "args": ["thr"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "do_getpid+5" })).await;
    let at = bp["addr"].as_u64().unwrap();
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let b = hit["stop_reason"]["tid"].as_i64().unwrap();
    let threads = tool(&state, "list_threads", json!({})).await;
    let a = threads["threads"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["tid"].as_i64())
        .find(|&t| t != b && t != pid)
        .expect("spinner thread");
    tool(&state, "select_thread", json!({ "tid": a })).await;
    let step = within(
        &state,
        std::time::Duration::from_secs(20),
        tool(&state, "step", json!({})),
    )
    .await
    .expect("step returned");
    assert_eq!(step["stop_reason"]["kind"], "step", "{step}");
    assert_eq!(step["stop_reason"]["tid"], a, "{step}");
    assert!(step["stop_reason"].get("syscall_entry").is_none(), "{step}");

    tool(&state, "select_thread", json!({ "tid": b })).await;
    let regs = tool(&state, "get_regs", json!({})).await;
    let entry = &regs["syscall_entry"];
    assert_eq!(entry["name"], "getpid", "{regs}");
    assert_eq!(entry["nr"], 39, "{regs}");
    assert_eq!(entry["abi"], "x86_64", "{regs}");
    assert_eq!(entry["at_entry"], true, "{regs}");
    assert_eq!(entry["executed"], false, "{regs}");
    assert_eq!(regs["regs"]["rip"].as_u64(), Some(at + 2), "{regs}");
    assert_eq!(regs["regs"]["orig_rax"], 39, "{regs}");
    let threads = tool(&state, "list_threads", json!({})).await;
    let row = |tid: i64| {
        threads["threads"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["tid"] == tid)
            .cloned()
            .unwrap_or_else(|| panic!("{tid} in {threads}"))
    };
    let sc = row(b)["syscall"].clone();
    assert_eq!(sc["name"], "getpid", "{threads}");
    assert_eq!(sc["at_entry"], true, "{threads}");
    assert_eq!(sc["executed"], false, "{threads}");
    assert!(sc.get("interrupted").is_none(), "{threads}");
    assert_ne!(row(a)["syscall"]["at_entry"], true, "{threads}");

    // rax is no result yet: a write to it is flagged, and the call overwrites it.
    let w = tool(&state, "set_regs", json!({ "regs": { "rax": 1234 } })).await;
    assert!(text(&w["note"]).contains("syscall-entry"), "{w}");
    let step = within(
        &state,
        std::time::Duration::from_secs(20),
        tool(&state, "step", json!({})),
    )
    .await
    .expect("step returned");
    assert_eq!(step["stop_reason"]["kind"], "step", "{step}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rax"].as_i64(), Some(pid), "{regs}");
    assert_eq!(regs["regs"]["rip"].as_u64(), Some(at + 2), "{regs}");
    assert!(regs.get("syscall_entry").is_none(), "{regs}");

    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(read_u64_at(&state, "thr_calls").await, 5);
    assert_eq!(read_u64_at(&state, "last_ret").await, pid as u64);

    // A SIGSTOP from another process, pending at a `syscall` breakpoint: the step-off
    // holds it and enters the call, and the stop is reported at that entry.
    let (state, _root) = pthread_state("debug-636-entry-stop", "t636", SIGNALS_636_FIXTURE).await;
    let pid = tool(&state, "launch", json!({ "binary": "t636" })).await["pid"]
        .as_i64()
        .unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "do_getpid+5" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    foreign_sigstop(pid as i32, None);
    let stop = cont(&state).await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["signal"], "SIGSTOP", "{stop}");
    assert_eq!(reason["syscall_entry"]["name"], "getpid", "{stop}");
    assert_eq!(reason["syscall_entry"]["executed"], false, "{stop}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(read_u64_at(&state, "calls").await, 1);
    assert_eq!(read_u64_at(&state, "last_ret").await, pid as u64);
}

// #636 (2): `step` from a `syscall` breakpoint runs the call and is reported as a step
// (`kind: "step"`), rip past the `syscall` and rax the call's result. With a second
// breakpoint on the `ret` right after it, the step lands there: that hit is the step's
// stop, and the next `continue` does not report it again. 40 calls, quiet and under a
// 50 µs timer storm.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_from_a_syscall_breakpoint_is_a_step_and_takes_the_next_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-636-step", "t636", SIGNALS_636_FIXTURE).await;
    let pid = tool(&state, "launch", json!({ "binary": "t636" })).await["pid"]
        .as_i64()
        .unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "do_getpid+5" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let step = tool(&state, "step", json!({})).await;
    assert_eq!(step["stop_reason"]["kind"], "step", "{step}");
    assert_eq!(step["stop_reason"]["signal"], "SIGTRAP", "{step}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(
        regs["regs"]["rip"].as_u64(),
        bp["addr"].as_u64().map(|a| a + 2)
    );
    assert_eq!(regs["regs"]["rax"].as_i64(), Some(pid), "{regs}");
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");

    for us in ["0", "50"] {
        let name = format!("debug-636-step-adj-{us}");
        let (state, _root) = pthread_state(&name, "t636", SIGNALS_636_FIXTURE).await;
        tool(
            &state,
            "launch",
            json!({ "binary": "t636", "args": ["calls", us] }),
        )
        .await;
        let a = tool(&state, "set_breakpoint", json!({ "addr": "do_getpid+5" })).await;
        let b = tool(&state, "set_breakpoint", json!({ "addr": "do_getpid+7" })).await;
        let (mut hits_a, mut landed_b) = (0u64, 0u64);
        let mut stop = cont(&state).await;
        for _ in 0..200 {
            let r = &stop["stop_reason"];
            if r["kind"] == "exiting" {
                break;
            }
            let calls = read_u64_at(&state, "calls").await;
            assert_eq!(r["kind"], "breakpoint", "us={us} call {calls}: {stop}");
            assert_eq!(
                r["breakpoint_id"], a["id"],
                "us={us} call {calls}: b repeated: {stop}"
            );
            assert_eq!(calls, hits_a, "us={us}: a repeated: {stop}");
            hits_a += 1;
            let step = within(
                &state,
                std::time::Duration::from_secs(20),
                tool(&state, "step", json!({})),
            )
            .await
            .expect("step returned");
            let s = &step["stop_reason"];
            assert_eq!(s["kind"], "breakpoint", "us={us}: {step}");
            assert_eq!(s["breakpoint_id"], b["id"], "us={us}: {step}");
            let rip = tool(&state, "get_regs", json!({})).await["regs"]["rip"].as_u64();
            assert_eq!(rip, b["addr"].as_u64(), "us={us}: {step}");
            landed_b += 1;
            stop = cont(&state).await;
        }
        assert_eq!(stop["stop_reason"]["kind"], "exiting", "us={us}: {stop}");
        assert_eq!((hits_a, landed_b), (40, 40), "us={us}");
        assert_eq!(read_u64_at(&state, "calls").await, 40);
    }
}

// #636 (3): real-time signals queued with values (`sigqueue`) while the target sits on a
// `syscall` breakpoint (a blocking `read` no signal restarts). `waitpid` used to fail
// with EINVAL on their stops. Each is reported once (`SIGRTMIN`, `SIGRTMIN+1`, with its
// `si_value` and SI_QUEUE) and delivered once with its value; the first interrupts the
// `read` (EINTR), and the hit is not reported again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rt_signals_with_values_at_a_syscall_breakpoint_are_delivered_once() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-636-rt-sys", "t636", SIGNALS_636_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "t636", "args": ["read"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "do_read+2" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let rt = libc::SIGRTMIN();
    sigqueue_636(pid, rt, 0x1111);
    sigqueue_636(pid, rt, 0x2222);
    sigqueue_636(pid, rt + 1, 0x3333);
    let first = cont(&state).await;
    let (seen, stop) = stops_to_exit_636(&state, first, 20).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{seen:?}");
    // Each send once, with its value; one number's sends first in, first out (the
    // handler of SIGRTMIN blocks it, so SIGRTMIN+1 may come between its two).
    let reported: Vec<(String, u64)> = seen
        .iter()
        .filter(|s| s.0 == "signal")
        .map(|s| {
            assert_eq!(s.3, "SI_QUEUE", "{seen:?}");
            (s.1.clone(), s.2.expect("value"))
        })
        .collect();
    let of = |n: i32| -> Vec<u64> {
        reported
            .iter()
            .filter(|r| r.0 == rt_name_636(n))
            .map(|r| r.1)
            .collect()
    };
    assert_eq!(reported.len(), 3, "{seen:?}");
    assert_eq!(of(0), [0x1111, 0x2222], "{seen:?}");
    assert_eq!(of(1), [0x3333], "{seen:?}");
    assert!(seen.iter().all(|s| s.0 != "breakpoint"), "{seen:?}");
    assert_eq!(read_u64_at(&state, "n_rt").await, 3, "{seen:?}");
    let mut vals = read_u64s_636(&state, "rt_val", 3).await;
    vals.sort_unstable();
    assert_eq!(vals, [0x1111, 0x2222, 0x3333]);
    let codes = read_u64s_636(&state, "rt_code", 3).await;
    assert!(
        codes.iter().all(|&c| c as i64 == libc::SI_QUEUE as i64),
        "{codes:x?}"
    );
    assert_eq!(read_u64_at(&state, "read_ret").await, EINTR_RET);
}

// #636 (3): the same at an ordinary breakpoint (`tick`), quiet and with a 50 µs timer
// storm pending at every step-off. Three values are queued at the first hit and three
// more at the tenth: each is reported once and delivered once with its value, and each
// of the 20 calls hits the breakpoint once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rt_signals_with_values_at_a_breakpoint_and_its_step_off_are_delivered_once() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let rt = libc::SIGRTMIN();
    for us in ["0", "50"] {
        let name = format!("debug-636-rt-bp-{us}");
        let (state, _root) = pthread_state(&name, "t636", SIGNALS_636_FIXTURE).await;
        let pid = tool(
            &state,
            "launch",
            json!({ "binary": "t636", "args": ["tick", us] }),
        )
        .await["pid"]
            .as_i64()
            .unwrap();
        tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
        let mut stop = cont(&state).await;
        let (mut hits, mut reported) = (0u64, Vec::new());
        for _ in 0..200 {
            let r = &stop["stop_reason"];
            match text(&r["kind"]) {
                "exiting" => break,
                "breakpoint" => {
                    let calls = read_u64_at(&state, "calls").await;
                    assert_eq!(calls, hits, "us={us}: hit repeated: {stop}");
                    hits += 1;
                    if hits == 1 || hits == 10 {
                        let base = if hits == 1 { 0x100 } else { 0x200 };
                        sigqueue_636(pid, rt, base + 1);
                        sigqueue_636(pid, rt + 1, base + 2);
                        sigqueue_636(pid, rt + 2, base + 3);
                    }
                }
                "signal" => {
                    let name = text(&r["signal"]);
                    assert!(name.starts_with("SIGRTMIN"), "us={us}: {stop}");
                    assert_eq!(r["siginfo"]["code_name"], "SI_QUEUE", "{stop}");
                    reported.push(r["siginfo"]["value"].as_u64().expect("value"));
                }
                _ => panic!("us={us}: {stop}"),
            }
            stop = cont(&state).await;
        }
        assert_eq!(stop["stop_reason"]["kind"], "exiting", "us={us}: {stop}");
        assert_eq!(hits, 20, "us={us}");
        reported.sort_unstable();
        let want = [0x101, 0x102, 0x103, 0x201, 0x202, 0x203];
        assert_eq!(reported, want, "us={us}");
        assert_eq!(read_u64_at(&state, "n_rt").await, 6, "us={us}");
        let mut vals = read_u64s_636(&state, "rt_val", 6).await;
        vals.sort_unstable();
        assert_eq!(vals, want, "us={us}");
        let codes = read_u64s_636(&state, "rt_code", 6).await;
        assert!(
            codes.iter().all(|&c| c as i64 == libc::SI_QUEUE as i64),
            "{codes:x?}"
        );
    }
}

// #636 (3): `signal_policy` and `send_signal` take real-time signals by name
// (`SIGRTMIN+n`, `rtmin+n`, `SIGRTMAX-n`, `SIG<n>`), and their table lists every signal
// up to SIGRTMAX. A pass-through one is delivered without a stop, a sent one with a
// value is reported with it, and both reach the handler once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_policy_and_send_signal_take_rt_signals() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-636-rt-policy", "t636", SIGNALS_636_FIXTURE).await;
    let pid = tool(&state, "launch", json!({ "binary": "t636" })).await["pid"]
        .as_i64()
        .unwrap();
    let rt = libc::SIGRTMIN();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "do_getpid" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let p = tool(
        &state,
        "signal_policy",
        json!({ "signals": ["rtmin+1"], "stop": false }),
    )
    .await;
    assert_eq!(p["changed"][0]["signal"], rt_name_636(1), "{p}");
    assert_eq!(p["changed"][0]["signo"], rt + 1, "{p}");
    assert_eq!(p["changes"][rt_name_636(1)]["stop"], false, "{p}");
    let table = p["table"].as_array().unwrap();
    assert_eq!(table.len(), 64, "{p}");
    let row = |name: &str| table.iter().find(|r| r["signal"] == name).cloned();
    assert_eq!(row("SIGRTMAX").unwrap()["signo"], 64, "{p}");
    let rtmin = row("SIGRTMIN").unwrap();
    assert_eq!(
        (rtmin["stop"].clone(), rtmin["pass"].clone()),
        (json!(true), json!(true))
    );
    let err = call_tool(
        "signal_policy",
        json!({ "signals": ["SIGRTMIN+99"], "stop": false }),
        &state,
    )
    .await
    .expect_err("out of range");
    assert!(format!("{err:#}").contains("SIGRTMIN+99"), "{err:#}");
    let parsed = tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGRTMAX-1"], "pass": true }),
    )
    .await;
    assert_eq!(parsed["changed"][0]["signo"], 63, "{parsed}");

    let sent = tool(
        &state,
        "send_signal",
        json!({ "signal": "SIGRTMIN", "value": 0x55 }),
    )
    .await;
    assert_eq!(sent["signal"], "SIGRTMIN", "{sent}");
    assert_eq!(sent["signo"], rt, "{sent}");
    let sent = tool(
        &state,
        "send_signal",
        json!({ "signal": rt_name_636(1), "tid": pid, "value": 0x66 }),
    )
    .await;
    assert_eq!(sent["policy"]["stop"], false, "{sent}");
    let sent = tool(
        &state,
        "send_signal",
        json!({ "signal": format!("SIG{}", rt + 2), "tid": pid }),
    )
    .await;
    assert_eq!(sent["signal"], rt_name_636(2), "{sent}");
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let first = cont(&state).await;
    let (seen, stop) = stops_to_exit_636(&state, first, 20).await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{seen:?}");
    let signals: Vec<&Stop636> = seen.iter().filter(|s| s.0 == "signal").collect();
    assert_eq!(signals.len(), 2, "SIGRTMIN+1 passes through: {seen:?}");
    assert!(
        signals
            .iter()
            .any(|s| s.1 == "SIGRTMIN" && s.2 == Some(0x55) && s.3 == "SI_QUEUE"),
        "{seen:?}"
    );
    assert!(
        signals
            .iter()
            .any(|s| s.1 == rt_name_636(2) && s.3 == "SI_TKILL"),
        "{seen:?}"
    );
    assert_eq!(read_u64_at(&state, "n_rt").await, 3, "{seen:?}");
    let sigs = read_u64s_636(&state, "rt_sig", 3).await;
    let vals = read_u64s_636(&state, "rt_val", 3).await;
    let mut got: Vec<(u64, u64)> = sigs.into_iter().zip(vals).collect();
    got.sort_unstable();
    let rt = rt as u64;
    assert_eq!(got[0], (rt, 0x55), "{got:x?}");
    assert_eq!(got[1], (rt + 1, 0x66), "{got:x?}");
    assert_eq!(got[2].0, rt + 2, "{got:x?}");
}

// #636 (4): a SIGSEGV (`tgkill`) or SIGBUS (`kill`) sent while the target sits on a
// `syscall` breakpoint is not the instruction's fault. It is reported once, with the
// siginfo it was sent with, and delivered once; the breakpoint's hit is not reported a
// second time for the same call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sent_fault_at_a_syscall_breakpoint_does_not_repeat_the_hit() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for (sig, via_kill) in [(libc::SIGSEGV, false), (libc::SIGBUS, true)] {
        let name = format!("debug-636-sent-fault-{sig}");
        let (state, _root) = pthread_state(&name, "t636", SIGNALS_636_FIXTURE).await;
        let pid = tool(&state, "launch", json!({ "binary": "t636" })).await["pid"]
            .as_i64()
            .unwrap();
        let bp = tool(&state, "set_breakpoint", json!({ "addr": "do_getpid+5" })).await;
        let hit = cont(&state).await;
        assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
        let rc = if via_kill {
            unsafe { libc::kill(pid as i32, sig) as libc::c_long }
        } else {
            unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, sig) }
        };
        assert_eq!(rc, 0, "send {sig}");
        let first = cont(&state).await;
        let (seen, stop) = stops_to_exit_636(&state, first, 10).await;
        let want = if via_kill { "SI_USER" } else { "SI_TKILL" };
        let name = if via_kill { "SIGBUS" } else { "SIGSEGV" };
        assert_eq!(stop["stop_reason"]["kind"], "exiting", "{seen:?}");
        assert_eq!(seen.len(), 2, "one signal stop, then the exit: {seen:?}");
        assert_eq!(
            (seen[0].0.as_str(), seen[0].1.as_str()),
            ("signal", name),
            "{seen:?}"
        );
        assert_eq!(seen[0].3, want, "{seen:?}");
        assert_eq!(read_u64_at(&state, "c_segv").await, 1, "{seen:?}");
        let code = if via_kill {
            libc::SI_USER
        } else {
            libc::SI_TKILL
        };
        assert_eq!(read_u64_at(&state, "segv_code").await as i64, code as i64);
        assert_eq!(
            read_u64_at(&state, "segv_pid").await,
            u64::from(std::process::id())
        );
        assert_eq!(read_u64_at(&state, "calls").await, 1);
        assert_eq!(read_u64_at(&state, "last_ret").await, pid as u64);
        let hits = state
            .lock()
            .await
            .session
            .hit_count(bp["id"].as_u64().unwrap());
        assert_eq!(hits, Some(1), "{seen:?}");
    }
}

// #636 (review): a pass-through real-time signal (`stop: false, pass: true`) queued at an
// ordinary breakpoint. The step-off takes the first one before the instruction runs and
// delivers it on the next resume, from the step's SIGTRAP stop: it must keep the
// siginfo it was sent with (SI_QUEUE, its value), not read as the tracer's SI_USER with
// value 0. All six reach the handler once, in the order they were queued.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pass_through_rt_signal_taken_by_a_step_off_keeps_its_value() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-636-rt-pass", "t636", SIGNALS_636_FIXTURE).await;
    let pid = tool(
        &state,
        "launch",
        json!({ "binary": "t636", "args": ["tick"] }),
    )
    .await["pid"]
        .as_i64()
        .unwrap();
    let rt = libc::SIGRTMIN();
    tool(
        &state,
        "signal_policy",
        json!({ "signals": ["SIGRTMIN"], "stop": false, "pass": true }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "tick" })).await;
    let mut stop = cont(&state).await;
    let mut hits = 0u64;
    for _ in 0..40 {
        match text(&stop["stop_reason"]["kind"]) {
            "exiting" => break,
            "breakpoint" => {
                assert_eq!(read_u64_at(&state, "calls").await, hits, "{stop}");
                hits += 1;
                if hits == 1 {
                    for v in 1..=6 {
                        sigqueue_636(pid, rt, v);
                    }
                }
            }
            _ => panic!("{stop}"),
        }
        stop = cont(&state).await;
    }
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    assert_eq!(hits, 20);
    assert_eq!(read_u64_at(&state, "n_rt").await, 6);
    let vals = read_u64s_636(&state, "rt_val", 6).await;
    assert_eq!(vals, [1, 2, 3, 4, 5, 6]);
    let codes = read_u64s_636(&state, "rt_code", 6).await;
    assert!(
        codes.iter().all(|&c| c as i64 == libc::SI_QUEUE as i64),
        "{codes:x?}"
    );
}
