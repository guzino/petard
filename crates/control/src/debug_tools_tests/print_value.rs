// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `print_value` (#445) and the values `frame_locals` and `type_layout` render with it.

use super::*;

const PV_FIXTURE: &str = r#"#include <stdlib.h>
#include <string.h>

enum color { RED, GREEN, BLUE };
enum flags { FLAG_A = 1, FLAG_B = 2, FLAG_C = 8 };
struct node { int key; struct node *next; };
struct inner { short x; short y; };
struct bits { unsigned a : 3; int b : 5; unsigned c : 1; };
union pun { int i; float f; };
struct packet { int len; char data[]; };
typedef int (*handler_t)(int);

struct obj {
    int len;
    struct node *next;
    char name[16];
    const char *s;
    enum color color;
    enum flags flags;
    int arr[40];
    struct inner in;
    struct bits bits;
    union pun pun;
    struct { int anon_x; };
    handler_t fn;
    struct obj *self;
    struct node *bad;
    unsigned char raw[4];
};

int handler(int x) { return x + 1; }

struct node n2 = { 7, 0 };
struct node n1 = { 3, &n2 };
struct node ring_a, ring_b;
struct obj g_obj;
int big[1000000];
struct packet *g_pkt;

int consume(struct obj o) {
    enum color c = o.color;
    const char *p = o.s;
    return o.len + (c == BLUE) + (p != 0); /* STOP */
}

int main(void) {
    g_obj.len = 3;
    g_obj.next = &n1;
    strcpy(g_obj.name, "GET");
    g_obj.s = "hello\tworld";
    g_obj.color = BLUE;
    g_obj.flags = FLAG_A | FLAG_B;
    for (int i = 0; i < 40; i++)
        g_obj.arr[i] = i < 4 ? i : (i < 30 ? 9 : i);
    g_obj.in.x = 1;
    g_obj.in.y = 2;
    g_obj.bits.a = 5;
    g_obj.bits.b = -2;
    g_obj.bits.c = 1;
    g_obj.pun.f = 1.5f;
    g_obj.anon_x = 42;
    g_obj.fn = handler;
    g_obj.self = &g_obj;
    g_obj.bad = (struct node *)0x10;
    g_obj.raw[0] = 1;
    g_obj.raw[1] = 2;
    g_obj.raw[2] = 0xff;
    ring_a.key = 1;
    ring_a.next = &ring_b;
    ring_b.key = 2;
    ring_b.next = &ring_a;
    for (int i = 0; i < 1000000; i++)
        big[i] = i;
    g_pkt = malloc(sizeof *g_pkt + 4);
    g_pkt->len = 4;
    memcpy(g_pkt->data, "abc", 4);
    return consume(g_obj) == 5 ? 0 : 1;
}
"#;

