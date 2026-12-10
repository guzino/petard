// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `launch {memory_profile}` (#506): strict and deterministic.

use super::*;

/// Frees a 64-byte buffer filled with 0x11, then reads 8 bytes of it at offset 32 (past
/// the allocator's free-list pointers) and prints them, with `LC_ALL`, `TZ` and the
/// `KEEP` variable the caller passes.
const PROFILE_FIXTURE: &str = r#"#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static const char *var(const char *name) {
    const char *v = getenv(name);
    return v ? v : "-";
}

int main(void) {
    unsigned char *volatile p = malloc(64);
    memset(p, 0x11, 64);
    free(p);
    /* Read before stdio's first malloc, which can take the chunk back. */
    unsigned char seen[8];
    for (int i = 0; i < 8; i++) seen[i] = p[32 + i];
    printf("freed:");
    for (int i = 0; i < 8; i++) printf(" %02x", seen[i]);
    printf("\nLC_ALL=%s TZ=%s KEEP=%s\n", var("LC_ALL"), var("TZ"), var("KEEP"));
    return 0;
}
"#;

/// The start of the binary's lowest mapping in a launch result.
fn load_base(launched: &Value) -> u64 {
    launched["maps"]
        .as_array()
        .expect("maps")
        .iter()
        .filter(|m| m["path"].as_str().is_some_and(|p| p.ends_with("/pmem")))
        .filter_map(|m| m["start"].as_u64())
        .min()
        .unwrap_or_else(|| panic!("binary mapped: {launched}"))
}

/// Launch with `args`, run to the end: the launch result and the target's stdout.
async fn run(state: &Arc<Mutex<AppState>>, args: Value) -> (Value, String) {
    let launched = tool(state, "launch", args).await;
    loop {
        let stop = tool(state, "continue", json!({ "timeout_ms": 10000 })).await;
        match stop["stop_reason"]["kind"].as_str() {
            Some("exiting") => continue,
            Some("exited") => break,
            _ => panic!("unexpected stop: {stop}"),
        }
    }
    let out = tool(state, "read_output", json!({})).await;
    let stdout = out["stdout"]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    (launched, stdout)
}

// #506: `deterministic` launches see the same load base, LC_ALL=C and TZ=UTC (a caller's
// own variable kept), and refuse aslr: true; `strict` makes a read of freed memory see
// glibc's 0xa5 fill and lists the tunables; both are echoed and kept on the IR process
// node, and attach refuses a profile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_profiles_disable_aslr_and_perturb_freed_memory() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-506-profiles", "pmem", PROFILE_FIXTURE).await;

    // Without a profile: the freed bytes are still the program's, no locale or zone set.
    let plain = json!({ "binary": "pmem", "env": { "KEEP": "1" } });
    let (launched, out) = run(&state, plain).await;
    assert_eq!(launched["profile"]["name"], "default", "{launched}");
    assert!(out.starts_with("freed: 11 11 11 11"), "{out}");
    assert!(out.contains("KEEP=1"), "{out}");

    // deterministic, twice: the same load base, the locale and zone set, KEEP kept.
    let det =
        json!({ "binary": "pmem", "env": { "KEEP": "1" }, "memory_profile": "deterministic" });
    let (first, out) = run(&state, det.clone()).await;
    assert!(out.contains("LC_ALL=C TZ=UTC KEEP=1"), "{out}");
    let profile = &first["profile"];
    assert_eq!(profile["name"], "deterministic", "{first}");
    assert_eq!(profile["aslr"], "off", "{first}");
    assert_eq!(
        profile["env_applied"],
        json!({ "LC_ALL": "C", "TZ": "UTC" }),
        "{first}"
    );
    let (second, _) = run(&state, det).await;
    assert_eq!(load_base(&first), load_base(&second));
    // A caller's TZ wins.
    let paris = json!({ "binary": "pmem", "env": { "TZ": "Europe/Paris" }, "memory_profile": ["deterministic"] });
    let (_, out) = run(&state, paris).await;
    assert!(out.contains("LC_ALL=C TZ=Europe/Paris"), "{out}");

    // deterministic keeps ASLR off: aslr: true is refused, naming both.
    let both = json!({ "binary": "pmem", "aslr": true, "memory_profile": "deterministic" });
    let err = call_tool("launch", both, &state)
        .await
        .expect_err("deterministic with aslr: true");
    let err = format!("{err:#}");
    assert!(
        err.contains("deterministic") && err.contains("aslr"),
        "{err}"
    );

    // strict: the freed bytes read back as glibc's 0xa5; the tunables are listed.
    let strict = json!({
        "binary": "pmem",
        "env": { "KEEP": "1" },
        "memory_profile": ["strict", "deterministic"],
    });
    let launched = tool(&state, "launch", strict).await;
    let profile = &launched["profile"];
    assert_eq!(profile["name"], "strict+deterministic", "{launched}");
    let tunables = profile["env_applied"]["GLIBC_TUNABLES"]
        .as_str()
        .unwrap_or_default();
    for t in [
        "glibc.malloc.perturb=165",
        "glibc.malloc.tcache_count=0",
        "glibc.malloc.check=3",
    ] {
        assert!(tunables.contains(t), "{launched}");
    }
    let snapshot = tool(&state, "snapshot_ir", json!({})).await;
    let active = snapshot["active_process_id"]
        .as_str()
        .expect("active process");
    let process = Some(&snapshot["nodes"][active])
        .filter(|n| n["props"]["memory_profile"].is_object())
        .unwrap_or_else(|| panic!("process node with memory_profile: {snapshot}"));
    assert_eq!(
        process["props"]["memory_profile"]["name"],
        "strict+deterministic"
    );
    loop {
        let stop = tool(&state, "continue", json!({ "timeout_ms": 10000 })).await;
        if stop["stop_reason"]["kind"] == "exited" {
            break;
        }
    }
    let out = tool(&state, "read_output", json!({})).await;
    let out = out["stdout"]["text"].as_str().unwrap_or_default();
    assert!(out.starts_with("freed: a5 a5 a5 a5 a5 a5 a5 a5"), "{out}");
    assert!(out.contains("KEEP=1"), "{out}");

    // A caller's MALLOC_PERTURB_ wins over strict's fill: the freed bytes read back as
    // its 0x07, not 0xa5 (a perturb tunable would beat the variable in glibc 2.36).
    let own = json!({
        "binary": "pmem",
        "env": { "MALLOC_PERTURB_": "7" },
        "memory_profile": "strict",
    });
    let (launched, out) = run(&state, own).await;
    assert!(out.starts_with("freed: 07 07 07 07 07 07 07 07"), "{out}");
    let applied = &launched["profile"]["env_applied"];
    assert!(applied.get("MALLOC_PERTURB_").is_none(), "{launched}");
    assert!(
        !applied["GLIBC_TUNABLES"]
            .as_str()
            .unwrap_or_default()
            .contains("perturb"),
        "{launched}"
    );

    // attach cannot apply a profile.
    let me = std::process::id();
    let err = call_tool(
        "attach",
        json!({ "pid": me, "memory_profile": "strict" }),
        &state,
    )
    .await
    .expect_err("attach with a profile");
    assert!(format!("{err:#}").contains("memory_profile applies only to launch"));
}
