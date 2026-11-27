// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Surface `:7410/ws` client for Debugger Console log lines (mockup style).
//! Falls back to `GET /events/recent` when WS is down. Board strips are not rendered;
//! events are filtered into short `[Agent]` / `[IR]` / `[Mem]` / `[OK]` lines.

use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{connect, Message};

const LOG_CAP: usize = 80;
const WS_URL: &str = "ws://127.0.0.1:7410/ws";
const RECENT_URL: &str = "http://127.0.0.1:7410/events/recent";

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
            message: "Debugger Console starting".into(),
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
            message: "Shell chrome up".into(),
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
    status: Option<String>,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    error: Option<Value>,
    #[serde(default)]
    stop_reason: Option<Value>,
}

pub fn spawn_bus_poller(
    slot: Arc<Mutex<BusState>>,
    host_up: Arc<Mutex<bool>>,
    review_dirty: Arc<AtomicBool>,
) {
    std::thread::Builder::new()
        .name("petard-ws-bus".into())
        .spawn(move || {
            let mut seen: HashSet<String> = HashSet::new();
            reconcile_http(&slot, &mut seen, &review_dirty);
            loop {
                let up = host_up.lock().map(|g| *g).unwrap_or(false);
                match run_session(&slot, &mut seen, &review_dirty) {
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
                                Some("Offline - start surface (:7410) for live console".into())
                            },
                        );
                        reconcile_http(&slot, &mut seen, &review_dirty);
                    }
                }
                std::thread::sleep(Duration::from_millis(900));
            }
        })
        .ok();
}

fn set_disconnected(slot: &Arc<Mutex<BusState>>, err: Option<String>, stub: Option<String>) {
    if let Ok(mut g) = slot.lock() {
        let was = g.connected;
        g.connected = false;
        g.last_error = err.clone();
        g.stub_note = stub.clone();
        if was {
            push_log(
                &mut g.logs,
                "[Agent]",
                stub.as_deref()
                    .or(err.as_deref())
                    .unwrap_or("WS disconnected"),
                if err.is_some() {
                    LogTone::Danger
                } else {
                    LogTone::Muted
                },
            );
        }
        g.updated_at = Instant::now();
    }
}

