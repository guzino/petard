// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Breakpoint specs kept across launches (#438).

use super::*;

/// `work` runs four times; line 5 is its body.
const PLAN_FIXTURE: &str = r#"#include <stdio.h>
#include <unistd.h>
volatile int g_flag;
__attribute__((noinline)) int work(int n) {
    return n * 2 + g_flag;
}
int main(void) {
    int s = 0;
    for (int i = 0; i < 4; i++) {
        s += work(i);
    }
    write(1, "done\n", 5);
    return s == 12 ? 0 : 1;
}
"#;

/// The rows of `launch`'s `breakpoints`.
fn launch_rows(launched: &Value) -> Vec<Value> {
    launched["breakpoints"]
        .as_array()
        .unwrap_or_else(|| panic!("launch lists breakpoints: {launched}"))
        .clone()
}

fn row_of<'a>(rows: &'a [Value], spec: &str) -> &'a Value {
    rows.iter()
        .find(|r| r["spec"] == spec)
        .unwrap_or_else(|| panic!("{spec} in {rows:?}"))
}

/// The IR's breakpoint nodes kept for a spec.
async fn spec_nodes(state: &Arc<Mutex<AppState>>, spec: &str) -> Vec<Value> {
    let app = state.lock().await;
    app.session
        .ir
        .nodes
        .values()
        .filter(|n| n.kind == crate::ir::NodeKind::Breakpoint)
        .filter(|n| n.props.get("spec").and_then(Value::as_str) == Some(spec))
        .map(|n| json!({ "id": n.id, "props": n.props }))
        .collect()
}

/// The issue's acceptance run: a `file:line` log breakpoint with a condition and a
/// syscall catchpoint, set once, are planted again by the next launch at the new
/// (ASLR-moved) address with the same condition and action, and log hits there without
/// another `set_breakpoint`. A numeric-address breakpoint is `portable: false` and is
/// not planted again. The IR has one node for the spec, `runs: 2`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breakpoint_specs_replant_after_relaunch_with_new_aslr_base() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("bp-plan-aslr", "plan", PLAN_FIXTURE).await;
    let launch = json!({ "binary": root.join("plan"), "aslr": true });
    let first = tool(&state, "launch", launch.clone()).await;
    assert_eq!(launch_rows(&first), Vec::<Value>::new(), "{first}");

    let set = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "plan.c:5", "condition": "rdi == 3", "action": "log" }),
    )
    .await;
    assert_eq!(set["spec"], "plan.c:5", "{set}");
    assert_eq!(set["portable"], true, "{set}");
    assert!(set["plan_id"].as_u64().is_some(), "{set}");
    let addr1 = set["addr_hex"].as_str().unwrap().to_string();
    assert!(text(&set["location"]).contains("plan.c:5"), "{set}");

    let main = symbol_addr(&state, "main").await;
    let numeric = tool(&state, "set_breakpoint", json!({ "addr": main })).await;
    assert_eq!(numeric["portable"], false, "{numeric}");
    assert!(numeric["spec"].is_null(), "{numeric}");
    assert!(numeric.get("plan_id").is_none(), "{numeric}");
    // It is the main entry: run past it before the exit.
    tool(&state, "remove_breakpoint", json!({ "id": numeric["id"] })).await;

    let catch = tool(
        &state,
        "catch_syscall",
        json!({ "names": ["write"], "action": "log" }),
    )
    .await;
    assert_eq!(catch["portable"], true, "{catch}");

    let exiting = tool(&state, "continue", json!({})).await;
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    let listed = tool(&state, "list_breakpoints", json!({})).await;
    let bp = &listed["breakpoints"][0];
    assert_eq!(bp["spec"], "plan.c:5", "{listed}");
    assert_eq!(bp["portable"], true, "{listed}");
    // Every call counts (hit_count is raw hits); one is logged (rdi == 3).
    assert_eq!(bp["hit_count"], 4, "{listed}");
    assert_eq!(listed["plan_only"], json!([]), "{listed}");
    tool(&state, "reset", json!({})).await;

    // Kept after reset, listed as not planted while no target runs.
    let listed = tool(&state, "list_breakpoints", json!({})).await;
    let kept = listed["plan_only"].as_array().unwrap();
    assert_eq!(kept.len(), 2, "{listed}");
    assert_eq!(row_of(kept, "plan.c:5")["hits_total"], 4, "{listed}");

    let second = tool(&state, "launch", launch).await;
    let rows = launch_rows(&second);
    assert_eq!(
        rows.len(),
        2,
        "the numeric breakpoint is not kept: {second}"
    );
    let again = row_of(&rows, "plan.c:5");
    assert_eq!(again["status"], "planted", "{second}");
    assert_eq!(again["condition"], set["condition"], "{second}");
    assert_eq!(again["action"], "log", "{second}");
    assert_eq!(again["runs"], 2, "{second}");
    assert!(text(&again["location"]).contains("plan.c:5"), "{second}");
    let addr2 = again["addr_hex"].as_str().unwrap();
    assert_ne!(addr1, addr2, "aslr: true moves the PIE base: {second}");
    let write = row_of(&rows, "syscall:write");
    assert_eq!(write["status"], "planted", "{second}");
    assert_eq!(write["kind"], "syscall", "{second}");

    let exiting = tool(&state, "continue", json!({})).await;
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    let log = tool(&state, "hit_log", json!({ "breakpoint_id": again["id"] })).await;
    assert_eq!(log["rows"].as_array().map(Vec::len), Some(1), "{log}");
    let log = tool(&state, "hit_log", json!({ "breakpoint_id": write["id"] })).await;
    assert!(!log["rows"].as_array().unwrap().is_empty(), "{log}");

    // One IR node for the spec across both runs.
    let nodes = spec_nodes(&state, "plan.c:5").await;
    assert_eq!(nodes.len(), 1, "{nodes:?}");
    assert_eq!(nodes[0]["props"]["runs"], 2, "{nodes:?}");
    assert_eq!(nodes[0]["props"]["addr_hex"], addr2, "{nodes:?}");
    tool(&state, "reset", json!({})).await;
    let nodes = spec_nodes(&state, "plan.c:5").await;
    assert_eq!(nodes.len(), 1, "a reset keeps the spec's node: {nodes:?}");
    let listed = tool(&state, "list_breakpoints", json!({})).await;
    let kept = listed["plan_only"].as_array().unwrap();
    assert_eq!(row_of(kept, "plan.c:5")["hits_total"], 8, "{listed}");
    assert_eq!(row_of(kept, "plan.c:5")["runs"], 2, "{listed}");
}

