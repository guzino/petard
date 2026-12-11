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
    assert!(text(&set["plan_id"]).starts_with("plan:"), "{set}");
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
    // The same spec: the same entry (#865).
    assert_eq!(second["plan_id"], work["plan_id"], "{second}");
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let removed = tool(&state, "remove_breakpoint", json!({ "id": second["id"] })).await;
    assert_eq!(removed["spec_dropped"], "work", "{removed}");
    let removed = tool(&state, "remove_breakpoint", json!({ "id": work["id"] })).await;
    assert!(
        removed.get("spec_dropped").is_none(),
        "already dropped: {removed}"
    );
    assert!(spec_nodes(&state, "work").await.is_empty());
    tool(&state, "reset", json!({})).await;
    let last = tool(&state, "launch", launch).await;
    let rows = launch_rows(&last);
    assert_eq!(rows.len(), 1, "only the library spec is left: {last}");
    assert_eq!(rows[0]["spec"], "libc.so.6!getpid", "{last}");
    tool(&state, "reset", json!({})).await;
}

/// #865, 1 and 2: a spec set again each run, here a library one the launch cannot
/// resolve at the exec stop, stays one entry and one IR node, `runs` counting each run.
/// `remove_breakpoint {plan_id}` drops it though it is not planted, and a plan id never
/// removes a runtime breakpoint. A rebuilt binary is said (`binary_changed`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spec_set_each_run_is_one_entry_and_plan_ids_drop_only_specs() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("bp-plan-865", "plan", PLAN_FIXTURE).await;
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
    let plan = lib["plan_id"].clone();
    tool(&state, "reset", json!({})).await;
    for run in 2..=4 {
        let launched = tool(&state, "launch", launch.clone()).await;
        let rows = launch_rows(&launched);
        assert_eq!(rows.len(), 2, "run {run}: {launched}");
        assert_eq!(
            row_of(&rows, "libc.so.6!getpid")["status"],
            "unresolved",
            "{launched}"
        );
        let stop = tool(&state, "continue", json!({})).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
        let again = tool(
            &state,
            "set_breakpoint",
            json!({ "addr": "libc.so.6!getpid" }),
        )
        .await;
        assert_eq!(again["plan_id"], plan, "run {run}: the same entry: {again}");
        tool(&state, "reset", json!({})).await;
    }
    let listed = tool(&state, "list_breakpoints", json!({})).await;
    let kept = listed["plan_only"].as_array().unwrap();
    assert_eq!(kept.len(), 2, "{listed}");
    assert_eq!(row_of(kept, "libc.so.6!getpid")["runs"], 4, "{listed}");
    assert_eq!(spec_nodes(&state, "libc.so.6!getpid").await.len(), 1);

    // Plan ids are their own: "plan:N".
    let plan = plan.as_str().expect("plan_id is a string").to_string();
    assert!(plan.starts_with("plan:"), "{plan}");
    let n: u64 = plan["plan:".len()..].parse().unwrap();

    // Dropped by plan id while it is unresolved, with a target whose breakpoints stay,
    // one of them with the plan id's number as its runtime id.
    let launched = tool(&state, "launch", launch.clone()).await;
    let main = symbol_addr(&state, "main").await;
    let mut ids = vec![row_of(&launch_rows(&launched), "work")["id"]
        .as_u64()
        .unwrap()];
    let mut off = 0;
    while !ids.contains(&n) && ids.len() < 8 {
        off += 1;
        let bp = tool(&state, "set_breakpoint", json!({ "addr": main + off })).await;
        ids.push(bp["id"].as_u64().unwrap());
    }
    assert!(ids.contains(&n), "a runtime id {n} exists: {ids:?}");
    let dropped = tool(&state, "remove_breakpoint", json!({ "plan_id": plan })).await;
    assert_eq!(dropped["spec_dropped"], "libc.so.6!getpid", "{dropped}");
    assert_eq!(dropped["removed"], json!([]), "{dropped}");
    let err = call_tool("remove_breakpoint", json!({ "id": plan }), &state)
        .await
        .expect_err("a dropped plan id is not found again");
    assert!(format!("{err:#}").contains("no kept spec"), "{err:#}");
    let listed = tool(&state, "list_breakpoints", json!({})).await;
    let mut live: Vec<u64> = listed["breakpoints"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["id"].as_u64())
        .collect();
    live.sort_unstable();
    ids.sort_unstable();
    assert_eq!(live, ids, "no runtime breakpoint went: {listed}");
    assert!(spec_nodes(&state, "libc.so.6!getpid").await.is_empty());
    tool(&state, "reset", json!({})).await;

    // A rebuild of the binary is said on the spec's row.
    let src = root.join("plan.c");
    let text = std::fs::read_to_string(&src).unwrap();
    std::fs::write(
        &src,
        text.replace("g_flag;\n", "g_flag;\nvolatile int g_pad;\n"),
    )
    .unwrap();
    let status = std::process::Command::new("gcc")
        .args(["-O0", "-g", "-pthread", "-o", "plan", "plan.c"])
        .current_dir(&root)
        .status()
        .unwrap();
    assert!(status.success());
    let rebuilt = tool(&state, "launch", launch).await;
    let work = row_of(&launch_rows(&rebuilt), "work").clone();
    assert_eq!(work["status"], "planted", "{rebuilt}");
    assert_eq!(work["binary_changed"], true, "{rebuilt}");
    tool(&state, "reset", json!({})).await;
}

