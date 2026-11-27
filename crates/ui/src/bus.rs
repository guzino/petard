// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Surface `:7410/ws` client for Debugger Console op strips (board parity).
//! Falls back to `GET /events/recent` when WS is down or lags an empty view.

use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{connect, Message};

const OPS_CAP: usize = 64;
const LOG_CAP: usize = 48;
const WS_URL: &str = "ws://127.0.0.1:7410/ws";
const RECENT_URL: &str = "http://127.0.0.1:7410/events/recent";

#[derive(Debug, Clone)]
pub struct OpRow {
    pub op_id: String,
    pub tool: String,
    pub args_summary: String,
    pub target_pid: Option<i32>,
    pub status: String,
    pub duration_ms: Option<u64>,
    pub press: Option<String>,
    pub stop_kind: Option<String>,
    pub t0_unix_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct LogLine {
    pub ts: String,
    pub tag: String,
    pub message: String,
    pub tone: LogTone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogTone {
    Ink,
    Muted,
    Ok,
    Danger,
    Cyan,
}

#[derive(Debug, Clone)]
pub struct BusState {
    pub connected: bool,
    pub snapshot_seen: bool,
    pub last_error: Option<String>,
    pub ops: Vec<OpRow>,
    pub logs: Vec<LogLine>,
    /// Note when host HTTP is up but WS is down (or offline).
    pub stub_note: Option<String>,
    pub updated_at: Instant,
}

impl Default for BusState {
    fn default() -> Self {
        Self {
            connected: false,
            snapshot_seen: false,
            last_error: Some("not connected".into()),
            ops: Vec::new(),
            logs: default_boot_logs(),
            stub_note: None,
            updated_at: Instant::now(),
        }
    }
}

fn default_boot_logs() -> Vec<LogLine> {
    vec![
        LogLine {
            ts: wall_clock(),
            tag: "[Agent]".into(),
            message: "Debugger Console starting - linking surface bus".into(),
            tone: LogTone::Ink,
        },
        LogLine {
            ts: wall_clock(),
            tag: "[IR]".into(),
            message: "No companion payload yet".into(),
            tone: LogTone::Muted,
        },
        LogLine {
            ts: wall_clock(),
            tag: "[OK]".into(),
            message: "Shell chrome up - status ping active".into(),
            tone: LogTone::Ok,
        },
    ]
}

#[derive(Debug, Deserialize)]
struct WireEvent {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    op_id: Option<String>,
    #[serde(default)]
    tool: Option<String>,
    #[serde(default)]
    args_summary: Option<String>,
    #[serde(default)]
    target_pid: Option<i32>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    press: Option<String>,
    #[serde(default)]
    t0_unix_ms: Option<u64>,
    #[serde(default)]
    stop_reason: Option<Value>,
}

pub fn spawn_bus_poller(slot: Arc<Mutex<BusState>>, host_up: Arc<Mutex<bool>>) {
    std::thread::Builder::new()
        .name("petard-ws-bus".into())
        .spawn(move || {
            // Seed from HTTP so a late UI still shows ops already on the surface.
            reconcile_http(&slot);
            loop {
                let up = host_up.lock().map(|g| *g).unwrap_or(false);
                match run_session(&slot) {
                    Ok(()) => {
                        set_disconnected(
                            &slot,
                            Some("ws closed".into()),
                            up.then(|| "Host up; WS reconnecting...".into()),
                        );
                    }
                    Err(err) => {
                        set_disconnected(
                            &slot,
                            Some(err.clone()),
                            if up {
                                Some(format!("Host reachable; WS error: {err}"))
                            } else {
                                Some("Offline - start surface (:7410) for live op strips".into())
                            },
                        );
                        reconcile_http(&slot);
                    }
                }
                std::thread::sleep(Duration::from_millis(900));
            }
        })
        .ok();
}

fn set_disconnected(slot: &Arc<Mutex<BusState>>, err: Option<String>, stub: Option<String>) {
    if let Ok(mut g) = slot.lock() {
        g.connected = false;
        g.last_error = err.clone();
        g.stub_note = stub.clone();
        if g.ops.is_empty() || g.ops.iter().all(|r| r.op_id.starts_with("stub-")) {
            g.ops = stub_rows(stub.as_deref());
        }
        let tone = if err.is_some() { LogTone::Danger } else { LogTone::Muted };
        push_log(
            &mut g.logs,
            "[Bus]",
            stub.as_deref()
                .or(err.as_deref())
                .unwrap_or("WS disconnected"),
            tone,
        );
        g.updated_at = Instant::now();
    }
}

fn stub_rows(note: Option<&str>) -> Vec<OpRow> {
    let now = unix_ms();
    vec![
        OpRow {
            op_id: "stub-host".into(),
            tool: "host.status".into(),
            args_summary: note.unwrap_or("status ping").into(),
            target_pid: None,
            status: "live".into(),
            duration_ms: None,
            press: None,
            stop_kind: None,
            t0_unix_ms: Some(now),
        },
        OpRow {
            op_id: "stub-ws".into(),
            tool: "surface.ws".into(),
            args_summary: "connect ws://127.0.0.1:7410/ws".into(),
            target_pid: None,
            status: "pending".into(),
            duration_ms: None,
            press: None,
            stop_kind: None,
            t0_unix_ms: Some(now),
        },
    ]
}

fn run_session(slot: &Arc<Mutex<BusState>>) -> Result<(), String> {
    let (mut ws, _) = connect(WS_URL).map_err(|e| format!("connect: {e}"))?;
    if let Ok(mut g) = slot.lock() {
        g.connected = true;
        g.snapshot_seen = false;
        g.last_error = None;
        g.stub_note = None;
        g.ops.retain(|r| !r.op_id.starts_with("stub-"));
        push_log(
            &mut g.logs,
            "[Bus]",
            "WS connected - waiting for snapshot",
            LogTone::Cyan,
        );
        g.updated_at = Instant::now();
    }

    if let MaybeTlsStream::Plain(stream) = ws.get_mut() {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(8)));
    }