fn has(text: &str, part: &str) {
    assert!(text.contains(part), "missing {part:?} in:\n{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_value_renders_aggregates_strings_enums_within_budget() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-print-value", "pv", PV_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "pv" })).await;
    let line = PV_FIXTURE
        .lines()
        .position(|l| l.contains("/* STOP */"))
        .unwrap()
        + 1;
    stop_at(&state, json!(format!("pv.c:{line}")), false).await;

    // The whole object at the default budget: depth 2 follows `next` once.
    let v = tool(
        &state,
        "print_value",
        json!({ "addr": "&g_obj", "type": "struct obj" }),
    )
    .await;
    let t = text(&v["text"]);
    assert_eq!(v["type"], "struct obj", "{v}");
    assert_eq!(
        v["addr_hex"],
        json!(format!("0x{:x}", symbol_addr(&state, "g_obj").await))
    );
    assert!(v["size"].as_u64().unwrap() > 200, "{v}");
    has(t, "{len = 3, next = 0x");
    has(t, " <n1> -> {key = 3, next = 0x");
    has(t, " <n2>}, name = ");
    has(t, r#"name = "GET", '\000' <repeats 12 times>, s = 0x"#);
    has(
        t,
        r#""hello\tworld", color = BLUE, flags = (FLAG_A | FLAG_B), "#,
    );
    has(
        t,
        "arr = {0, 1, 2, 3, 9 <repeats 26 times>, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39}",
    );
    has(t, "in = {x = 1, y = 2}");
    has(t, "bits = {a = 5, b = -2, c = 1}");
    has(t, "pun = {i = 1069547520, f = 1.5}");
    has(t, "anon_x = 42, fn = 0x");
    has(t, " <handler>, self = 0x");
    has(t, " <g_obj> <cycle>, bad = 0x10 <unreadable>, ");
    has(t, r#"raw = "\001\002\377"}"#);
    // n1's own `next` was not followed: the depth cut is named.
    assert_eq!(v["truncated"], true, "{v}");
    assert_eq!(v["truncated_by"], json!(["depth"]), "{v}");
    assert!(v["bytes_read"].as_u64().unwrap() <= 4096, "{v}");

    // One level more reaches the end of the list: nothing is cut.
    let v = tool(
        &state,
        "print_value",
        json!({ "addr": "g_obj", "type": "struct obj", "depth": 3 }),
    )
    .await;
    has(text(&v["text"]), " <n2> -> {key = 7, next = 0x0}}");
    assert_eq!(v["truncated"], false, "{v}");

    // Depth 0, short strings, few elements: each cut is marked where it happens.
    let v = tool(
        &state,
        "print_value",
        json!({ "addr": "g_obj", "type": "struct obj", "depth": 1, "max_string": 2, "max_elems": 3 }),
    )
    .await;
    let t = text(&v["text"]);
    has(t, r#"name = "GE"..., "#);
    has(t, "arr = {0, 1, 2... (+37)}");
    has(t, "in = {...}");
    assert_eq!(
        v["truncated_by"],
        json!(["depth", "elements", "string"]),
        "{v}"
    );

    // A self-referential ring ends at the first revisit.
    let v = tool(
        &state,
        "print_value",
        json!({ "addr": "ring_a", "type": "struct node", "depth": 8 }),
    )
    .await;
    let t = text(&v["text"]);
    assert!(
        t.starts_with("{key = 1, next = 0x") && t.ends_with(" <ring_a> <cycle>}}"),
        "{v}"
    );
    has(t, " <ring_b> -> {key = 2, next = 0x");

    // 1M elements, type from the variable's DWARF: within max_bytes and the output cap.
    let v = tool(&state, "print_value", json!({ "addr": "big" })).await;
    let t = text(&v["text"]);
    assert_eq!(v["type"], "int[1000000]", "{v}");
    assert_eq!(v["size"], 4_000_000, "{v}");
    assert_eq!(v["bytes_read"], 4096, "{v}");
    assert!(t.starts_with("{0, 1, 2, 3, "), "{v}");
    assert!(t.ends_with(", 15... (+999984)}"), "{v}");
    assert!(t.len() < 200, "{v}");
    assert_eq!(v["truncated_by"], json!(["elements", "max_bytes"]), "{v}");
    let v = tool(
        &state,
        "print_value",
        json!({ "addr": "big", "max_elems": 1000, "max_bytes": 64 }),
    )
    .await;
    assert_eq!(v["bytes_read"], 64, "{v}");
    assert!(
        text(&v["text"]).ends_with(", 15, <max_bytes>... (+999984)}"),
        "{v}"
    );

    // A flexible array member through a pointer.
    let v = tool(
        &state,
        "print_value",
        json!({ "addr": "g_pkt", "type": "struct packet *" }),
    )
    .await;
    let t = text(&v["text"]);
    assert!(t.starts_with("0x"), "{v}");
    has(t, " -> {len = 4, data = <flexible array at 0x");
    has(t, ", length unknown>}");

    // An unmapped address is reported, not an error; an unknown type is.
    let v = tool(
        &state,
        "print_value",
        json!({ "addr": "0x10", "type": "struct node" }),
    )
    .await;
    assert_eq!(v["text"], "<unreadable at 0x10>", "{v}");
    let e = refused(
        &state,
        "print_value",
        json!({ "addr": "g_obj", "type": "struct nope" }),
    )
    .await;
    assert!(e.contains("no type `struct nope`"), "{e}");
    let e = refused(&state, "print_value", json!({ "addr": "0x1000" })).await;
    assert!(e.contains("type required"), "{e}");

    // frame_locals: the struct passed by value, the enum by name, the string as text.
    let fl = tool(&state, "frame_locals", json!({})).await;
    let lines: Vec<&str> = fl["vars"].as_array().unwrap().iter().map(text).collect();
    let find = |name: &str| {
        *lines
            .iter()
            .find(|l| l.contains(&format!(" {name}: ")))
            .unwrap_or_else(|| panic!("no {name} in {fl}"))
    };
    let o = find("o");
    assert!(o.starts_with("param o: struct obj @0x"), "{o}");
    has(o, r#" = {len = 3, next = 0x"#);
    has(o, r#"name = "GET", '\000' <repeats 12 times>"#);
    has(o, "arr = {0, 1, 2, 3... (+36)}");
    has(find("c"), " = BLUE");
    has(find("p"), r#" "hello\tworld""#);
    let detail = tool(
        &state,
        "frame_locals",
        json!({ "names": ["o"], "detail": true }),
    )
    .await;
    assert_eq!(detail["vars"][0]["truncated"], true, "{detail}");

    // type_layout with an instance: enum names and strings for members.
    let tl = tool(
        &state,
        "type_layout",
        json!({ "type": "obj", "addr": "g_obj" }),
    )
    .await;
    let lines: Vec<&str> = tl["members"].as_array().unwrap().iter().map(text).collect();
    let member = |name: &str| {
        *lines
            .iter()
            .find(|l| l.contains(&format!(" {name}: ")))
            .unwrap_or_else(|| panic!("no {name} in {tl}"))
    };
    assert!(member("color").ends_with(" = BLUE"), "{tl}");
    assert!(member("flags").ends_with(" = (FLAG_A | FLAG_B)"), "{tl}");
    has(member("name"), r#" = "GET", '\000' <repeats 12 times>"#);
    has(member("s"), r#" "hello\tworld""#);
    assert!(member("len").ends_with(" = 3"), "{tl}");

    cont_to_exit(&state).await;
}

/// The first type lookup in a binary builds its index (seconds on a large one, #852): on
/// a worker thread with the session unlocked, so other tool calls go on meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_type_index_build_leaves_other_tools_unblocked() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("debug-print-value-slow-index", "pvslow", PV_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "pvslow" })).await;
    let line = PV_FIXTURE
        .lines()
        .position(|l| l.contains("/* STOP */"))
        .unwrap()
        + 1;
    stop_at(&state, json!(format!("pvslow.c:{line}")), false).await;
    // The index is cached (and so built through the hook) only for a file whose stamps
    // tell its bytes apart: one changed over 2 s ago on any filesystem.
    let built_at = std::fs::metadata(root.join("pvslow"))
        .unwrap()
        .modified()
        .unwrap();
    while built_at.elapsed().unwrap_or_default() < std::time::Duration::from_millis(2100) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let bin = root.join("pvslow").canonicalize().unwrap();
    let bin = bin.to_str().unwrap().to_string();
    let built = || {
        crate::symbols::TEST_INDEX_BUILT_ON
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p.ends_with("/pvslow"))
            .map(|(_, thread)| thread.clone())
            .collect::<Vec<_>>()
    };
    assert!(built().is_empty(), "index of {bin} built before the lookup");
    *crate::symbols::TEST_SLOW_INDEX.lock().unwrap() =
        Some(("/pvslow".into(), std::time::Duration::from_secs(4)));

    let pv = tokio::spawn({
        let state = state.clone();
        async move {
            tool(
                &state,
                "print_value",
                json!({ "addr": "&g_obj", "type": "struct obj" }),
            )
            .await
        }
    });
    let waited = std::time::Instant::now();
    while built().is_empty() {
        if pv.is_finished() {
            let v = pv.await.unwrap();
            let seen = crate::symbols::TEST_INDEX_BUILT_ON.lock().unwrap().clone();
            panic!(
                "print_value returned without building the index of {bin}: {v}; built: {seen:?}"
            );
        }
        assert!(
            waited.elapsed().as_secs() < 20,
            "the index build never started"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // Another call while the index builds: answered at once, not after it.
    let t0 = std::time::Instant::now();
    let threads = tool(&state, "list_threads", json!({})).await;
    let took = t0.elapsed();
    let pending = !pv.is_finished();
    *crate::symbols::TEST_SLOW_INDEX.lock().unwrap() = None;
    let v = pv.await.unwrap();
    assert!(
        took < std::time::Duration::from_secs(2) && pending,
        "list_threads took {took:?} behind the index build (print_value pending: {pending}): {threads}"
    );
    has(text(&v["text"]), "{len = 3, next = 0x");
    let threads_built_on = built();
    assert_eq!(threads_built_on.len(), 1, "{threads_built_on:?}");
    assert_ne!(
        threads_built_on[0].as_deref(),
        Some("petard-tracer"),
        "built on the tracer thread"
    );

    cont_to_exit(&state).await;
}

/// A `print_value` the debugger lease refuses starts no index build first (#875): the
/// warm step outside the session lock checks the lease as the call does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_value_refused_by_the_lease_builds_no_index() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("debug-print-value-lease", "pvlease", PV_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "pvlease" })).await;
    let line = PV_FIXTURE
        .lines()
        .position(|l| l.contains("/* STOP */"))
        .unwrap()
        + 1;
    stop_at(&state, json!(format!("pvlease.c:{line}")), false).await;
    // Settled, so a warm step would build and keep the index.
    let built_at = std::fs::metadata(root.join("pvlease"))
        .unwrap()
        .modified()
        .unwrap();
    while built_at.elapsed().unwrap_or_default() < std::time::Duration::from_millis(2100) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let built = || {
        crate::symbols::TEST_INDEX_BUILT_ON
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p.ends_with("/pvlease"))
            .count()
    };
    assert_eq!(built(), 0, "index built before the lookup");
    {
        let app = state.lock().await;
        app.debugger_lease
            .lock()
            .unwrap()
            .acquire("debugger-1", None)
            .unwrap();
    }
    let denied = call_tool(
        "print_value",
        json!({
            "addr": "&g_obj",
            "type": "struct obj",
            "_meta": { "agent_id": "researcher-1" },
        }),
        &state,
    )
    .await
    .unwrap_err();
    assert!(
        format!("{denied:#}").contains("debugger_lease_denied"),
        "{denied:#}"
    );
    assert_eq!(built(), 0, "a refused print_value built the index");
    {
        let app = state.lock().await;
        let mut lease = app.debugger_lease.lock().unwrap();
        lease.release(Some("debugger-1"), true).unwrap();
    }
    let _ = call_tool("reset", json!({}), &state).await;
}

const ABI_TAG_FIXTURE: &str = r#"#include <map>
#include <string>
std::string g_str = "hello";
std::map<int, std::string> g_map = {{1, "one"}};
namespace app { std::string name = "ns"; }
std::string make() { return g_str + app::name; }
int main() { return (int)make().size() + (int)g_map.size(); }
"#;

/// Globals of types GCC tags `[abi:cxx11]` (`std::string`, `std::map`) are found by the
/// names the source gives them (#852).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_value_finds_abi_tagged_globals() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = cc_state(
        "g++",
        "cpp",
        "debug-print-value-abi-tag",
        "abitag",
        ABI_TAG_FIXTURE,
        &["-O0"],
    )
    .await;
    tool(&state, "launch", json!({ "binary": "abitag" })).await;
    stop_at(&state, json!("make"), false).await;

    let v = tool(&state, "print_value", json!({ "addr": "g_str" })).await;
    let t = text(&v["text"]);
    has(t, "_M_string_length = 5");
    has(t, r#""hello""#);
    let v = tool(&state, "print_value", json!({ "addr": "app::name" })).await;
    has(text(&v["text"]), "_M_string_length = 2");
    let v = tool(
        &state,
        "print_value",
        json!({ "addr": "&g_map", "depth": 5 }),
    )
    .await;
    has(text(&v["text"]), "_M_node_count = 1");

    cont_to_exit(&state).await;
}

/// A program built by `cc` from `files` (`(name, source)`, the first holding `main`) as
/// `bin`, in a fresh project `p1`.
async fn multi_tu_state(
    name: &str,
    cc: &str,
    bin: &str,
    files: &[(&str, &str)],
) -> Arc<Mutex<AppState>> {
    let base = scratch(name);
    let root = base.join("workspace").join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    for (file, src) in files {
        std::fs::write(root.join(file), src).unwrap();
    }
    let status = std::process::Command::new(cc)
        .args(["-O0", "-g", "-o", bin])
        .args(files.iter().map(|(file, _)| *file))
        .current_dir(&root)
        .status()
        .unwrap_or_else(|e| panic!("{cc} available (run in the Docker test container): {e}"));
    assert!(status.success(), "{bin} fixture build failed");
    registered_state(&base, &root).await
}

/// The error of a call that must fail.
async fn refused_text(state: &Arc<Mutex<AppState>>, name: &str, args: Value) -> String {
    let e = call_tool(name, args.clone(), state)
        .await
        .expect_err(&format!("{name} {args} must be refused"));
    format!("{e:#}")
}

const DUP_TU1: &str = r#"#include <string>
std::string g_dup = "tagged";
int use_tu2();
int main() { return (int)g_dup.size() + use_tu2() == 48 ? 0 : 1; }
"#;

const DUP_TU2: &str = r#"static int g_dup = 42;
int use_tu2() { return g_dup; }
"#;

/// A bare name two units define, one as `std::string g_dup` (`g_dup[abi:cxx11]`) and
/// one as `static int g_dup`: refused with both, never the address of one shown with
/// the other's type (#876). The tagged name and a file-qualified name pick one, each
/// with its own type.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_value_never_mixes_two_units_same_named_globals() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = multi_tu_state(
        "debug-print-value-dup-cpp",
        "g++",
        "dupcpp",
        &[("tu1.cpp", DUP_TU1), ("tu2.cpp", DUP_TU2)],
    )
    .await;
    tool(&state, "launch", json!({ "binary": "dupcpp" })).await;
    stop_at(&state, json!("main"), false).await;

    for args in [json!({ "addr": "g_dup" }), json!({ "addr": "&g_dup" })] {
        let e = refused_text(&state, "print_value", args).await;
        assert!(
            e.contains("g_dup is at 2 addresses")
                && e.contains("_Z5g_dupB5cxx11")
                && e.contains("_ZL5g_dup")
                && e.contains("a file-qualified name like tu"),
            "{e}"
        );
    }
    let e = refused_text(&state, "evaluate", json!({ "expr": "*(u32)&g_dup" })).await;
    assert!(e.contains("g_dup is at 2 addresses"), "{e}");

    let tagged = tool(&state, "print_value", json!({ "addr": "g_dup[abi:cxx11]" })).await;
    has(text(&tagged["text"]), "_M_string_length = 6");
    has(text(&tagged["text"]), r#""tagged""#);
    let by_file = tool(&state, "print_value", json!({ "addr": "tu1.cpp:g_dup" })).await;
    assert_eq!(by_file["addr"], tagged["addr"], "{by_file}");
    has(text(&by_file["text"]), r#""tagged""#);
    let int = tool(&state, "print_value", json!({ "addr": "tu2.cpp:g_dup" })).await;
    assert_eq!(int["type"], "int", "{int}");
    assert_eq!(int["text"], "42", "{int}");
    let mangled = tool(&state, "print_value", json!({ "addr": "_ZL5g_dup" })).await;
    assert_eq!(mangled["text"], "42", "{mangled}");
    assert_ne!(int["addr"], tagged["addr"]);

    cont_to_exit(&state).await;
}

const DUP_A: &str = r#"static int g_dup = 42;
double get_b(void);
int main(void) { return g_dup + (int)get_b() == 44 ? 0 : 1; }
"#;

const DUP_B: &str = r#"static double g_dup = 2.5;
double get_b(void) { return g_dup; }
"#;

/// Two C units' `static` globals of one name and different types: the bare name is
/// refused, and `a.c:g_dup` / `b.c:g_dup` (the unit of the variable's DWARF, as data has
/// no line rows) each read with their own type (#876).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_value_picks_a_c_static_by_its_file() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = multi_tu_state(
        "debug-print-value-dup-c",
        "gcc",
        "dupc",
        &[("a.c", DUP_A), ("b.c", DUP_B)],
    )
    .await;
    tool(&state, "launch", json!({ "binary": "dupc" })).await;
    stop_at(&state, json!("main"), false).await;

    let e = refused_text(&state, "print_value", json!({ "addr": "g_dup" })).await;
    assert!(
        e.contains("g_dup is at 2 addresses") && e.contains("a file-qualified name like"),
        "{e}"
    );
    let a = tool(&state, "print_value", json!({ "addr": "a.c:g_dup" })).await;
    assert_eq!(
        (&a["type"], &a["text"]),
        (&json!("int"), &json!("42")),
        "{a}"
    );
    let b = tool(&state, "print_value", json!({ "addr": "&b.c:g_dup" })).await;
    assert_eq!(
        (&b["type"], &b["text"]),
        (&json!("double"), &json!("2.5")),
        "{b}"
    );
    let looked = tool(&state, "lookup_symbol", json!({ "query": "b.c:g_dup" })).await;
    assert_eq!(looked["addr"], b["addr"], "{looked}");

    cont_to_exit(&state).await;
}

/// #881, 1: `evaluate` takes the `file.c:name` its ambiguity error suggests.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn evaluate_takes_the_file_qualified_name_it_suggests() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = multi_tu_state(
        "debug-evaluate-file-qualified",
        "gcc",
        "dupe",
        &[("a.c", DUP_A), ("b.c", DUP_B)],
    )
    .await;
    tool(&state, "launch", json!({ "binary": "dupe" })).await;
    stop_at(&state, json!("main"), false).await;

    let e = refused_text(&state, "evaluate", json!({ "expr": "*(u32)&g_dup" })).await;
    assert!(e.contains("a file-qualified name like"), "{e}");
    let a = tool(
        &state,
        "evaluate",
        json!({ "expr": "*(u32)&a.c:g_dup + 1" }),
    )
    .await;
    assert_eq!(a["value"], 43, "{a}");
    let b = tool(&state, "evaluate", json!({ "expr": "&b.c:g_dup" })).await;
    let printed = tool(&state, "print_value", json!({ "addr": "b.c:g_dup" })).await;
    assert_eq!(b["value"], printed["addr"], "{b} {printed}");
    let e = refused_text(&state, "evaluate", json!({ "expr": "*(u32)&c.c:g_dup" })).await;
    assert!(e.contains("no source file c.c"), "{e}");

    cont_to_exit(&state).await;
}