/// #865, 3: a project never claims nor drops another project's spec.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_never_claims_or_drops_another_projects_spec() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("bp-plan-865-proj", "plan", PLAN_FIXTURE).await;
    let root2 = root.parent().unwrap().join("p2");
    std::fs::create_dir_all(&root2).unwrap();
    let activate = |p: &'static str, r: std::path::PathBuf| {
        let state = state.clone();
        async move {
            let mut app = state.lock().await;
            let AppState {
                session, review, ..
            } = &mut *app;
            review
                .register_session(p, &r, None, &session.ir)
                .expect("review session");
        }
    };
    let launch = json!({ "binary": root.join("plan") });
    tool(&state, "launch", launch.clone()).await;
    let set = tool(&state, "set_breakpoint", json!({ "addr": "work" })).await;
    let p1_plan = set["plan_id"].clone();
    tool(&state, "reset", json!({})).await;
    let launched = tool(&state, "launch", launch.clone()).await;
    let planted = row_of(&launch_rows(&launched), "work").clone();
    assert_eq!(planted["status"], "planted", "{launched}");

    // p2, on the target p1 launched: its set_breakpoint does not claim p1's breakpoint.
    activate("p2", root2).await;
    let p2_set = tool(&state, "set_breakpoint", json!({ "addr": "work" })).await;
    assert!(
        p2_set.get("replanted_by_launch").is_none(),
        "p2 claimed p1's breakpoint: {p2_set}"
    );
    assert_ne!(p2_set["id"], planted["id"], "{p2_set}");
    assert_ne!(p2_set["plan_id"], p1_plan, "{p2_set}");
    // Removing p1's breakpoint from p2 keeps p1's spec; its plan id is not p2's to drop.
    let removed = tool(&state, "remove_breakpoint", json!({ "id": planted["id"] })).await;
    assert!(removed.get("spec_dropped").is_none(), "{removed}");
    assert!(removed["spec_kept"].is_string(), "{removed}");
    let err = call_tool("remove_breakpoint", json!({ "plan_id": p1_plan }), &state)
        .await
        .expect_err("p1's spec is not p2's to drop");
    assert!(format!("{err:#}").contains("no kept spec"), "{err:#}");
    tool(&state, "reset", json!({})).await;

    // p1's spec is still there for p1's next launch.
    activate("p1", root.clone()).await;
    let last = tool(&state, "launch", launch).await;
    let rows = launch_rows(&last);
    assert_eq!(rows.len(), 1, "{last}");
    assert_eq!(rows[0]["plan_id"], p1_plan, "{last}");
    assert_eq!(rows[0]["status"], "planted", "{last}");
    tool(&state, "reset", json!({})).await;
}