    let mut by_id: HashMap<String, OpRow> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    if let Ok(g) = slot.lock() {
        for row in &g.ops {
            if row.op_id.starts_with("stub-") {
                continue;
            }
            if !by_id.contains_key(&row.op_id) {
                order.push(row.op_id.clone());
            }
            by_id.insert(row.op_id.clone(), row.clone());
        }
    }

    let mut idle_ticks = 0u32;
    loop {
        let msg = match ws.read() {
            Ok(m) => m,
            Err(tungstenite::Error::Io(ref e))
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                idle_ticks += 1;
                if idle_ticks == 1 || idle_ticks % 4 == 0 {
                    if let Some(v) = fetch_recent_json() {
                        let before = order.len();
                        apply_json_value(&v, &mut by_id, &mut order);
                        if order.len() != before {
                            publish(slot, &by_id, &order, true);
                        } else if let Ok(g) = slot.lock() {
                            if g.snapshot_seen && g.ops.is_empty() {
                                drop(g);
                                publish(slot, &by_id, &order, true);
                            }
                        }
                    }
                }
                if ws
                    .send(Message::Ping(tungstenite::Bytes::new()))
                    .is_err()
                {
                    return Err("ping failed".into());
                }
                continue;
            }
            Err(e) => return Err(format!("read: {e}")),
        };

        match msg {
            Message::Text(text) => {
                apply_json(&text, &mut by_id, &mut order);
                let is_snap = text.contains("\"type\":\"snapshot\"")
                    || text.contains("\"type\": \"snapshot\"");
                publish(slot, &by_id, &order, is_snap);
                idle_ticks = 0;
            }
            Message::Ping(p) => {
                let _ = ws.send(Message::Pong(p));
            }
            Message::Close(_) => return Ok(()),
            Message::Binary(_) | Message::Pong(_) | Message::Frame(_) => {}
        }
    }
}

fn reconcile_http(slot: &Arc<Mutex<BusState>>) {
    let Some(v) = fetch_recent_json() else {
        return;
    };
    let mut by_id: HashMap<String, OpRow> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    apply_json_value(&v, &mut by_id, &mut order);
    if order.is_empty() {
        return;
    }
    if let Ok(mut g) = slot.lock() {
        if g.connected && !g.ops.is_empty() && g.ops.iter().all(|r| !r.op_id.starts_with("stub-")) {
            if g.ops.len() >= order.len() {
                return;
            }
        }
        let ops: Vec<OpRow> = order
            .iter()
            .filter_map(|id| by_id.get(id).cloned())
            .collect();
        g.ops = ops;
        g.snapshot_seen = true;
        g.stub_note = None;
        let n = g.ops.len();
        push_log(
            &mut g.logs,
            "[Bus]",
            &format!("HTTP /events/recent seeded {n} ops"),
            LogTone::Cyan,
        );
        g.updated_at = Instant::now();
    }
}

fn fetch_recent_json() -> Option<Value> {
    let resp = ureq::get(RECENT_URL)
        .timeout(Duration::from_millis(700))
        .call()
        .ok()?;
    resp.into_json::<Value>().ok()
}

fn apply_json(text: &str, by_id: &mut HashMap<String, OpRow>, order: &mut Vec<String>) {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return;
    };
    apply_json_value(&v, by_id, order);
}

fn apply_json_value(v: &Value, by_id: &mut HashMap<String, OpRow>, order: &mut Vec<String>) {
    let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match kind {
        "snapshot" => {
            by_id.clear();
            order.clear();
            if let Some(events) = v.get("events").and_then(|e| e.as_array()) {
                for ev in events {
                    apply_value(ev, by_id, order);
                }
            }
        }
        _ => apply_value(v, by_id, order),
    }
}