const HELPER_C: &str = r#"extern "C" int helper(void) { return 1; }
int helper(int x);
int main() { return helper() + helper(2) == 3 ? 0 : 1; }
"#;

const HELPER_CPP: &str = r#"int helper(int x) { return x; }
"#;

/// #881, 2: function names follow the same rule as data. An `extern "C" helper` in one
/// unit and `helper(int)` in another: a bare `helper` is ambiguous (since #879), and the
/// signature, the mangled name or a file-qualified name picks one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_c_function_and_a_cpp_overload_of_one_name_are_ambiguous() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = multi_tu_state(
        "debug-symbols-c-and-cpp-helper",
        "g++",
        "helpers",
        &[("main.cpp", HELPER_C), ("other.cpp", HELPER_CPP)],
    )
    .await;
    tool(&state, "launch", json!({ "binary": "helpers" })).await;
    let e = refused_text(&state, "set_breakpoint", json!({ "addr": "helper" })).await;
    assert!(
        e.contains("helper is at 2 addresses") && e.contains("_Z6helperi"),
        "{e}"
    );
    let cpp = tool(&state, "lookup_symbol", json!({ "query": "helper(int)" })).await;
    let mangled = tool(&state, "lookup_symbol", json!({ "query": "_Z6helperi" })).await;
    let by_file = tool(
        &state,
        "lookup_symbol",
        json!({ "query": "other.cpp:helper" }),
    )
    .await;
    assert_eq!(cpp["addr"], mangled["addr"], "{cpp} {mangled}");
    assert_eq!(cpp["addr"], by_file["addr"], "{cpp} {by_file}");
    let c = tool(
        &state,
        "lookup_symbol",
        json!({ "query": "main.cpp:helper" }),
    )
    .await;
    assert_ne!(c["addr"], cpp["addr"], "{c}");
    tool(&state, "set_breakpoint", json!({ "addr": "helper(int)" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rip"], cpp["addr"], "{regs}");
    tool(&state, "stop", json!({})).await;
}

const COPY_RELOC: &str = r#"#include <stdio.h>
#include <unistd.h>
int main(int argc, char **argv) {
    fprintf(stdout, "%d\n", argc);
    return optind == 1 ? 0 : 1;
}
"#;

/// #881, 3: a copy-relocated libc global in a PIE (`stdout`, `optind`): the program's
/// DWARF only declares it, so its type comes from libc's definition (libc6-dbg), and the
/// address stays the program's copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_value_types_copy_relocated_globals_from_their_library() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = multi_tu_state(
        "debug-print-value-copy-reloc",
        "gcc",
        "copyreloc",
        &[("copyreloc.c", COPY_RELOC)],
    )
    .await;
    tool(&state, "launch", json!({ "binary": "copyreloc" })).await;
    stop_at(&state, json!("main"), false).await;
    let out = tool(&state, "print_value", json!({ "addr": "stdout" })).await;
    assert_eq!(out["type"], "FILE *", "{out}");
    has(text(&out["text"]), "<_IO_2_1_stdout_>");
    has(text(&out["type_from"]), "copy relocation");
    let looked = tool(&state, "lookup_symbol", json!({ "query": "stdout" })).await;
    assert_eq!(out["addr"], looked["addr"], "{out} {looked}");
    assert!(text(&out["module"]).contains("libc"), "{out}");
    let opt = tool(&state, "print_value", json!({ "addr": "optind" })).await;
    assert_eq!(
        (&opt["type"], &opt["text"]),
        (&json!("int"), &json!("1")),
        "{opt}"
    );

    cont_to_exit(&state).await;
}