/// #874, 1 and 2: a relaunch that plants kept specs says so up front in one
/// `breakpoints_note`, counting the breakpoints and naming each syscall catchpoint,
/// which stays kept by default. No note when nothing was planted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relaunch_notes_its_kept_specs_and_names_catchpoints() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("bp-plan-874-note", "plan", PLAN_FIXTURE).await;
    let launch = json!({ "binary": root.join("plan") });
    let first = tool(&state, "launch", launch.clone()).await;
    assert!(
        first.get("breakpoints_note").is_none(),
        "nothing kept yet: {first}"
    );
    tool(&state, "set_breakpoint", json!({ "addr": "work" })).await;
    // libc is mapped once the target runs.
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "libc.so.6!getpid" }),
    )
    .await;
    let catch = tool(
        &state,
        "catch_syscall",
        json!({ "names": ["write"], "action": "log" }),
    )
    .await;
    tool(&state, "reset", json!({})).await;

    let second = tool(&state, "launch", launch.clone()).await;
    assert_eq!(launch_rows(&second).len(), 3, "{second}");
    let note = text(&second["breakpoints_note"]);
    // The library spec is unresolved at the exec stop: not counted as planted.
    let want = format!(
        "2 kept specs from earlier runs planted: 1 breakpoint and 1 syscall catchpoint ({} syscall:write)",
        text(&catch["plan_id"])
    );
    assert!(note.starts_with(&want), "{second}");
    assert!(note.contains("breakpoints:\"none\""), "{note}");
    assert!(note.contains("remove_breakpoint {plan_id}"), "{note}");
    // Kept by default: the catchpoint logs this run's write.
    let write = row_of(&launch_rows(&second), "syscall:write").clone();
    assert_eq!(write["status"], "planted", "{second}");
    let work = row_of(&launch_rows(&second), "work").clone();
    tool(&state, "remove_breakpoint", json!({ "id": work["id"] })).await;
    let exiting = tool(&state, "continue", json!({})).await;
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    let log = tool(&state, "hit_log", json!({ "breakpoint_id": write["id"] })).await;
    assert!(!log["rows"].as_array().unwrap().is_empty(), "{log}");
    tool(&state, "reset", json!({})).await;

    let none = tool(
        &state,
        "launch",
        json!({ "binary": root.join("plan"), "breakpoints": "none" }),
    )
    .await;
    assert!(none.get("breakpoints_note").is_none(), "{none}");
    tool(&state, "reset", json!({})).await;
}

