// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Symbols, demangling, reverse lookups, perf maps and disassembly.

use super::*;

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
