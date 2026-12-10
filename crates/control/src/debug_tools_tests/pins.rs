// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `pin_memory`, `stop_reason.changed` / `maps_changed`, `memory_diff` (#501).

use super::*;

/// `g_state` changes between `checkpoint` calls; a 4 MiB mapping appears before the
/// fourth, is written before the fifth and unmapped before the sixth.
const PINS_FIXTURE: &str = r#"#include <string.h>
#include <sys/mman.h>

struct state {
    int committed;
    long pending;
    char tag[8];
    double ratio;
};
struct state g_state = {5, 3, "init", 0.5};
char *g_big;
unsigned char g_buf[65536];

__attribute__((noinline)) void checkpoint(int n) {
    __asm__ volatile("" : : "r"(n) : "memory");
}

int main(void) {
    checkpoint(1);
    g_state.pending = 0;
    g_state.ratio = 1.25;
    checkpoint(2);
    checkpoint(3);
    g_big = mmap(0, 1 << 22, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    g_big[0] = 1;
    checkpoint(4);
    g_big[8] = 7;
    strcpy(g_state.tag, "done");
    checkpoint(5);
    munmap(g_big, 1 << 22);
    checkpoint(6);
    for (int i = 0; i < 400; i++) {
        g_buf[(i * 97) % sizeof g_buf] = (unsigned char)i;
        checkpoint(100 + i);
    }
    return 0;
}
"#;

/// The parent pauses after `fork` while the child changes two fields of `g_state` and
/// waits to be killed.
const FORK_FIXTURE: &str = r#"#include <signal.h>
#include <sys/wait.h>
#include <unistd.h>

struct state {
    int committed;
    long pending;
    double ratio;
};
struct state g_state = {5, 3, 0.5};

__attribute__((noinline)) void checkpoint(int n) {
    __asm__ volatile("" : : "r"(n) : "memory");
}

int main(void) {
    pid_t child = fork();
    if (child == 0) {
        g_state.committed = 7;
        g_state.ratio = 2.5;
        for (;;) pause();
    }
    usleep(300000);
    checkpoint(1);
    kill(child, SIGKILL);
    waitpid(child, 0, 0);
    return 0;
}
"#;

fn fields_of(rows: &Value) -> Vec<String> {
    rows.as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|r| r["field"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn row<'a>(rows: &'a Value, field: &str) -> &'a Value {
    rows.as_array()
        .and_then(|rows| rows.iter().find(|r| r["field"] == field))
        .unwrap_or_else(|| panic!("no row for {field}: {rows}"))
}

async fn stop_at(state: &Arc<Mutex<AppState>>, n: i64) -> Value {
    let stop = cont(state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let regs = tool(state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rdi"].as_i64(), Some(n), "stop {n}: {stop}");
    stop["stop_reason"].clone()
}

// #501: a pinned struct reports exactly the fields that changed between two stops, with
// old and new values; a stop where nothing changed has no `changed`; a large mmap shows
// in `maps_changed`; an untyped pin reports byte spans, and an unmapped one stays a pin
// and says `unreadable`. The caps hold, and an exited target's pins keep their snapshot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pinned_struct_reports_field_changes_between_stops() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-pins", "pins", PINS_FIXTURE).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "pins", "stop_at_exit": "never" }),
    )
    .await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await["id"].clone();
    stop_at(&state, 1).await;

    let pinned = tool(
        &state,
        "pin_memory",
        json!({ "addr": "g_state", "type": "state", "label": "st" }),
    )
    .await;
    assert_eq!(pinned["len"], 32, "sizeof(struct state): {pinned}");
    assert_eq!(pinned["type"], "state", "{pinned}");
    let pin = pinned["pin_id"].as_u64().unwrap();

    let second = stop_at(&state, 2).await;
    let changed = &second["changed"];
    assert_eq!(fields_of(changed), ["pending", "ratio"], "{second}");
    assert_eq!(row(changed, "pending")["old"], "3", "{second}");
    assert_eq!(row(changed, "pending")["new"], "0", "{second}");
    assert_eq!(row(changed, "ratio")["old"], "0.5", "{second}");
    assert_eq!(row(changed, "ratio")["new"], "1.25", "{second}");
    assert_eq!(row(changed, "ratio")["pin"], pin, "{second}");
    assert_eq!(row(changed, "ratio")["label"], "st", "{second}");

    // Nothing changed: no `changed` at all.
    let third = stop_at(&state, 3).await;
    assert!(third.get("changed").is_none(), "{third}");

    // The 4 MiB mapping is new.
    let fourth = stop_at(&state, 4).await;
    let maps = &fourth["maps_changed"];
    assert!(maps["added"].as_u64().unwrap_or(0) >= 1, "{fourth}");
    assert!(fourth.get("changed").is_none(), "{fourth}");

    // An untyped pin on it reports a byte span; the struct's char array its hex.
    let big = tool(&state, "read_memory", json!({ "addr": "g_big", "len": 8 })).await;
    let bytes = hex::decode(big["data_hex"].as_str().unwrap()).unwrap();
    let big = u64::from_le_bytes(bytes.try_into().unwrap());
    let raw = tool(&state, "pin_memory", json!({ "addr": big, "len": 16 })).await;
    let raw_pin = raw["pin_id"].as_u64().unwrap();
    let fifth = stop_at(&state, 5).await;
    let changed = fifth["changed"]
        .as_array()
        .unwrap_or_else(|| panic!("{fifth}"));
    let span = changed
        .iter()
        .find(|r| r["pin"] == raw_pin)
        .unwrap_or_else(|| panic!("{fifth}"));
    assert_eq!(span["span"], "+0x8..+0x8", "{fifth}");
    assert_eq!(span["old_hex"], "00", "{fifth}");
    assert_eq!(span["new_hex"], "07", "{fifth}");
    assert_eq!(fields_of(&fifth["changed"]), ["tag"], "{fifth}");
    assert_eq!(
        row(&fifth["changed"], "tag")["new_hex"],
        "646f6e6500000000",
        "{fifth}"
    );

    // Unmapped: the pin stays and reports unreadable once; the mapping is gone.
    let sixth = stop_at(&state, 6).await;
    let gone = sixth["changed"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["pin"] == raw_pin))
        .unwrap_or_else(|| panic!("{sixth}"));
    assert_eq!(gone["unreadable"], true, "{sixth}");
    assert!(
        sixth["maps_changed"]["removed"].as_u64().unwrap_or(0) >= 1,
        "{sixth}"
    );
    let listed = tool(&state, "list_pins", json!({})).await;
    assert_eq!(listed["count"], 2, "{listed}");
    let seventh = stop_at(&state, 100).await;
    assert!(seventh.get("changed").is_none(), "reported once: {seventh}");

    // memory_diff since the pin: what changed since pin time.
    let diff = tool(
        &state,
        "memory_diff",
        json!({ "pin_id": pin, "since": "pin" }),
    )
    .await;
    assert_eq!(
        fields_of(&diff["changed"]),
        ["pending", "tag", "ratio"],
        "{diff}"
    );
    let none = tool(&state, "memory_diff", json!({ "pin_id": pin })).await;
    assert_eq!(none["changed_total"], 0, "{none}");

    // Caps: 32 pins and 65536 bytes per session.
    let over = call_tool(
        "pin_memory",
        json!({ "addr": "g_buf", "len": 65536 }),
        &state,
    )
    .await;
    assert!(
        format!("{:#}", over.unwrap_err()).contains("65536 pinned bytes"),
        "byte cap"
    );
    for i in 0..30u64 {
        tool(
            &state,
            "pin_memory",
            json!({ "addr": format!("g_buf+0x{:x}", i * 4), "len": 4 }),
        )
        .await;
    }
    let over = call_tool("pin_memory", json!({ "addr": "g_buf", "len": 4 }), &state).await;
    assert!(
        format!("{:#}", over.unwrap_err()).contains("at most 32 pins"),
        "pin cap"
    );
    let all = tool(&state, "unpin_memory", json!({ "pin_id": "all" })).await;
    assert_eq!(all["pins"], 0, "{all}");

    // An exited target's pins keep their snapshot.
    tool(
        &state,
        "pin_memory",
        json!({ "addr": "g_state", "type": "state" }),
    )
    .await;
    tool(&state, "remove_breakpoint", json!({ "id": bp })).await;
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let listed = tool(&state, "list_pins", json!({})).await;
    assert_eq!(listed["pins"][0]["live"], false, "{listed}");
    let after = tool(
        &state,
        "memory_diff",
        json!({ "pin_id": listed["pins"][0]["pin_id"], "since": "pin" }),
    )
    .await;
    assert_eq!(after["pins"][0]["live"], false, "{after}");
}