/// #874, 3: a condition set again with other spacing is the same spec: one entry, one
/// breakpoint planted by the relaunch, one log row per matching hit. The same for a
/// catchpoint's condition.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_condition_spaced_differently_is_one_spec() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("bp-plan-874-cond", "plan", PLAN_FIXTURE).await;
    let launch = json!({ "binary": root.join("plan") });
    tool(&state, "launch", launch.clone()).await;
    let a = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "work", "condition": "rdi==1", "action": "log" }),
    )
    .await;
    let b = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "work", "condition": "  rdi  ==  1 ", "action": "log" }),
    )
    .await;
    assert_eq!(a["plan_id"], b["plan_id"], "one spec: {a} {b}");
    let c = tool(
        &state,
        "catch_syscall",
        json!({ "names": ["write"], "condition": "arg0==1", "action": "log" }),
    )
    .await;
    let d = tool(
        &state,
        "catch_syscall",
        json!({ "names": ["write"], "condition": " arg0 == 1 ", "action": "log" }),
    )
    .await;
    assert_eq!(c["plan_id"], d["plan_id"], "one spec: {c} {d}");
    // A different condition is still another spec.
    let other = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "work", "condition": "rdi == 2", "action": "log" }),
    )
    .await;
    assert_ne!(other["plan_id"], a["plan_id"], "{other}");
    tool(&state, "remove_breakpoint", json!({ "id": other["id"] })).await;
    tool(&state, "reset", json!({})).await;

    let second = tool(&state, "launch", launch.clone()).await;
    let rows = launch_rows(&second);
    assert_eq!(rows.len(), 2, "{second}");
    let work = row_of(&rows, "work").clone();
    assert_eq!(work["status"], "planted", "{second}");
    let exiting = tool(&state, "continue", json!({})).await;
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    let listed = tool(&state, "list_breakpoints", json!({})).await;
    assert_eq!(
        listed["breakpoints"].as_array().map(Vec::len),
        Some(1),
        "{listed}"
    );
    // work(1) is the one call with rdi == 1: logged once, not once per entry.
    let log = tool(&state, "hit_log", json!({ "breakpoint_id": work["id"] })).await;
    assert_eq!(log["rows"].as_array().map(Vec::len), Some(1), "{log}");
    tool(&state, "reset", json!({})).await;
}

/// #874, 4: a plan id is `plan:` and plain digits, as `plan_id` or as an `id` string;
/// a signed or zero-padded one drops nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_ids_are_plain_digits_only() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("bp-plan-874-ids", "plan", PLAN_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": root.join("plan") })).await;
    let set = tool(&state, "set_breakpoint", json!({ "addr": "work" })).await;
    let plan = text(&set["plan_id"]).to_string();
    let n = &plan["plan:".len()..];
    for bad in [
        format!("plan:+{n}"),
        format!("plan:0{n}"),
        format!("plan: {n}"),
    ] {
        for key in ["plan_id", "id"] {
            let err = call_tool("remove_breakpoint", json!({ key: bad }), &state)
                .await
                .expect_err("not a plan id");
            assert!(
                format!("{err:#}").contains("plan_id is a kept spec's id"),
                "{key} {bad}: {err:#}"
            );
        }
    }
    let listed = tool(&state, "list_breakpoints", json!({})).await;
    assert_eq!(
        listed["breakpoints"][0]["plan_id"],
        plan.as_str(),
        "kept: {listed}"
    );
    let dropped = tool(&state, "remove_breakpoint", json!({ "plan_id": plan })).await;
    assert_eq!(dropped["spec_dropped"], "work", "{dropped}");
    tool(&state, "reset", json!({})).await;
}

/// #874, 5: `id` and `plan_id` together are refused and neither is acted on; a null
/// beside the other is no value.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_breakpoint_refuses_id_and_plan_id_together() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("bp-plan-874-both", "plan", PLAN_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": root.join("plan") })).await;
    let set = tool(&state, "set_breakpoint", json!({ "addr": "work" })).await;
    let plan = text(&set["plan_id"]).to_string();
    let err = call_tool(
        "remove_breakpoint",
        json!({ "plan_id": plan, "id": set["id"] }),
        &state,
    )
    .await
    .expect_err("both refused");
    assert!(format!("{err:#}").contains("not both"), "{err:#}");
    let listed = tool(&state, "list_breakpoints", json!({})).await;
    assert_eq!(
        listed["breakpoints"].as_array().map(Vec::len),
        Some(1),
        "nothing removed: {listed}"
    );
    assert_eq!(
        listed["breakpoints"][0]["plan_id"],
        plan.as_str(),
        "{listed}"
    );
    let err = call_tool(
        "remove_breakpoint",
        json!({ "plan_id": "plan:999", "id": set["id"] }),
        &state,
    )
    .await
    .expect_err("both refused, whichever is wrong");
    assert!(format!("{err:#}").contains("not both"), "{err:#}");
    let dropped = tool(
        &state,
        "remove_breakpoint",
        json!({ "plan_id": plan, "id": null }),
    )
    .await;
    assert_eq!(dropped["spec_dropped"], "work", "{dropped}");
    assert_eq!(dropped["removed"], json!([set["id"]]), "{dropped}");
    tool(&state, "reset", json!({})).await;
}