const DATA_ONLY: &str = r#"int g_table[4] = {1, 2, 3, 4};
"#;

const DATA_MAIN: &str = r#"extern int g_table[4];
int main(void) { return g_table[1] == 2 ? 0 : 1; }
"#;

/// #881, 4: a source file of data only has no line rows; `data.c:g_table` finds it by its
/// compilation unit's name, in lookup_symbol, print_value and evaluate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_data_only_file_qualifies_its_globals() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = multi_tu_state(
        "debug-symbols-data-only-file",
        "gcc",
        "dataonly",
        &[("main.c", DATA_MAIN), ("data.c", DATA_ONLY)],
    )
    .await;
    tool(&state, "launch", json!({ "binary": "dataonly" })).await;
    stop_at(&state, json!("main"), false).await;
    let bare = tool(&state, "lookup_symbol", json!({ "query": "g_table" })).await;
    let by_file = tool(
        &state,
        "lookup_symbol",
        json!({ "query": "data.c:g_table" }),
    )
    .await;
    assert_eq!(by_file["addr"], bare["addr"], "{by_file}");
    let v = tool(&state, "print_value", json!({ "addr": "data.c:g_table" })).await;
    assert_eq!(v["text"], "{1, 2, 3, 4}", "{v}");
    let e = tool(
        &state,
        "evaluate",
        json!({ "expr": "*(u32)&data.c:g_table" }),
    )
    .await;
    assert_eq!(e["value"], 1, "{e}");
    // main.c has code, but g_table is not its: refused, not taken from data.c.
    let e = refused_text(&state, "print_value", json!({ "addr": "main.c:g_table" })).await;
    assert!(e.contains("no symbol `g_table` starts in main.c"), "{e}");

    cont_to_exit(&state).await;
}

