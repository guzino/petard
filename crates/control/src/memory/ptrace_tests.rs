// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Linux ptrace integration for `/api/memory/*` against the `memfixture` target.
//! Needs gcc and ptrace (run inside the Docker test container).

use crate::host_routes::HostRoutes;
use crate::mcp::{call_tool, AppState};
use crate::review::test_support::scratch;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

/// How long a memory route may take while a `continue` holds the session, in the
/// normal tests: generous for a loaded CI runner (#892). A route that waited for the
/// session would wait for as long as the `continue` runs, until the test interrupts it.
const ROUTE_BOUND: Duration = Duration::from_secs(3);

/// Builds `targets/memfixture` with `-no-pie` into `dir`.
pub(crate) fn build_memfixture(dir: &Path) -> PathBuf {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../targets/memfixture/memfixture.c");
    let out = dir.join("memfixture");
    let status = std::process::Command::new("gcc")
        .args(["-O0", "-g", "-fno-omit-frame-pointer", "-no-pie", "-o"])
        .arg(&out)
        .arg(&src)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success(), "memfixture build failed");
    out
}

fn read_manifest(path: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn addr(v: &Value) -> Option<u64> {
    u64::from_str_radix(v.as_str()?.strip_prefix("0x")?, 16).ok()
}

async fn wait_manifest(path: &Path, ready: impl Fn(&Value) -> bool) -> Value {
    let t = Instant::now();
    loop {
        if let Some(m) = read_manifest(path).filter(|m| ready(m)) {
            return m;
        }
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "manifest {} never ready",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn get(addr: &str, path: &str) -> (u16, Value, Duration) {
    let t = Instant::now();
    let mut sock = TcpStream::connect(addr).await.unwrap();
    let head = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    sock.write_all(head.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    sock.read_to_end(&mut raw).await.unwrap();
    let took = t.elapsed();
    let text = String::from_utf8_lossy(&raw);
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = text
        .split_once("\r\n\r\n")
        .and_then(|(_, b)| serde_json::from_str(b).ok())
        .unwrap_or(Value::Null);
    (status, body, took)
}

async fn post(addr: &str, path: &str, body: Value) -> (u16, Value, Duration) {
    let t = Instant::now();
    let mut sock = TcpStream::connect(addr).await.unwrap();
    let body = body.to_string();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    sock.write_all(head.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    sock.read_to_end(&mut raw).await.unwrap();
    let took = t.elapsed();
    let text = String::from_utf8_lossy(&raw);
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = text
        .split_once("\r\n\r\n")
        .and_then(|(_, b)| serde_json::from_str(b).ok())
        .unwrap_or(Value::Null);
    (status, body, took)
}

fn le_u64(hex_str: &Value) -> u64 {
    let bytes = hex::decode(hex_str.as_str().unwrap()).unwrap();
    let mut arr = [0u8; 8];
    arr.copy_from_slice(&bytes[..8]);
    u64::from_le_bytes(arr)
}

fn region_at(maps: &Value, a: u64) -> Option<Value> {
    maps["regions"].as_array()?.iter().find_map(|r| {
        let (s, e) = (r["start"].as_u64()?, r["end"].as_u64()?);
        (s <= a && a < e).then(|| r.clone())
    })
}

async fn start_continue(
    state: &Arc<Mutex<AppState>>,
    gate: &crate::debug::InterruptGate,
    pid: i32,
) -> tokio::task::JoinHandle<anyhow::Result<Value>> {
    let st = Arc::clone(state);
    let cont = tokio::spawn(async move { call_tool("continue", json!({}), &st).await });
    let t = Instant::now();
    while gate.running_pid() != Some(pid) {
        assert!(
            t.elapsed() < Duration::from_secs(2),
            "continue never started"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    cont
}

async fn interrupt(
    gate: &crate::debug::InterruptGate,
    cont: tokio::task::JoinHandle<anyhow::Result<Value>>,
) -> Value {
    assert!(gate.interrupt().unwrap().was_running);
    tokio::time::timeout(Duration::from_secs(2), cont)
        .await
        .expect("continue returned")
        .unwrap()
        .expect("continue ok")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_routes_stay_live_during_continue_and_track_maps_across_stops() {
    memory_routes_stay_live_during_continue_and_track_maps_across_stops_with(ROUTE_BOUND).await;
}

/// The same with the tight bound (#892). Ignored: wall-clock latency is only
/// meaningful without other tests competing for the CPUs. On an idle Linux machine:
/// `cargo test -p petard-control -- --ignored --test-threads=1 memory_routes_stay_live_during_continue_and_track_maps_across_stops_is_tight`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "latency check: run alone on an idle machine (#892)"]
async fn memory_routes_stay_live_during_continue_and_track_maps_across_stops_is_tight_on_an_idle_machine(
) {
    memory_routes_stay_live_during_continue_and_track_maps_across_stops_with(
        Duration::from_millis(200),
    )
    .await;
}

/// Memory routes answer within `quick` while a `continue` holds the session.
async fn memory_routes_stay_live_during_continue_and_track_maps_across_stops_with(quick: Duration) {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("memory-ptrace");
    let fixture = build_memfixture(&base);
    let statics = base.join("static.json");
    assert!(std::process::Command::new(&fixture)
        .arg("--manifest-static")
        .arg(&statics)
        .status()
        .unwrap()
        .success());
    let g_release = addr(&read_manifest(&statics).unwrap()["globals"]["g_release"]).unwrap();
    assert!(
        g_release < 0x1000_0000,
        "-no-pie keeps globals low: 0x{g_release:x}"
    );

    let state = Arc::new(Mutex::new(AppState::new(
        base.join("workspace"),
        base.join("review"),
    )));
    let (bus, gate, memory) = {
        let app = state.lock().await;
        (
            Arc::new(app.events.clone()),
            app.session.interrupt_gate(),
            app.session.memory_view(),
        )
    };
    let mut ws = bus.subscribe();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http = listener.local_addr().unwrap().to_string();
    tokio::spawn(crate::surface::serve_listener(
        listener,
        Arc::clone(&bus),
        base.join("review"),
        Arc::clone(&state),
        Arc::new(HostRoutes::new(Arc::clone(&gate), None)),
        memory,
        Arc::from("{}"),
    ));

    let manifest = base.join("manifest.json");
    let fixture_bin = fixture.to_string_lossy().to_string();
    let launch = |m: &Path| json!({ "binary": fixture_bin, "args": [m.to_string_lossy()], "env": { "MEMFIXTURE_MAX_S": "60" } });
    let a = call_tool("launch", launch(&manifest), &state)
        .await
        .unwrap()["pid"]
        .as_i64()
        .unwrap() as i32;
    let b = call_tool("launch", launch(&base.join("manifest-b.json")), &state)
        .await
        .unwrap()["pid"]
        .as_i64()
        .unwrap() as i32;
    let ta = format!("pid:{a}");

    // Explicit addressing: reading A never moves the agent off B.
    let (s, regs, _) = get(&http, &format!("/api/memory/regs?target={ta}")).await;
    assert_eq!(s, 200, "{regs}");
    assert_eq!(regs["tid"], a);
    assert!(regs["regs"]["rip"].as_u64().is_some());
    let roster = call_tool("list_targets", json!({}), &state).await.unwrap();
    assert_eq!(
        roster["active_pid"], b,
        "memory reads must not select_target"
    );
    call_tool("select_target", json!({ "pid": a }), &state)
        .await
        .unwrap();

    let (s, targets, _) = get(&http, "/api/memory/targets").await;
    assert_eq!(s, 200);
    assert_eq!(targets["schema"], 1);
    let ra = targets["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["target_id"] == ta)
        .cloned()
        .unwrap();
    assert_eq!(
        (ra["state"].as_str(), ra["epoch"].as_u64()),
        (Some("stopped"), Some(0))
    );
    assert_eq!(ra["program"], "memfixture");

    // D1: the agent's continue holds AppState; memory routes must not wait on it.
    let cont = start_continue(&state, &gate, a).await;
    let m1 = wait_manifest(&manifest, |m| m["dynamic"]["big_reserve"].is_string()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    for path in [
        "/api/memory/targets".to_string(),
        format!("/api/memory/maps?target={ta}"),
        format!("/api/memory/regs?target={ta}"),
    ] {
        let (s, body, took) = get(&http, &path).await;
        eprintln!("{path} during continue: {took:?} -> {s}");
        assert!(took < quick, "{path} took {took:?}");
        if path.contains("/regs") {
            assert_eq!((s, body["reason"].as_str()), (409, Some("running")));
        } else {
            assert_eq!(s, 200, "{body}");
        }
        if path.contains("/maps") {
            assert_eq!(
                (body["state"].as_str(), body["fresh"].as_bool()),
                (Some("running"), Some(false))
            );
            assert_eq!(body["epoch"], 1);
        }
    }
    let stopped = interrupt(&gate, cont).await;
    assert_eq!(stopped["stop_reason"]["kind"], "interrupted");

    let (_, maps, _) = get(&http, &format!("/api/memory/maps?target={ta}&limit=2048")).await;
    assert_eq!(
        (maps["state"].as_str(), maps["fresh"].as_bool()),
        (Some("stopped"), Some(true))
    );
    let dynm = &m1["dynamic"];
    let big =
        region_at(&maps, addr(&dynm["big_reserve"]).unwrap()).expect("1 GiB reservation mapped");
    assert!(big["size"].as_u64().unwrap() >= 1 << 30, "{big}");
    let hole =
        region_at(&maps, addr(&dynm["hole_none_page"]).unwrap()).expect("PROT_NONE page mapped");
    assert_eq!(hole["perms"], "---p");
    if let Some(rwx) = addr(&dynm["rwx_page"]) {
        assert_eq!(region_at(&maps, rwx).unwrap()["rwx"], true);
    }
    assert!(
        region_at(&maps, addr(&dynm["dangling"]).unwrap()).is_none(),
        "dangling points at no region"
    );
    assert!(region_at(&maps, addr(&dynm["node_a"]).unwrap()).unwrap()["group"] == "[heap]");
    let hash_before = maps["hash"].as_str().unwrap().to_string();

    // Release phase 1: the fixture mallocs 256 MiB, which must show on the next stop.
    call_tool(
        "write_memory",
        json!({ "addr": g_release, "data": "01000000" }),
        &state,
    )
    .await
    .unwrap();
    let (_, t, _) = get(&http, "/api/memory/targets").await;
    let ra = t["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["target_id"] == ta)
        .cloned()
        .unwrap();
    assert_eq!(ra["write_seq"], 1);
    let cont = start_continue(&state, &gate, a).await;
    let m2 = wait_manifest(&manifest, |m| m["dynamic"]["grown_block"].is_string()).await;
    let grown = addr(&m2["dynamic"]["grown_block"]).unwrap();
    interrupt(&gate, cont).await;
    let (_, maps2, _) = get(&http, &format!("/api/memory/maps?target={ta}&limit=2048")).await;
    assert_ne!(maps2["hash"], hash_before);
    assert_eq!(maps2["epoch"], 2);
    let r = region_at(&maps2, grown).expect("malloc'd block visible on the next stop");
    assert!(r["size"].as_u64().unwrap() >= 256 << 20, "{r}");
    let (_, unchanged, _) = get(
        &http,
        &format!(
            "/api/memory/maps?target={ta}&since_hash={}",
            maps2["hash"].as_str().unwrap()
        ),
    )
    .await;
    assert_eq!(unchanged["unchanged"], true);

    // Release phase 2: the fixture exits; its map stays browsable.
    call_tool(
        "write_memory",
        json!({ "addr": g_release, "data": "02000000" }),
        &state,
    )
    .await
    .unwrap();
    let out = call_tool("continue", json!({}), &state).await.unwrap();
    assert_eq!(out["stop_reason"]["kind"], "exiting", "{out}");
    let out = call_tool("continue", json!({}), &state).await.unwrap();
    assert_eq!(
        (
            out["stop_reason"]["kind"].as_str(),
            out["stop_reason"]["exit_code"].as_i64()
        ),
        (Some("exited"), Some(0))
    );
    let (_, t, _) = get(&http, "/api/memory/targets").await;
    let ra = t["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["target_id"] == ta)
        .cloned()
        .unwrap();
    assert_eq!(
        (ra["state"].as_str(), ra["exit_code"].as_i64()),
        (Some("exited"), Some(0))
    );
    let (s, post, _) = get(&http, &format!("/api/memory/maps?target={ta}")).await;
    assert_eq!(s, 200);
    assert!(post["total"].as_u64().unwrap() > 0, "post-mortem map kept");
    let (s, body, _) = get(&http, &format!("/api/memory/regs?target={ta}")).await;
    assert_eq!((s, body["reason"].as_str()), (409, Some("exited")));

    let events: Vec<Value> = std::iter::from_fn(|| ws.try_recv().ok())
        .map(|l| serde_json::from_str(&l).unwrap())
        .filter(|e: &Value| e["target_id"] == ta)
        .collect();
    let epochs: Vec<(String, u64)> = events
        .iter()
        .filter(|e| e["type"] == "memory_epoch")
        .map(|e| {
            (
                e["state"].as_str().unwrap().to_string(),
                e["epoch"].as_u64().unwrap(),
            )
        })
        .collect();
    for want in [
        ("running", 1),
        ("stopped", 1),
        ("running", 2),
        ("stopped", 2),
        ("running", 3),
        ("stopped", 3),
        ("running", 4),
        ("exited", 4),
    ] {
        assert!(
            epochs.contains(&(want.0.to_string(), want.1)),
            "missing {want:?} in {epochs:?}"
        );
    }
    assert!(
        events.iter().any(|e| e["type"] == "memory_regions_changed"
            && e["epoch"] == 2
            && e["added"].as_u64().unwrap() >= 1),
        "regions change reported at the stop after malloc"
    );
    assert!(
        !bus.recent_events()
            .iter()
            .any(|e| e["type"].as_str().is_some_and(|t| t.starts_with("memory_"))),
        "memory events stay out of the recent ring"
    );

    call_tool("reset", json!({}), &state).await.unwrap();
    let (_, t, _) = get(&http, "/api/memory/targets").await;
    let rb = t["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["pid"] == b)
        .cloned()
        .unwrap();
    assert_eq!(
        (rb["state"].as_str(), rb["stop_reason"].as_str()),
        (Some("exited"), Some("reset"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_reads_mask_breakpoints_report_holes_gate_epochs_and_eval() {
    memory_reads_mask_breakpoints_report_holes_gate_epochs_and_eval_with(ROUTE_BOUND).await;
}

/// The same with the tight bound (#892). Ignored: wall-clock latency is only
/// meaningful without other tests competing for the CPUs. On an idle Linux machine:
/// `cargo test -p petard-control -- --ignored --test-threads=1 memory_reads_mask_breakpoints_report_holes_gate_epochs_and_eval_is_tight`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "latency check: run alone on an idle machine (#892)"]
async fn memory_reads_mask_breakpoints_report_holes_gate_epochs_and_eval_is_tight_on_an_idle_machine(
) {
    memory_reads_mask_breakpoints_report_holes_gate_epochs_and_eval_with(Duration::from_millis(
        200,
    ))
    .await;
}

/// Memory routes answer within `quick` while a `continue` holds the session.
async fn memory_reads_mask_breakpoints_report_holes_gate_epochs_and_eval_with(quick: Duration) {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("memory-reads");
    let fixture = build_memfixture(&base);
    let statics = base.join("static.json");
    assert!(std::process::Command::new(&fixture)
        .arg("--manifest-static")
        .arg(&statics)
        .status()
        .unwrap()
        .success());
    let st = read_manifest(&statics).unwrap();
    let sym = |group: &str, name: &str| addr(&st[group][name]).unwrap();
    let (phase_marker, g_spins, g_head, g_counter, g_banner) = (
        sym("functions", "phase_marker"),
        sym("globals", "g_spins"),
        sym("globals", "g_head"),
        sym("globals", "g_counter"),
        sym("globals", "g_banner"),
    );

    let state = Arc::new(Mutex::new(AppState::new(
        base.join("workspace"),
        base.join("review"),
    )));
    let (bus, gate, memory) = {
        let app = state.lock().await;
        (
            Arc::new(app.events.clone()),
            app.session.interrupt_gate(),
            app.session.memory_view(),
        )
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http = listener.local_addr().unwrap().to_string();
    tokio::spawn(crate::surface::serve_listener(
        listener,
        Arc::clone(&bus),
        base.join("review"),
        Arc::clone(&state),
        Arc::new(HostRoutes::new(Arc::clone(&gate), None)),
        memory,
        Arc::from("{}"),
    ));

    let manifest = base.join("manifest.json");
    let a = call_tool(
        "launch",
        json!({
            "binary": fixture.to_string_lossy(),
            "args": [manifest.to_string_lossy()],
            "env": { "MEMFIXTURE_MAX_S": "60" },
        }),
        &state,
    )
    .await
    .unwrap()["pid"]
        .as_i64()
        .unwrap() as i32;
    let ta = format!("pid:{a}");

    // A planted int3 reads back as the original byte, on the surface and over MCP.
    call_tool("set_breakpoint", json!({ "addr": phase_marker }), &state)
        .await
        .unwrap();
    let mut raw = [0u8; 1];
    std::os::unix::fs::FileExt::read_exact_at(
        &std::fs::File::open(format!("/proc/{a}/mem")).unwrap(),
        &mut raw,
        phase_marker,
    )
    .unwrap();
    assert_eq!(raw[0], 0xCC, "breakpoint is planted in the debuggee");
    let (s, read, _) = get(
        &http,
        &format!("/api/memory/read?target={ta}&addr=0x{phase_marker:x}&len=16"),
    )
    .await;
    assert_eq!(s, 200, "{read}");
    let masked = &read["masked_breakpoints"][0];
    assert_eq!(masked["addr"], phase_marker, "{read}");
    let original = masked["original"].as_u64().unwrap() as u8;
    assert_ne!(original, 0xCC);
    assert_eq!(
        &read["bytes_hex"].as_str().unwrap()[..2],
        format!("{original:02x}")
    );
    assert_eq!(
        (read["consistency"].as_str(), read["fresh"].as_bool()),
        (Some("stopped"), Some(true))
    );
    let mcp = call_tool(
        "read_memory",
        json!({ "addr": phase_marker, "len": 16 }),
        &state,
    )
    .await
    .unwrap();
    assert_eq!(
        mcp["data_hex"], read["bytes_hex"],
        "MCP read_memory masks too"
    );
    assert_eq!(mcp["masked_breakpoints"][0]["addr"], phase_marker);
    assert_eq!(mcp["holes"], json!([]));

    // Run setup to the breakpoint; the manifest now carries the heap and mmap addresses.
    let hit = call_tool("continue", json!({}), &state).await.unwrap();
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    let m = wait_manifest(&manifest, |m| m["dynamic"]["node_c"].is_string()).await;
    let dynm = |k: &str| addr(&m["dynamic"][k]).unwrap();
    let (node_c, hole_base, hole_none, dangling) = (
        dynm("node_c"),
        dynm("hole_base"),
        dynm("hole_none_page"),
        dynm("dangling"),
    );

    let (s, holes, _) = get(
        &http,
        &format!(
            "/api/memory/read?target={ta}&addr=0x{:x}&len={}&epoch=1",
            hole_base + 4096 - 8,
            4096 + 16
        ),
    )
    .await;
    assert_eq!(s, 200, "{holes}");
    assert_eq!(
        holes["holes"],
        json!([{ "addr": hole_none, "addr_hex": format!("0x{hole_none:x}"), "len": 4096, "reason": "eperm" }])
    );
    let hex_str = holes["bytes_hex"].as_str().unwrap();
    assert_eq!(&hex_str[..16], "1111111111111111");
    assert_eq!(&hex_str[hex_str.len() - 16..], "3333333333333333");
    let (s, gone, _) = get(
        &http,
        &format!(
            "/api/memory/read?target={ta}&addr=0x{:x}&len=16",
            dangling - 0x10
        ),
    )
    .await;
    assert_eq!(s, 200, "{gone}");
    assert_eq!(gone["holes"][0]["reason"], "unmapped", "{gone}");

    let (s, stale, _) = get(
        &http,
        &format!("/api/memory/read?target={ta}&addr=0x{g_counter:x}&len=8&epoch=0"),
    )
    .await;
    assert_eq!(
        (s, stale["reason"].as_str(), stale["current_epoch"].as_u64()),
        (409, Some("epoch_mismatch"), Some(1)),
        "{stale}"
    );

    let (s, batch, _) = post(
        &http,
        "/api/memory/read_batch",
        json!({
            "target": ta,
            "epoch": 1,
            "ranges": [
                { "addr": g_counter, "len": 8 },
                { "addr": format!("0x{g_banner:x}"), "len": 20 },
                { "addr": hole_none, "len": 8 },
            ],
        }),
    )
    .await;
    assert_eq!(s, 200, "{batch}");
    let r = batch["results"].as_array().unwrap();
    assert_eq!(le_u64(&r[0]["bytes_hex"]), 0x1122_3344_5566_7788);
    assert_eq!(r[1]["bytes_hex"], hex::encode("PETARD-MEMFIXTURE v1"));
    assert_eq!(r[2]["holes"][0]["reason"], "eperm");

    let (s, chain, _) = post(
        &http,
        "/api/memory/eval",
        json!({ "target": ta, "expr": format!("*(u64)*(u64)*(u64)0x{g_head:x}") }),
    )
    .await;
    assert_eq!(s, 200, "{chain}");
    assert_eq!(chain["result"]["value"], node_c, "g_head -> A -> B -> C");
    assert_eq!(chain["result"]["derefs"], 3);
    let (s, tag, _) = post(
        &http,
        "/api/memory/eval",
        json!({ "target": ta, "expr": format!("*(u32*)(0x{node_c:x} + 8)") }),
    )
    .await;
    assert_eq!(
        (s, tag["result"]["value"].as_u64()),
        (200, Some(0xC3C3_C3C3)),
        "{tag}"
    );
    let (_, regs, _) = get(&http, &format!("/api/memory/regs?target={ta}")).await;
    let (s, rip, _) = post(
        &http,
        "/api/memory/eval",
        json!({ "target": ta, "expr": "$rip - 0" }),
    )
    .await;
    assert_eq!(
        (s, &rip["result"]["value"]),
        (200, &regs["regs"]["rip"]),
        "{rip}"
    );
    let (s, bad, _) = post(
        &http,
        "/api/memory/eval",
        json!({ "target": ta, "expr": format!("*0x{hole_none:x}") }),
    )
    .await;
    assert_eq!(
        (s, bad["error"].as_str()),
        (400, Some("eval_failed")),
        "{bad}"
    );

    // D1: reads answer while continue holds AppState; only live reads return bytes.
    let cont = start_continue(&state, &gate, a).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let read_spins = format!("/api/memory/read?target={ta}&addr=0x{g_spins:x}&len=8");
    let (s, body, took) = get(&http, &read_spins).await;
    assert!(took < quick, "/read took {took:?}");
    assert_eq!(
        (s, body["reason"].as_str()),
        (409, Some("running")),
        "{body}"
    );
    let (s, live1, took) = get(&http, &format!("{read_spins}&live=1")).await;
    assert!(took < quick, "live /read took {took:?}");
    assert_eq!(s, 200, "{live1}");
    assert_eq!(
        (
            live1["torn"].as_bool(),
            live1["fresh"].as_bool(),
            live1["consistency"].as_str()
        ),
        (Some(true), Some(false), Some("torn"))
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    let (_, live2, _) = get(&http, &format!("{read_spins}&live=1")).await;
    assert!(
        le_u64(&live2["bytes_hex"]) > le_u64(&live1["bytes_hex"]),
        "g_spins advances under a live read"
    );
    let ranges = json!([{ "addr": g_spins, "len": 8 }, { "addr": g_counter, "len": 8 }]);
    let (s, body, took) = post(
        &http,
        "/api/memory/read_batch",
        json!({ "target": ta, "ranges": ranges }),
    )
    .await;
    assert!(took < quick, "/read_batch took {took:?}");
    assert_eq!(
        (s, body["reason"].as_str()),
        (409, Some("running")),
        "{body}"
    );
    let (s, body, took) = post(
        &http,
        "/api/memory/read_batch",
        json!({ "target": ta, "ranges": ranges, "live": true }),
    )
    .await;
    assert!(took < quick, "live /read_batch took {took:?}");
    assert_eq!((s, body["torn"].as_bool()), (200, Some(true)), "{body}");
    let (s, body, _) = post(
        &http,
        "/api/memory/eval",
        json!({ "target": ta, "expr": "$rip" }),
    )
    .await;
    assert_eq!(
        (s, body["reason"].as_str()),
        (409, Some("running")),
        "{body}"
    );
    interrupt(&gate, cont).await;

    let roster = call_tool("list_targets", json!({}), &state).await.unwrap();
    assert_eq!(roster["active_pid"], a);
    call_tool("reset", json!({}), &state).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ledger_captures_before_after_patch_uniqueness_guards_and_post_exit_ops() {
    ledger_captures_before_after_patch_uniqueness_guards_and_post_exit_ops_with(ROUTE_BOUND).await;
}

/// The same with the tight bound (#892). Ignored: wall-clock latency is only
/// meaningful without other tests competing for the CPUs. On an idle Linux machine:
/// `cargo test -p petard-control -- --ignored --test-threads=1 ledger_captures_before_after_patch_uniqueness_guards_and_post_exit_ops_is_tight`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "latency check: run alone on an idle machine (#892)"]
async fn ledger_captures_before_after_patch_uniqueness_guards_and_post_exit_ops_is_tight_on_an_idle_machine(
) {
    ledger_captures_before_after_patch_uniqueness_guards_and_post_exit_ops_with(
        Duration::from_millis(500),
    )
    .await;
}

/// `/api/memory/ops` answers within `quick` while the session is locked.
async fn ledger_captures_before_after_patch_uniqueness_guards_and_post_exit_ops_with(
    quick: Duration,
) {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    crate::tracer::start();
    let dir = scratch("mem-m13-ledger-ptrace");
    let bin = build_memfixture(&dir);
    let manifest_path = dir.join("manifest.json");
    let static_path = dir.join("static.json");

    let status = std::process::Command::new(&bin)
        .args(["--manifest-static", static_path.to_str().unwrap()])
        .status()
        .unwrap();
    assert!(status.success());
    let static_m = read_manifest(&static_path).unwrap();
    let g_release = addr(&static_m["globals"]["g_release"]).unwrap();

    let app = AppState::new(dir.join("ws"), dir.join("rev"));
    let memory = app.session.memory_view();
    let bus = Arc::new(app.events.clone());
    let mut rx = bus.subscribe();
    let gate = app.session.interrupt_gate();
    let state = Arc::new(Mutex::new(app));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http = listener.local_addr().unwrap().to_string();
    drop(listener);
    let surface_state = Arc::clone(&state);
    let surface_bus = Arc::clone(&bus);
    let surface_memory = Arc::clone(&memory);
    let surface_host = Arc::new(HostRoutes::new(gate.clone(), None));
    let http_addr = http.clone();
    tokio::spawn(async move {
        let _ = crate::surface::serve_surface(
            &http_addr,
            surface_bus,
            dir.join("rev"),
            surface_state,
            surface_host,
            surface_memory,
            "docker",
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(60)).await;

    let launched = call_tool(
        "launch",
        json!({ "binary": bin, "args": [manifest_path.to_str().unwrap()] }),
        &state,
    )
    .await
    .unwrap();
    let pid = launched["pid"].as_i64().unwrap() as i32;
    let target = format!("pid:{pid}");

    // Read g_release (initially 0) and write it twice (0 -> 1 -> 2) with _meta.
    let meta = crate::memory::OpMeta {
        turn_id: Some("turn-m13".into()),
        call_id: Some("call-r1".into()),
        agent_id: Some("agent-test".into()),
        actor: "agent".into(),
    };
    crate::mcp::call_tool_with_meta(
        "read_memory",
        json!({ "addr": g_release, "len": 4 }),
        meta.clone(),
        &state,
    )
    .await
    .unwrap();

    crate::mcp::call_tool_with_meta(
        "write_memory",
        json!({ "addr": g_release, "data": "01000000" }),
        meta.clone(),
        &state,
    )
    .await
    .unwrap();

    crate::mcp::call_tool_with_meta(
        "write_memory",
        json!({ "addr": g_release, "data": "02000000" }),
        meta.clone(),
        &state,
    )
    .await
    .unwrap();

    // Two distinct IR Patch nodes for the two writes to the same address.
    {
        let app = state.lock().await;
        let patches: Vec<_> = app
            .session
            .ir
            .nodes
            .values()
            .filter(|n| n.kind == crate::ir::NodeKind::Patch)
            .collect();
        assert_eq!(
            patches.len(),
            2,
            "two writes to same addr must create two Patch nodes"
        );
        assert!(patches.iter().all(|p| p.props.contains_key("op_id")));
        assert!(patches
            .iter()
            .all(|p| p.props.contains_key("before_digest")));
        assert!(patches.iter().all(|p| p.props.contains_key("after_digest")));
    }

    // Add a human memory guard via IR and query via MCP list_memory_guards.
    {
        let mut app = state.lock().await;
        let spec = crate::ir::MemoryConstraintSpec {
            target_id: target.clone(),
            addr: g_release,
            len: 4,
            rule: "no_agent_write".into(),
            expr: None,
            region: Some("memfixture".into()),
        };
        app.session
            .ir
            .apply_constraint_with_memory(
                "guard-release",
                "contract",
                "Guard g_release",
                None,
                None,
                Some(&spec),
                crate::ir::ConstraintSource::Human,
                None,
            )
            .unwrap();
    }
    let guards_out = call_tool("list_memory_guards", json!({ "target": target }), &state)
        .await
        .unwrap();
    assert_eq!(guards_out["count"], 1);
    assert_eq!(guards_out["guards"][0]["rule"], "no_agent_write");

    // The ops route takes no AppState lock: it answers at once while the lock is held.
    let _held_app_lock = state.lock().await;
    let (status, ops, took) = get(&http, &format!("/api/memory/ops?target={target}")).await;
    drop(_held_app_lock);
    assert_eq!(
        status, 200,
        "ops must answer while AppState is locked: {ops}"
    );
    assert!(took < quick, "lock-free ops took {took:?}");
    let list = ops["ops"].as_array().unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(list[0]["kind"], "read");
    assert_eq!(list[0]["bytes_b64"], "AAAAAA==");
    assert_eq!(list[1]["kind"], "write");
    assert_eq!(list[1]["before_b64"], "AAAAAA==");
    assert_eq!(list[1]["after_b64"], "AQAAAA==");
    assert_eq!(list[2]["kind"], "write");
    assert_eq!(list[2]["before_b64"], "AQAAAA==");
    assert_eq!(list[2]["after_b64"], "AgAAAA==");
    assert_eq!(list[2]["turn_id"], "turn-m13");

    // The memory_op events on the event socket carry no raw bytes.
    let ws_events: Vec<Value> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|e| e["type"] == "memory_op")
        .collect();
    assert_eq!(ws_events.len(), 3);
    assert!(ws_events.iter().all(|e| e.get("bytes_b64").is_none()
        && e.get("before_b64").is_none()
        && e.get("after_b64").is_none()));

    // After a reset kills the target, /api/memory/ops still returns the ledger.
    call_tool("reset", json!({}), &state).await.unwrap();
    let (status_after, ops_after, _) =
        get(&http, &format!("/api/memory/ops?target={target}")).await;
    assert_eq!(status_after, 200);
    assert_eq!(ops_after["ops"].as_array().unwrap().len(), 3);
}