// #501: `memory_diff against pid:child` after a fork lists the fields that differ
// between parent and child.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_diff_compares_parent_and_fork_child() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-pins-fork", "forked", FORK_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "forked", "stop_at_exit": "never" }),
    )
    .await;
    let parent = launched["pid"].as_i64().unwrap();
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await["id"].clone();
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let child = stop["stop_reason"]["events"]
        .as_array()
        .and_then(|e| e.iter().find_map(|e| e["child_pid"].as_i64()))
        .unwrap_or_else(|| panic!("fork event: {stop}"));

    let pinned = tool(
        &state,
        "pin_memory",
        json!({ "addr": "g_state", "type": "state" }),
    )
    .await;
    assert_eq!(pinned["len"], 24, "{pinned}");
    tool(&state, "attach", json!({ "pid": child })).await;
    tool(&state, "select_target", json!({ "pid": parent })).await;
    let diff = tool(
        &state,
        "memory_diff",
        json!({ "against": { "target": format!("pid:{child}") } }),
    )
    .await;
    assert_eq!(diff["against"], format!("pid:{child}"), "{diff}");
    assert_eq!(
        fields_of(&diff["changed"]),
        ["committed", "ratio"],
        "{diff}"
    );
    assert_eq!(
        row(&diff["changed"], "committed")["old"],
        "7",
        "child: {diff}"
    );
    assert_eq!(
        row(&diff["changed"], "committed")["new"],
        "5",
        "parent: {diff}"
    );
    assert_eq!(row(&diff["changed"], "ratio")["old"], "2.5", "{diff}");

    // A pid that is not a target is refused.
    let err = call_tool(
        "memory_diff",
        json!({ "against": { "target": "pid:1" } }),
        &state,
    )
    .await
    .expect_err("not a target");
    assert!(format!("{err:#}").contains("not a target"), "{err:#}");

    tool(&state, "select_target", json!({ "pid": child })).await;
    tool(&state, "detach", json!({})).await;
    tool(&state, "select_target", json!({ "pid": parent })).await;
    tool(&state, "remove_breakpoint", json!({ "id": bp })).await;
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
}