const BORROW_MAIN: &str = r#"#include <stdio.h>
extern int vgrow[2];
extern int dupvar;
extern int g_table[4];
int shadow_use(void);
int stopper(void) { return 0; }
int main(void) {
    fprintf(stdout, "x\n");
    stopper();
    return (vgrow[1] + dupvar + g_table[1] + shadow_use()) & 1;
}
"#;

/// The program, its libraries and a data-only unit for the copy-relocation checks
/// (#881): `vgrow` is copy-relocated from a libv.so that grew from `int[2]` to `int[8]`
/// after the link; `dupvar` is copy-relocated and defined by liba.so and libb.so;
/// `daylight` and `timezone` (libc names) are the program's own, from a unit built
/// without `-g`; `sub/data.c` holds only data and is named relatively in its unit.
async fn borrow_state(name: &str) -> (Arc<Mutex<AppState>>, std::path::PathBuf) {
    let base = scratch(name);
    let root = base.join("workspace").join("projects").join("p1");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    for (file, src) in [
        ("main.c", BORROW_MAIN),
        ("liba.c", "int dupvar = 1;\n"),
        ("libb.c", "int dupvar = 2;\n"),
        ("libv1.c", "int vgrow[2] = {1, 2};\n"),
        ("libv2.c", "int vgrow[8] = {1, 2, 3, 4, 5, 6, 7, 8};\n"),
        (
            "shadow.c",
            "char daylight[3] = {7, 8, 9};\nchar timezone[2] = {1, 2};\n\
             int shadow_use(void) { return daylight[0] + timezone[0]; }\n",
        ),
        ("sub/data.c", "int g_table[4] = {1, 2, 3, 4};\n"),
    ] {
        std::fs::write(root.join(file), src).unwrap();
    }
    let build = "set -e; \
        gcc -g -O0 -shared -fPIC -o liba.so liba.c; \
        gcc -g -O0 -shared -fPIC -o libb.so libb.c; \
        gcc -g -O0 -shared -fPIC -Wl,-soname,libv.so -o libv.so libv1.c; \
        gcc -O0 -c shadow.c -o shadow.o; \
        gcc -g -O0 -Wl,--no-as-needed -o borrow main.c sub/data.c shadow.o -L. -la -lb -lv -Wl,-rpath,'$ORIGIN'; \
        gcc -g -O0 -shared -fPIC -Wl,-soname,libv.so -o libv.so libv2.c; \
        readelf -r borrow | grep -q 'R_X86_64_COPY.*vgrow'; \
        readelf -r borrow | grep -q 'R_X86_64_COPY.*dupvar'";
    let status = std::process::Command::new("sh")
        .args(["-c", build])
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success(), "borrow fixture build failed");
    (registered_state(&base, &root).await, root)
}