/// #891, 1: a claim answers with the condition as the planted breakpoint and its kept
/// spec store it, not as the caller spelled it, and says the spelling was matched; the
/// same for a catchpoint. A claim spelled as stored adds no such note.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_echoes_the_stored_condition() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("bp-plan-891-echo", "plan", PLAN_FIXTURE).await;
    let launch = json!({ "binary": root.join("plan") });
    tool(&state, "launch", launch.clone()).await;
    let bp = json!({ "addr": "work", "condition": "rdi==1", "action": "log" });
    let set = tool(&state, "set_breakpoint", bp.clone()).await;
    assert_eq!(set["condition"], "rdi==1", "{set}");
    let catch = json!({ "names": ["write"], "condition": "arg0==1", "action": "log" });
    tool(&state, "catch_syscall", catch.clone()).await;
    tool(&state, "reset", json!({})).await;

    // Spelled differently: matched, answered with the stored text.
    tool(&state, "launch", launch.clone()).await;
    let again = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "work", "condition": "  rdi  ==  1 ", "action": "log" }),
    )
    .await;
    assert_eq!(again["replanted_by_launch"], true, "{again}");
    assert_eq!(again["condition"], "rdi==1", "stored text: {again}");
    assert!(
        text(&again["note"]).contains("condition `rdi  ==  1` matched the kept spec's `rdi==1`"),
        "{again}"
    );
    let caught = tool(
        &state,
        "catch_syscall",
        json!({ "names": ["write"], "condition": " arg0 == 1 ", "action": "log" }),
    )
    .await;
    assert_eq!(caught["replanted_by_launch"], true, "{caught}");
    assert_eq!(caught["condition"], "arg0==1", "stored text: {caught}");
    assert!(
        text(&caught["note"]).contains("condition `arg0 == 1` matched the kept spec's `arg0==1`"),
        "{caught}"
    );
    // What list_breakpoints shows is what the claims answered.
    let listed = tool(&state, "list_breakpoints", json!({})).await;
    assert_eq!(
        listed["breakpoints"][0]["condition"], again["condition"],
        "{listed}"
    );
    assert_eq!(
        listed["syscall_catches"][0]["condition"], caught["condition"],
        "{listed}"
    );
    tool(&state, "reset", json!({})).await;

    // Spelled as stored: no extra note.
    tool(&state, "launch", launch.clone()).await;
    let same = tool(&state, "set_breakpoint", bp).await;
    assert_eq!(same["replanted_by_launch"], true, "{same}");
    assert_eq!(same["condition"], "rdi==1", "{same}");
    assert!(!text(&same["note"]).contains("matched"), "{same}");
    let same = tool(&state, "catch_syscall", catch).await;
    assert_eq!(same["replanted_by_launch"], true, "{same}");
    assert!(!text(&same["note"]).contains("matched"), "{same}");
    tool(&state, "reset", json!({})).await;
}

