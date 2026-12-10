// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `dirty_pages`: the pages a run wrote, from soft-dirty bits (#502).

use super::*;

const DIRTY_FIXTURE: &str = r#"#include <stdlib.h>
#include <string.h>
struct obj { long a[8]; };
int g_state = 7;
char g_quiet[3 * 4096];
struct obj *g_obj;
__attribute__((noinline)) void checkpoint(int n) { __asm__ volatile("" ::: "memory"); }
__attribute__((noinline)) void touch(struct obj *o) { o->a[3] = 42; g_state = 99; }
int main(void) {
    g_obj = malloc(sizeof *g_obj);
    memset(g_obj, 0, sizeof *g_obj);
    checkpoint(1);
    touch(g_obj);
    checkpoint(2);
    return 0;
}
"#;

const PAGE: u64 = 4096;

fn ranges_of(report: &Value) -> Vec<(u64, u64)> {
    let parse = |v: &Value| u64::from_str_radix(text(v).trim_start_matches("0x"), 16).unwrap();
    report["regions"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|r| r["ranges"].as_array().unwrap().iter())
        .map(|r| (parse(&r["start_hex"]), parse(&r["end_hex"])))
        .collect()
}

/// The range row holding `addr`.
fn range_at(report: &Value, addr: u64) -> Option<Value> {
    let parse = |v: &Value| u64::from_str_radix(text(v).trim_start_matches("0x"), 16).unwrap();
    report["regions"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|r| r["ranges"].as_array().unwrap().iter())
        .find(|r| parse(&r["start_hex"]) <= addr && addr < parse(&r["end_hex"]))
        .cloned()
}

/// Arm at one stop, continue over a call that writes one heap object and one global:
/// the report lists the heap page and the `.data` page naming `g_state`, with byte diffs;
/// a page only Petard wrote is left out and a page both wrote is `also_petard`; the
/// pagemap fallback finds the same pages as the method `auto` picked; a re-arm starts
/// clean; after the exit the report says the target is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dirty_pages_finds_heap_and_global_writes_of_one_call() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("dirty-pages");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("dirty.c"), DIRTY_FIXTURE).unwrap();
    let status = std::process::Command::new("gcc")
        .args(["-O0", "-g", "-o", "dirty", "dirty.c"])
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success());
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    tool(
        &state,
        "launch",
        json!({ "binary": root.join("dirty"), "stop_at_exit": "never" }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");

    // Not armed yet.
    let err = call_tool("dirty_pages", json!({}), &state)
        .await
        .expect_err("not armed");
    assert!(err.to_string().contains("not armed"), "{err:#}");

    let armed = tool(&state, "dirty_pages", json!({ "arm": true, "diff": true })).await;
    if armed["supported"] == false {
        eprintln!("soft-dirty unsupported on this kernel, skipped: {armed}");
        return;
    }
    assert_eq!(armed["armed"], true, "{armed}");
    let method = text(&armed["method"]).to_string();
    assert!(method == "pagemap" || method == "pagemap_scan", "{armed}");
    assert!(armed["diff_copy"]["bytes"].as_u64().unwrap() > 0, "{armed}");

    let addr_of = |v: &Value| v["addr"].as_u64().unwrap();
    let g_state = addr_of(&tool(&state, "lookup_symbol", json!({ "query": "g_state" })).await);
    let g_quiet = addr_of(&tool(&state, "lookup_symbol", json!({ "query": "g_quiet" })).await);
    let ptr = tool(&state, "read_memory", json!({ "addr": "g_obj", "len": 8 })).await;
    let obj = u64::from_le_bytes(
        hex::decode(text(&ptr["data_hex"])).unwrap()[..8]
            .try_into()
            .unwrap(),
    );
    // Petard alone writes a .bss page the program never touches, and the heap object's
    // first field, on the page the program writes too.
    let quiet_page = (g_quiet + PAGE) / PAGE * PAGE;
    tool(
        &state,
        "write_memory",
        json!({ "addr": quiet_page + 16, "data": "ff" }),
    )
    .await;
    tool(&state, "write_memory", json!({ "addr": obj, "data": "01" })).await;

    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let report = tool(&state, "dirty_pages", json!({})).await;
    assert_eq!(report["method"], method.as_str(), "{report}");

    let heap = range_at(&report, obj).unwrap_or_else(|| panic!("heap page missing: {report}"));
    assert_eq!(heap["class"], "heap", "{report}");
    assert_eq!(heap["also_petard"], true, "{report}");
    let data =
        range_at(&report, g_state).unwrap_or_else(|| panic!("g_state page missing: {report}"));
    assert_eq!(data["class"], "module", "{report}");
    assert!(
        data["sections"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s == ".data"),
        "{report}"
    );
    assert!(
        data["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s == "g_state"),
        "{report}"
    );
    assert!(data.get("also_petard").is_none(), "{report}");
    assert!(
        range_at(&report, quiet_page).is_none(),
        "the page only Petard wrote is left out: {report}"
    );
    assert!(
        report["petard_only_pages"].as_u64().unwrap() >= 1,
        "{report}"
    );
    assert!(report["total_pages"].as_u64().unwrap() >= 2, "{report}");

    // Byte diffs against the arm-time copy.
    let diff = report["diff"].as_array().expect("diff rows");
    let row_at = |addr: u64| {
        diff.iter()
            .find(|r| r["addr_hex"] == format!("0x{addr:x}"))
            .unwrap_or_else(|| panic!("no diff row at 0x{addr:x}: {report}"))
    };
    let state_row = row_at(g_state);
    assert_eq!(state_row["old_hex"], "07", "{state_row}");
    assert_eq!(state_row["new_hex"], "63", "{state_row}");
    let field = row_at(obj + 24);
    assert_eq!(field["new_hex"], "2a", "{field}");
    // Petard's own byte shows too: it is written memory.
    assert_eq!(row_at(obj)["new_hex"], "01");

    // The pagemap fallback reads the same pages.
    let fallback = tool(
        &state,
        "dirty_pages",
        json!({ "method": "pagemap", "diff": false }),
    )
    .await;
    assert_eq!(fallback["method"], "pagemap");
    assert_eq!(ranges_of(&fallback), ranges_of(&report), "{fallback}");
    assert!(fallback.get("diff").is_none());

    // A re-arm starts a clean interval: nothing ran since.
    let rearmed = tool(&state, "dirty_pages", json!({ "rearm": true })).await;
    assert!(rearmed["rearmed"].as_u64().unwrap() > report["since_epoch"].as_u64().unwrap());
    let empty = tool(&state, "dirty_pages", json!({})).await;
    assert_eq!(empty["total_pages"], 0, "{empty}");

    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");
    let err = call_tool("dirty_pages", json!({}), &state)
        .await
        .expect_err("target exited");
    assert!(err.to_string().contains("exited"), "{err:#}");
}