/// `launch {breakpoints: "none"}` plants nothing and keeps the specs for the next
/// launch; a library spec is `unresolved` at the exec stop, where no library is mapped
/// yet; `remove_breakpoint` drops a spec for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launch_without_breakpoints_keeps_the_specs_and_remove_drops_one() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("bp-plan-none", "plan", PLAN_FIXTURE).await;
    let launch = json!({ "binary": root.join("plan") });
    tool(&state, "launch", launch.clone()).await;
    tool(&state, "set_breakpoint", json!({ "addr": "work" })).await;
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let lib = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "libc.so.6!getpid" }),
    )
    .await;
    assert_eq!(lib["portable"], true, "{lib}");
    tool(&state, "reset", json!({})).await;

    let none = tool(
        &state,
        "launch",
        json!({ "binary": root.join("plan"), "breakpoints": "none" }),
    )
    .await;
    assert_eq!(launch_rows(&none), Vec::<Value>::new(), "{none}");
    let listed = tool(&state, "list_breakpoints", json!({})).await;
    assert_eq!(listed["breakpoints"], json!([]), "{listed}");
    assert_eq!(
        listed["plan_only"].as_array().map(Vec::len),
        Some(2),
        "{listed}"
    );
    tool(&state, "reset", json!({})).await;

    let keep = tool(&state, "launch", launch.clone()).await;
    let rows = launch_rows(&keep);
    let work = row_of(&rows, "work");
    assert_eq!(work["status"], "planted", "{keep}");
    let unresolved = row_of(&rows, "libc.so.6!getpid");
    assert_eq!(unresolved["status"], "unresolved", "{keep}");
    assert!(!text(&unresolved["error"]).is_empty(), "{keep}");
    // Set again as before the relaunch: the one launch planted, once; then a second.
    let again = tool(&state, "set_breakpoint", json!({ "addr": "work" })).await;
    assert_eq!(again["id"], work["id"], "{again}");
    assert_eq!(again["replanted_by_launch"], true, "{again}");
    let second = tool(&state, "set_breakpoint", json!({ "addr": "work" })).await;
    assert_ne!(second["id"], work["id"], "{second}");
    assert!(second.get("replanted_by_launch").is_none(), "{second}");
    let removed = tool(&state, "remove_breakpoint", json!({ "id": second["id"] })).await;
    assert_eq!(removed["spec_dropped"], "work", "{removed}");
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_eq!(stop["stop_reason"]["breakpoint_id"], work["id"], "{stop}");

    let removed = tool(&state, "remove_breakpoint", json!({ "id": work["id"] })).await;
    assert_eq!(removed["spec_dropped"], "work", "{removed}");
    assert!(spec_nodes(&state, "work").await.is_empty());
    tool(&state, "reset", json!({})).await;
    let last = tool(&state, "launch", launch).await;
    let rows = launch_rows(&last);
    assert_eq!(rows.len(), 1, "only the library spec is left: {last}");
    assert_eq!(rows[0]["spec"], "libc.so.6!getpid", "{last}");
    tool(&state, "reset", json!({})).await;
}