/// #881 (fix round): print_value borrows a library's type only for the target of an
/// R_X86_64_COPY relocation, and only when the type is as large as both copies; two
/// defining libraries are listed with `lib.so!name`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_value_borrows_a_type_only_for_a_matching_copy_relocation() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = borrow_state("debug-print-value-copy-checks").await;
    tool(&state, "launch", json!({ "binary": "borrow" })).await;
    stop_at(&state, json!("stopper"), false).await;

    // The program's own globals, without DWARF: no library's type, whatever it names.
    for name in ["daylight", "timezone"] {
        let e = refused_text(&state, "print_value", json!({ "addr": name })).await;
        assert!(e.contains("type required"), "{e}");
        assert!(e.contains("not the target of an R_X86_64_COPY"), "{e}");
    }
    // A real copy whose library changed size: refused, not read 24 bytes past it.
    let e = refused_text(&state, "print_value", json!({ "addr": "vgrow" })).await;
    assert!(e.contains("R_X86_64_COPY") && e.contains("32 bytes"), "{e}");
    assert!(e.contains("program's copy 8"), "{e}");
    let typed = tool(
        &state,
        "print_value",
        json!({ "addr": "vgrow", "type": "int[2]" }),
    )
    .await;
    assert_eq!(typed["text"], "{1, 2}", "{typed}");
    // Two definers: both named, with the module!name form.
    let e = refused_text(&state, "print_value", json!({ "addr": "dupvar" })).await;
    assert!(
        e.contains("liba.so!dupvar") && e.contains("libb.so!dupvar"),
        "{e}"
    );

    // An absolute path names a unit compiled by its relative name.
    let abs = root.join("sub/data.c").display().to_string();
    let by_abs = tool(
        &state,
        "lookup_symbol",
        json!({ "query": format!("{abs}:g_table") }),
    )
    .await;
    let bare = tool(&state, "lookup_symbol", json!({ "query": "g_table" })).await;
    assert_eq!(by_abs["addr"], bare["addr"], "{by_abs}");
    let v = tool(
        &state,
        "print_value",
        json!({ "addr": format!("{abs}:g_table") }),
    )
    .await;
    assert_eq!(v["text"], "{1, 2, 3, 4}", "{v}");
    let e = tool(
        &state,
        "evaluate",
        json!({ "expr": format!("*(u32)&`{abs}:g_table`") }),
    )
    .await;
    assert_eq!(e["value"], 1, "{e}");
    tool(&state, "stop", json!({})).await;
}
