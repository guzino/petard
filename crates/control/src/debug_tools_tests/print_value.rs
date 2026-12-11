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
