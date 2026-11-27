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
        assert!(took < Duration::from_millis(200), "{path} took {took:?}");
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
        ("exited", 3),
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