/// #891, 2: a spelling that does not compile, though spaced as a valid kept one
/// (`plan !g_flag` for `plan!g_flag`), is refused as on a first set, not claimed: the
/// planted breakpoint or catchpoint stays unclaimed, and the valid spelling still
/// claims it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_condition_never_claims_a_kept_spec() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("bp-plan-891-invalid", "plan", PLAN_FIXTURE).await;
    let launch = json!({ "binary": root.join("plan") });
    let valid = "plan!g_flag == 0";
    let invalid = [
        "plan !g_flag == 0",
        "plan! g_flag == 0",
        "plan ! g_flag == 0",
    ];
    tool(&state, "launch", launch.clone()).await;
    // Refused on a first set: nothing kept to match.
    for bad in invalid {
        call_tool(
            "set_breakpoint",
            json!({ "addr": "work", "condition": bad, "action": "log" }),
            &state,
        )
        .await
        .expect_err(bad);
        call_tool(
            "catch_syscall",
            json!({ "names": ["write"], "condition": bad, "action": "log" }),
            &state,
        )
        .await
        .expect_err(bad);
    }
    tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "work", "condition": valid, "action": "log" }),
    )
    .await;
    tool(
        &state,
        "catch_syscall",
        json!({ "names": ["write"], "condition": valid, "action": "log" }),
    )
    .await;
    tool(&state, "reset", json!({})).await;

    let second = tool(&state, "launch", launch.clone()).await;
    assert_eq!(launch_rows(&second).len(), 2, "{second}");
    for bad in invalid {
        let err = call_tool(
            "set_breakpoint",
            json!({ "addr": "work", "condition": bad, "action": "log" }),
            &state,
        )
        .await
        .expect_err(&format!("{bad} claimed the kept `{valid}`"));
        assert!(format!("{err:#}").contains("condition"), "{bad}: {err:#}");
        let err = call_tool(
            "catch_syscall",
            json!({ "names": ["write"], "condition": bad, "action": "log" }),
            &state,
        )
        .await
        .expect_err(&format!("{bad} claimed the kept catchpoint `{valid}`"));
        assert!(format!("{err:#}").contains("condition"), "{bad}: {err:#}");
    }
    let listed = tool(&state, "list_breakpoints", json!({})).await;
    assert_eq!(
        listed["breakpoints"].as_array().map(Vec::len),
        Some(1),
        "only the launch's: {listed}"
    );
    assert_eq!(
        listed["syscall_catches"].as_array().map(Vec::len),
        Some(1),
        "only the launch's: {listed}"
    );
    // Still unclaimed: the valid spelling claims both.
    let bp = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "work", "condition": valid, "action": "log" }),
    )
    .await;
    assert_eq!(bp["replanted_by_launch"], true, "{bp}");
    let catch = tool(
        &state,
        "catch_syscall",
        json!({ "names": ["write"], "condition": valid, "action": "log" }),
    )
    .await;
    assert_eq!(catch["replanted_by_launch"], true, "{catch}");
    tool(&state, "reset", json!({})).await;
}

/// #891, 3: an `id` that is no runtime id is invalid, not missing; a missing or null
/// one is still "required".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_breakpoint_says_invalid_id() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("bp-plan-891-id", "plan", PLAN_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": root.join("plan") })).await;
    let set = tool(&state, "set_breakpoint", json!({ "addr": "work" })).await;
    for bad in [
        json!(-1),
        json!(1.5),
        json!(true),
        json!([1]),
        json!({ "id": 1 }),
    ] {
        let err = call_tool("remove_breakpoint", json!({ "id": bad }), &state)
            .await
            .expect_err("invalid");
        assert!(
            format!("{err:#}").contains(&format!("invalid id {bad}")),
            "{bad}: {err:#}"
        );
    }
    for missing in [json!({}), json!({ "id": null })] {
        let err = call_tool("remove_breakpoint", missing.clone(), &state)
            .await
            .expect_err("missing");
        assert!(
            format!("{err:#}").contains("required"),
            "{missing}: {err:#}"
        );
    }
    let listed = tool(&state, "list_breakpoints", json!({})).await;
    assert_eq!(
        listed["breakpoints"].as_array().map(Vec::len),
        Some(1),
        "nothing removed: {listed}"
    );
    let removed = tool(&state, "remove_breakpoint", json!({ "id": set["id"] })).await;
    assert_eq!(removed["ok"], true, "{removed}");
    tool(&state, "reset", json!({})).await;
}