/// Two pages are mapped; the second is unmapped before the program writes the first,
/// then the first goes too.
const HALF_FIXTURE: &str = r#"#include <sys/mman.h>

char *g_two;

__attribute__((noinline)) void checkpoint(int n) {
    __asm__ volatile("" : : "r"(n) : "memory");
}

int main(void) {
    g_two = mmap(0, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    checkpoint(1);
    munmap(g_two + 4096, 4096);
    g_two[8] = 7;
    checkpoint(2);
    g_two[9] = 5;
    checkpoint(3);
    munmap(g_two, 4096);
    checkpoint(4);
    return 0;
}
"#;

/// Spins, changing `g_tick`, until killed.
const SPIN_FIXTURE: &str = r#"#include <unistd.h>

volatile long g_tick;

int main(void) {
    for (;;) {
        g_tick++;
        usleep(1000);
    }
}
"#;

/// The rows of `pin` in a stop's or a diff's `changed`.
fn rows_of(changed: &Value, pin: u64) -> Vec<Value> {
    changed
        .as_array()
        .map(|rows| rows.iter().filter(|r| r["pin"] == pin).cloned().collect())
        .unwrap_or_default()
}

// #837: a label longer than 128 characters is refused (it is copied into every row);
// with half of a pin unmapped, a write to the other half is still reported, and the
// unmapped pages are named once in `unreadable_ranges`; when the rest goes, the pin is
// reported unreadable as a whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_half_unmapped_pin_still_reports_the_other_half() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-pins-half", "half", HALF_FIXTURE).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "half", "stop_at_exit": "never" }),
    )
    .await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await["id"].clone();
    stop_at(&state, 1).await;
    let ptr = tool(&state, "read_memory", json!({ "addr": "g_two", "len": 8 })).await;
    let two = u64::from_le_bytes(
        hex::decode(ptr["data_hex"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap(),
    );

    let long = "L".repeat(129);
    let err = call_tool(
        "pin_memory",
        json!({ "addr": two, "len": 8192, "label": long }),
        &state,
    )
    .await
    .expect_err("a 129-character label");
    assert!(format!("{err:#}").contains("at most 128"), "{err:#}");
    assert_eq!(tool(&state, "list_pins", json!({})).await["count"], 0);
    let label = "L".repeat(128);
    let pinned = tool(
        &state,
        "pin_memory",
        json!({ "addr": two, "len": 8192, "label": label }),
    )
    .await;
    let pin = pinned["pin_id"].as_u64().unwrap();

    // Page 2 gone, page 1 written: the write is reported, the gap named once.
    let second = stop_at(&state, 2).await;
    let rows = rows_of(&second["changed"], pin);
    let span = rows
        .iter()
        .find(|r| r.get("span").is_some())
        .unwrap_or_else(|| panic!("the write to the mapped half: {second}"));
    assert_eq!(span["span"], "+0x8..+0x8", "{second}");
    assert_eq!(span["new_hex"], "07", "{second}");
    assert_eq!(span["label"], label.as_str(), "{second}");
    let gap = rows
        .iter()
        .find(|r| r["unreadable"] == true)
        .unwrap_or_else(|| panic!("the unmapped half: {second}"));
    assert_eq!(
        gap["unreadable_ranges"],
        json!(["+0x1000..+0x1fff"]),
        "{second}"
    );
    let diff = tool(
        &state,
        "memory_diff",
        json!({ "pin_id": pin, "since": "pin" }),
    )
    .await;
    assert_eq!(
        diff["pins"][0]["unreadable_ranges"],
        json!(["+0x1000..+0x1fff"]),
        "{diff}"
    );
    assert_eq!(diff["changed"][0]["span"], "+0x8..+0x8", "{diff}");
    assert_eq!(diff["changed_total"], 1, "{diff}");

    // Still half: the next write is reported, the gap is not repeated.
    let third = stop_at(&state, 3).await;
    let rows = rows_of(&third["changed"], pin);
    assert_eq!(rows.len(), 1, "{third}");
    assert_eq!(rows[0]["span"], "+0x9..+0x9", "{third}");
    assert_eq!(rows[0]["new_hex"], "05", "{third}");

    // All gone: unreadable as a whole, once.
    let fourth = stop_at(&state, 4).await;
    let rows = rows_of(&fourth["changed"], pin);
    assert_eq!(rows.len(), 1, "{fourth}");
    assert_eq!(rows[0]["unreadable"], true, "{fourth}");
    assert!(rows[0].get("unreadable_ranges").is_none(), "{fourth}");
    let listed = tool(&state, "list_pins", json!({})).await;
    assert_eq!(listed["pins"][0]["unreadable"], true, "{listed}");

    tool(&state, "remove_breakpoint", json!({ "id": bp })).await;
    let exit = cont(&state).await;
    assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    let listed = tool(&state, "list_pins", json!({})).await;
    assert_eq!(listed["pins"][0]["ended"], "exited", "{listed}");
    assert_eq!(listed["pins"][0]["live"], false, "{listed}");
}

// #837: pins were keyed by pid alone and survived detach: attaching the same pid again
// brought the old pin back with its old bytes. Detach and reset now drop the target's
// pins.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_and_reset_drop_the_targets_pins() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("debug-pins-detach", "spin", SPIN_FIXTURE).await;
    let child = std::process::Command::new(root.join("spin"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn spin");
    let child = KilledOnDrop(child);
    let pid = child.0.id() as i64;

    tool(&state, "attach", json!({ "pid": pid })).await;
    tool(
        &state,
        "pin_memory",
        json!({ "addr": "g_tick", "len": 8, "label": "tick" }),
    )
    .await;
    assert_eq!(tool(&state, "list_pins", json!({})).await["count"], 1);
    tool(&state, "detach", json!({})).await;
    assert_eq!(
        tool(&state, "list_pins", json!({})).await["count"],
        0,
        "detach drops the pins"
    );
    std::thread::sleep(std::time::Duration::from_millis(50));

    // The same pid again: no pin comes back.
    tool(&state, "attach", json!({ "pid": pid })).await;
    let listed = tool(&state, "list_pins", json!({})).await;
    assert_eq!(listed["count"], 0, "{listed}");
    let err = call_tool("memory_diff", json!({}), &state)
        .await
        .expect_err("no pins");
    assert!(format!("{err:#}").contains("no pins"), "{err:#}");
    tool(&state, "detach", json!({})).await;
    drop(child);

    // Reset kills a launched target: its pins go too.
    tool(
        &state,
        "launch",
        json!({ "binary": "spin", "stop_at_exit": "never" }),
    )
    .await;
    tool(&state, "pin_memory", json!({ "addr": "g_tick", "len": 8 })).await;
    tool(&state, "reset", json!({})).await;
    let listed = tool(&state, "list_pins", json!({})).await;
    assert_eq!(listed["count"], 0, "reset drops the pins: {listed}");
}

/// Cost of the stop annotation with pins (#501), run by hand: `cargo test -p
/// petard-control -- --ignored pins_cost_per_stop --nocapture`. 300 breakpoint stops
/// with no pins, then 300 with 32 pins of 2048 bytes (the 64 KiB cap).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn pins_cost_per_stop() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-pins-cost", "pins", PINS_FIXTURE).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "pins", "stop_at_exit": "never" }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
    for n in 1..=6 {
        stop_at(&state, n).await;
    }
    let run = |label: &'static str| {
        let state = Arc::clone(&state);
        async move {
            let started = std::time::Instant::now();
            for _ in 0..120 {
                let stop = cont(&state).await;
                assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
            }
            let per = started.elapsed().as_secs_f64() * 1000.0 / 120.0;
            println!("PINS_COST {label}: {per:.3} ms per stop");
        }
    };
    run("no pins").await;
    for i in 0..32u64 {
        tool(
            &state,
            "pin_memory",
            json!({ "addr": format!("g_buf+0x{:x}", i * 2048), "len": 2048 }),
        )
        .await;
    }
    run("32 pins x 2048 bytes").await;
    tool(&state, "unpin_memory", json!({ "pin_id": "all" })).await;
    run("no pins again").await;
}