fn apply_value(v: &Value, by_id: &mut HashMap<String, OpRow>, order: &mut Vec<String>) {
    let Ok(ev) = serde_json::from_value::<WireEvent>(v.clone()) else {
        return;
    };
    match ev.kind.as_str() {
        "op_started" => {
            let Some(op_id) = ev.op_id.clone() else {
                return;
            };
            let row = OpRow {
                op_id: op_id.clone(),
                tool: ev.tool.unwrap_or_else(|| "?".into()),
                args_summary: ev.args_summary.unwrap_or_default(),
                target_pid: ev.target_pid,
                status: "in-flight".into(),
                duration_ms: None,
                press: ev.press,
                stop_kind: None,
                t0_unix_ms: ev.t0_unix_ms.or_else(|| Some(unix_ms())),
            };
            if !by_id.contains_key(&op_id) {
                order.insert(0, op_id.clone());
            }
            by_id.insert(op_id, row);
            trim(by_id, order);
        }
        "op_ended" | "press_timeline" => {
            let Some(op_id) = ev.op_id.clone() else {
                return;
            };
            let stop_kind = ev
                .stop_reason
                .as_ref()
                .and_then(|s| s.get("kind"))
                .and_then(|k| k.as_str())
                .map(str::to_string);
            if let Some(row) = by_id.get_mut(&op_id) {
                if let Some(s) = ev.status {
                    row.status = s;
                }
                if let Some(d) = ev.duration_ms {
                    row.duration_ms = Some(d);
                }
                if let Some(p) = ev.press {
                    row.press = Some(p);
                }
                if stop_kind.is_some() {
                    row.stop_kind = stop_kind;
                }
                if let Some(t) = ev.tool {
                    if row.tool == "?" || row.tool.is_empty() {
                        row.tool = t;
                    }
                }
            } else {
                let row = OpRow {
                    op_id: op_id.clone(),
                    tool: ev.tool.unwrap_or_else(|| "?".into()),
                    args_summary: ev.args_summary.unwrap_or_default(),
                    target_pid: ev.target_pid,
                    status: ev.status.unwrap_or_else(|| {
                        if ev.kind == "press_timeline" {
                            "released".into()
                        } else {
                            "done".into()
                        }
                    }),
                    duration_ms: ev.duration_ms,
                    press: ev.press,
                    stop_kind,
                    t0_unix_ms: ev.t0_unix_ms,
                };
                order.insert(0, op_id.clone());
                by_id.insert(op_id, row);
                trim(by_id, order);
            }
        }
        _ => {}
    }
}

fn trim(by_id: &mut HashMap<String, OpRow>, order: &mut Vec<String>) {
    while order.len() > OPS_CAP {
        if let Some(old) = order.pop() {
            by_id.remove(&old);
        }
    }
}

fn publish(
    slot: &Arc<Mutex<BusState>>,
    by_id: &HashMap<String, OpRow>,
    order: &[String],
    snapshot: bool,
) {
    let ops: Vec<OpRow> = order
        .iter()
        .filter_map(|id| by_id.get(id).cloned())
        .collect();
    if let Ok(mut g) = slot.lock() {
        let prev_len = g.ops.len();
        g.connected = true;
        g.last_error = None;
        g.stub_note = None;
        if snapshot {
            g.snapshot_seen = true;
        }
        g.ops = ops;
        if snapshot {
            let n = g.ops.len();
            let tone = if n == 0 { LogTone::Muted } else { LogTone::Ok };
            push_log(
                &mut g.logs,
                "[Bus]",
                &format!("Snapshot - {n} ops"),
                tone,
            );
        } else if g.ops.len() != prev_len {
            let line = g.ops.first().map(|top| {
                format!("{} {} · {}", top.op_id, top.tool, top.status)
            });
            if let Some(msg) = line {
                push_log(&mut g.logs, "[Step]", &msg, LogTone::Ink);
            }
        }
        g.updated_at = Instant::now();
    }
}

fn push_log(logs: &mut Vec<LogLine>, tag: &str, message: &str, tone: LogTone) {
    logs.push(LogLine {
        ts: wall_clock(),
        tag: tag.into(),
        message: message.into(),
        tone,
    });
    while logs.len() > LOG_CAP {
        logs.remove(0);
    }
}

fn wall_clock() -> String {
    // Europe/Bucharest approx (UTC+2) for mockup-style log lines.
    let ms = unix_ms();
    let secs = ((ms / 1000) + 2 * 3600) % 86_400;
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn fmt_ms(ms: Option<u64>) -> String {
    let Some(ms) = ms else {
        return "--:--.--".into();
    };
    let s = ms / 1000;
    let m = s / 60;
    let rem = s % 60;
    let frac = (ms % 1000) / 10;
    format!("{m:02}:{rem:02}.{frac:02}")
}

pub fn elapsed_or_duration(row: &OpRow) -> Option<u64> {
    if row.status == "in-flight" {
        if let Some(t0) = row.t0_unix_ms {
            return Some(unix_ms().saturating_sub(t0));
        }
    }
    row.duration_ms
}
