// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Surface `:7410/ws` client for Debugger Console op strips (board parity).

use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{connect, Message};

const OPS_CAP: usize = 64;
const WS_URL: &str = "ws://127.0.0.1:7410/ws";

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
pub struct BusState {
    pub connected: bool,
    pub last_error: Option<String>,
    pub ops: Vec<OpRow>,
    /// Note when host HTTP is up but WS is down (or offline).
    pub stub_note: Option<String>,
    pub updated_at: Instant,
}

impl Default for BusState {
    fn default() -> Self {
        Self {
            connected: false,
            last_error: Some("not connected".into()),
            ops: Vec::new(),
            stub_note: None,
            updated_at: Instant::now(),
        }
    }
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
        .spawn(move || loop {
            let up = host_up.lock().map(|g| *g).unwrap_or(false);
            match run_session(&slot) {
                Ok(()) => {
                    set_disconnected(
                        &slot,
                        Some("ws closed".into()),
                        up.then(|| "Host up; WS reconnecting…".into()),
                    );
                }
                Err(err) => {
                    set_disconnected(
                        &slot,
                        Some(err),
                        if up {
                            Some("Host reachable; waiting for surface WS :7410/ws".into())
                        } else {
                            Some("Offline — start surface (:7410) for live op strips".into())
                        },
                    );
                }
            }
            std::thread::sleep(Duration::from_millis(1200));
        })
        .ok();
}

fn set_disconnected(slot: &Arc<Mutex<BusState>>, err: Option<String>, stub: Option<String>) {
    if let Ok(mut g) = slot.lock() {
        g.connected = false;
        g.last_error = err;
        g.stub_note = stub.clone();
        // Keep real rows if we had any; otherwise show stub strips.
        if g.ops.is_empty() || g.ops.iter().all(|r| r.op_id.starts_with("stub-")) {
            g.ops = stub_rows(stub.as_deref());
        }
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
        g.last_error = None;
        g.stub_note = None;
        // Drop stub rows on connect; snapshot will refill.
        g.ops.retain(|r| !r.op_id.starts_with("stub-"));
        g.updated_at = Instant::now();
    }

    if let MaybeTlsStream::Plain(stream) = ws.get_mut() {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    }

    let mut by_id: HashMap<String, OpRow> = HashMap::new();
    let mut order: Vec<String> = Vec::new();

    loop {
        let msg = match ws.read() {
            Ok(m) => m,
            Err(tungstenite::Error::Io(ref e))
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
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
                publish(slot, &by_id, &order);
            }
            Message::Ping(p) => {
                let _ = ws.send(Message::Pong(p));
            }
            Message::Close(_) => return Ok(()),
            Message::Binary(_) | Message::Pong(_) | Message::Frame(_) => {}
        }
    }
}

fn apply_json(text: &str, by_id: &mut HashMap<String, OpRow>, order: &mut Vec<String>) {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return;
    };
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
        _ => apply_value(&v, by_id, order),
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

fn publish(slot: &Arc<Mutex<BusState>>, by_id: &HashMap<String, OpRow>, order: &[String]) {
    let ops: Vec<OpRow> = order
        .iter()
        .filter_map(|id| by_id.get(id).cloned())
        .collect();
    if let Ok(mut g) = slot.lock() {
        g.connected = true;
        g.last_error = None;
        g.stub_note = None;
        g.ops = ops;
        g.updated_at = Instant::now();
    }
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