fn run_session(
    slot: &Arc<Mutex<BusState>>,
    seen: &mut HashSet<String>,
    review_dirty: &Arc<AtomicBool>,
) -> Result<(), String> {
    let (mut ws, _) = connect(WS_URL).map_err(|e| format!("connect: {e}"))?;
    if let Ok(mut g) = slot.lock() {
        g.connected = true;
        g.snapshot_seen = false;
        g.last_error = None;
        g.stub_note = None;
        push_log(
            &mut g.logs,
            "[Agent]",
            "WS live - awaiting surface events",
            LogTone::Cyan,
        );
        g.updated_at = Instant::now();
    }

    if let MaybeTlsStream::Plain(stream) = ws.get_mut() {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(8)));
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
                if idle_ticks == 1 || idle_ticks.is_multiple_of(4) {
                    if let Some(v) = fetch_recent_json() {
                        ingest_value(&v, slot, seen, true, review_dirty);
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
                if let Ok(v) = serde_json::from_str::<Value>(&text) {
                    let is_snap = v.get("type").and_then(|t| t.as_str()) == Some("snapshot");
                    ingest_value(&v, slot, seen, is_snap, review_dirty);
                }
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

fn reconcile_http(
    slot: &Arc<Mutex<BusState>>,
    seen: &mut HashSet<String>,
    review_dirty: &Arc<AtomicBool>,
) {
    let Some(v) = fetch_recent_json() else {
        return;
    };
    ingest_value(&v, slot, seen, true, review_dirty);
}

fn fetch_recent_json() -> Option<Value> {
    let resp = ureq::get(RECENT_URL)
        .timeout(Duration::from_millis(700))
        .call()
        .ok()?;
    resp.into_json::<Value>().ok()
}

fn is_review_ws_event(kind: &str) -> bool {
    matches!(
        kind,
        "projection_updated" | "review_decided" | "constraint_changed"
    )
}

fn ingest_value(
    v: &Value,
    slot: &Arc<Mutex<BusState>>,
    seen: &mut HashSet<String>,
    from_snapshot: bool,
    review_dirty: &Arc<AtomicBool>,
) {
    let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    if is_review_ws_event(kind) {
        review_dirty.store(true, Ordering::Release);
    }
    match kind {
        "snapshot" => {
            if let Ok(mut g) = slot.lock() {
                g.connected = true;
                g.snapshot_seen = true;
                g.last_error = None;
                g.stub_note = None;
                g.updated_at = Instant::now();
            }
            if let Some(events) = v.get("events").and_then(|e| e.as_array()) {
                for ev in events {
                    if let Some(ev_kind) = ev.get("type").and_then(|t| t.as_str()) {
                        if is_review_ws_event(ev_kind) {
                            review_dirty.store(true, Ordering::Release);
                        }
                    }
                    emit_event_line(ev, slot, seen);
                }
            }
        }
        _ => {
            if from_snapshot {
                // HTTP /events/recent returns a snapshot object; handled above.
            }
            emit_event_line(v, slot, seen);
            if let Ok(mut g) = slot.lock() {
                g.connected = true;
                g.last_error = None;
                g.stub_note = None;
                g.updated_at = Instant::now();
            }
        }
    }
}

fn emit_event_line(v: &Value, slot: &Arc<Mutex<BusState>>, seen: &mut HashSet<String>) {
    let Ok(ev) = serde_json::from_value::<WireEvent>(v.clone()) else {
        return;
    };

    // Airport board noise - never surface as console lines.
    if ev.kind == "press_timeline" || ev.kind == "snapshot" {
        return;
    }
    if !matches!(ev.kind.as_str(), "op_started" | "op_ended") {
        return;
    }

    let op_id = ev.op_id.as_deref().unwrap_or("?");
    let dedup_key = format!("{}:{}", ev.kind, op_id);
    if !seen.insert(dedup_key) {
        return;
    }
    // Cap seen set so reconnects can re-emit recent ids after long sessions.
    if seen.len() > 400 {
        seen.clear();
    }

    let tool = ev.tool.as_deref().unwrap_or("?");
    let args = ev.args_summary.as_deref().unwrap_or("").trim();
    let (tag, message, tone) = match ev.kind.as_str() {
        "op_started" => map_started(tool, args),
        "op_ended" => map_ended(tool, args, &ev),
        _ => return,
    };

    if let Ok(mut g) = slot.lock() {
        push_log(&mut g.logs, tag, &message, tone);
        g.updated_at = Instant::now();
    }
}

fn map_started(tool: &str, args: &str) -> (&'static str, String, LogTone) {
    let short = short_args(args);
    match classify(tool) {
        TagKind::Agent => {
            let msg = match tool {
                "step" | "step_over" => {
                    if short.is_empty() {
                        "Stepping".into()
                    } else {
                        format!("Stepping · {short}")
                    }
                }
                "continue" => "Continue".into(),
                "stop" => "Stop".into(),
                "launch" => format!("Launch {}", or_dash(&short)),
                "attach" => format!("Attach {}", or_dash(&short)),
                "detach" => "Detach".into(),
                "reset" => "Reset".into(),
                "set_breakpoint" => format!("Breakpoint {}", or_dash(&short)),
                "remove_breakpoint" => format!("Clear breakpoint {}", or_dash(&short)),
                "evaluate" => format!("Eval {}", or_dash(&short)),
                "select_target" => format!("Select target {}", or_dash(&short)),
                other => {
                    if short.is_empty() {
                        other.to_string()
                    } else {
                        format!("{other} · {short}")
                    }
                }
            };
            ("[Agent]", msg, LogTone::Ink)
        }
        TagKind::Ir => {
            let msg = if short.is_empty() {
                tool.to_string()
            } else {
                short
            };
            ("[IR]", msg, LogTone::Ink)
        }
        TagKind::Mem => {
            let msg = if short.is_empty() {
                tool.to_string()
            } else {
                format!("{tool}({short})")
            };
            ("[Mem]", msg, LogTone::Ink)
        }
        TagKind::Check => {
            let msg = if short.is_empty() {
                tool.to_string()
            } else {
                format!("{tool} · {short}")
            };
            ("[Check]", msg, LogTone::Ink)
        }
    }
}

fn map_ended(tool: &str, args: &str, ev: &WireEvent) -> (&'static str, String, LogTone) {
    let short = short_args(args);
    let failed = ev
        .error
        .as_ref()
        .map(|e| !e.is_null())
        .unwrap_or(false)
        || matches!(
            ev.status.as_deref(),
            Some("error" | "failed")
        );

    if failed {
        let msg = if short.is_empty() {
            format!("{tool} failed")
        } else {
            format!("{tool} failed · {short}")
        };
        return ("[Agent]", msg, LogTone::Danger);
    }

    let stop = ev
        .stop_reason
        .as_ref()
        .and_then(|s| s.get("kind"))
        .and_then(|k| k.as_str());

    match classify(tool) {
        TagKind::Agent => {
            let msg = match (tool, stop) {
                ("step" | "step_over", _) => "Step complete. Awaiting command...".into(),
                ("launch" | "attach", Some(kind)) => format!("{tool} · {kind}"),
                ("launch" | "attach", None) => format!("{tool} ready"),
                ("continue", Some(kind)) => format!("Stopped · {kind}"),
                ("continue", None) => "Continue done".into(),
                (_, Some(kind)) => format!("{tool} · {kind}"),
                _ => {
                    if let Some(ms) = ev.duration_ms {
                        format!("{tool} done ({ms}ms)")
                    } else {
                        format!("{tool} done")
                    }
                }
            };
            if matches!(tool, "step" | "step_over" | "continue" | "launch" | "attach") {
                ("[Agent]", msg, LogTone::Ink)
            } else {
                ("[OK]", msg, LogTone::Ok)
            }
        }
        TagKind::Ir => ("[OK]", format!("IR {tool} ok"), LogTone::Ok),
        TagKind::Mem => ("[OK]", format!("Mem {tool} ok"), LogTone::Ok),
        TagKind::Check => ("[OK]", format!("{tool} ok"), LogTone::Ok),
    }
}

#[derive(Clone, Copy)]
enum TagKind {
    Agent,
    Ir,
    Mem,
    Check,
}

fn classify(tool: &str) -> TagKind {
    let t = tool.to_ascii_lowercase();
    if t.contains("memory") || t == "read_memory" || t == "write_memory" {
        return TagKind::Mem;
    }
    if matches!(
        t.as_str(),
        "snapshot_ir" | "snapshot_ir_delta" | "project"
    ) || t.contains("ir")
    {
        return TagKind::Ir;
    }
    if matches!(
        t.as_str(),
        "apply_constraint" | "record_test" | "record_trace"
    ) {
        return TagKind::Check;
    }
    TagKind::Agent
}

fn short_args(args: &str) -> String {
    let a = args.trim();
    if a.is_empty() || a == "-" {
        return String::new();
    }
    truncate(a, 56)
}

fn or_dash(s: &str) -> &str {
    if s.is_empty() {
        "-"
    } else {
        s
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push_str("...");
        out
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
    // Europe/Bucharest approx (UTC+2) for mockup-style log lines with ms.
    let ms = unix_ms();
    let total_ms = (ms + 2 * 3_600_000) % 86_400_000;
    let h = total_ms / 3_600_000;
    let m = (total_ms % 3_600_000) / 60_000;
    let s = (total_ms % 60_000) / 1000;
    let frac = total_ms % 1000;
    format!("{h:02}:{m:02}:{s:02}.{frac:03}")
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_ws_events_set_review_dirty_flag() {
        let slot = Arc::new(Mutex::new(BusState::default()));
        let mut seen = HashSet::new();
        for ev_type in ["projection_updated", "review_decided", "constraint_changed"] {
            let dirty = Arc::new(AtomicBool::new(false));
            let val = serde_json::json!({ "type": ev_type, "revision": 3 });
            ingest_value(&val, &slot, &mut seen, false, &dirty);
            assert!(
                dirty.load(Ordering::Acquire),
                "expected {ev_type} to mark review_dirty"
            );
        }

        let dirty = Arc::new(AtomicBool::new(false));
        let other = serde_json::json!({ "type": "press_timeline" });
        ingest_value(&other, &slot, &mut seen, false, &dirty);
        assert!(!dirty.load(Ordering::Acquire));
    }
}
