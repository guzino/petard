// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Surface `/ws` client for Debugger Console log lines (mockup style).
//! Falls back to `GET /events/recent` when WS is down. Board strips are not rendered;
//! events are filtered into short `[Agent]` / `[IR]` / `[Mem]` / `[OK]` lines.

use crate::endpoints;
use crate::transport::{RunControlStore, RunSnapshot};
use eframe::egui;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{connect, Message};

/// Console history: enough that Review and Chat evidence links still find their line after a
/// long session (#984). The page draws only the rows in view.
pub const LOG_CAP: usize = 5000;
/// The socket read timeout; generation changes are noticed within one of these.
const READ_TIMEOUT: Duration = Duration::from_secs(1);
/// Read timeouts per idle tick (one tick = the old 8 s read timeout).
const READS_PER_IDLE_TICK: u32 = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub ts: String,
    pub tag: String,
    pub message: String,
    pub tone: LogTone,
    /// The debugger op this line reports, for lines from `op_started` / `op_ended`.
    pub op: Option<LogOp>,
}

/// The Console log, shared copy-on-write so the per-frame `BusState` snapshot does not copy
/// thousands of lines. Reads and pushes go through `Vec`.
#[derive(Debug, Clone, Default)]
pub struct LogBuf(Arc<Vec<LogLine>>);

impl From<Vec<LogLine>> for LogBuf {
    fn from(v: Vec<LogLine>) -> Self {
        Self(Arc::new(v))
    }
}

impl std::ops::Deref for LogBuf {
    type Target = Vec<LogLine>;
    fn deref(&self) -> &Vec<LogLine> {
        &self.0
    }
}

impl std::ops::DerefMut for LogBuf {
    fn deref_mut(&mut self) -> &mut Vec<LogLine> {
        Arc::make_mut(&mut self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogOp {
    pub op_id: String,
    pub tool: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogTone {
    Ink,
    Muted,
    Ok,
    Danger,
    Cyan,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatStatePulse {
    pub rev: u64,
    pub turn_id: Option<String>,
    pub session_id: String,
    pub agent_id: String,
}

#[derive(Debug, Clone)]
pub struct BusState {
    pub connected: bool,
    pub snapshot_seen: bool,
    pub last_error: Option<String>,
    pub logs: LogBuf,
    /// Note when host HTTP is up but WS is down (or offline).
    pub stub_note: Option<String>,
    /// Set whenever a newer `chat_state` WS pulse arrives.
    pub chat_dirty: bool,
    /// Latest `rev` reported by a `chat_state` WS pulse.
    pub latest_chat_rev: u64,
    /// Most recent `chat_state` WS pulse payload.
    pub latest_chat_state: Option<ChatStatePulse>,
    /// Latest `project_job` (async clone) payload, from a WS pulse or the snapshot.
    pub latest_project_job: Option<Value>,
    pub updated_at: Instant,
}

impl BusState {
    #[cfg(test)]
    pub fn take_chat_dirty(&mut self) -> Option<ChatStatePulse> {
        if !self.chat_dirty {
            return None;
        }
        self.chat_dirty = false;
        self.latest_chat_state.clone()
    }
}

impl Default for BusState {
    fn default() -> Self {
        Self {
            connected: false,
            snapshot_seen: false,
            last_error: Some("not connected".into()),
            logs: default_boot_logs().into(),
            stub_note: None,
            chat_dirty: false,
            latest_chat_rev: 0,
            latest_chat_state: None,
            latest_project_job: None,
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
            op: None,
        },
        LogLine {
            ts: wall_clock(),
            tag: "[IR]".into(),
            message: "No companion payload yet".into(),
            tone: LogTone::Muted,
            op: None,
        },
        LogLine {
            ts: wall_clock(),
            tag: "[OK]".into(),
            message: "Shell chrome up".into(),
            tone: LogTone::Ok,
            op: None,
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
    chat_dirty: Arc<AtomicBool>,
    run_store: Arc<Mutex<RunControlStore>>,
    egui_ctx: Option<egui::Context>,
) {
    std::thread::Builder::new()
        .name("petard-ws-bus".into())
        .spawn(move || {
            let mut seen: HashSet<String> = HashSet::new();
            reconcile_http(
                &slot,
                &mut seen,
                &review_dirty,
                &chat_dirty,
                &run_store,
                egui_ctx.as_ref(),
            );
            loop {
                let up = host_up.lock().map(|g| *g).unwrap_or(false);
                let generation = endpoints::generation();
                let result = run_session(
                    &slot,
                    &mut seen,
                    &review_dirty,
                    &chat_dirty,
                    &run_store,
                    egui_ctx.as_ref(),
                );
                if endpoints::should_reconnect(generation, endpoints::generation()) {
                    set_disconnected(
                        &slot,
                        None,
                        Some(format!(
                            "Reconnecting to {}",
                            endpoints::current().surface_authority()
                        )),
                    );
                    continue;
                }
                match result {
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
                                Some(format!(
                                    "Offline - start surface ({}) for live console",
                                    endpoints::current().surface_authority()
                                ))
                            },
                        );
                        reconcile_http(
                            &slot,
                            &mut seen,
                            &review_dirty,
                            &chat_dirty,
                            &run_store,
                            egui_ctx.as_ref(),
                        );
                    }
                }
                endpoints::sleep_unless_changed(Duration::from_millis(900), generation);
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
    chat_dirty: &Arc<AtomicBool>,
    run_store: &Arc<Mutex<RunControlStore>>,
    egui_ctx: Option<&egui::Context>,
) -> Result<(), String> {
    let generation = endpoints::generation();
    let held = endpoints::hold();
    let (mut ws, _) =
        connect(endpoints::current().ws("/ws")).map_err(|e| format!("connect: {e}"))?;
    drop(held);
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
        let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    }

    let mut idle_ticks = 0u32;
    let mut quiet_reads = 0u32;
    loop {
        if endpoints::should_reconnect(generation, endpoints::generation()) {
            let _ = ws.close(None);
            return Ok(());
        }
        let msg = match ws.read() {
            Ok(m) => m,
            Err(tungstenite::Error::Io(ref e))
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                quiet_reads += 1;
                if !quiet_reads.is_multiple_of(READS_PER_IDLE_TICK) {
                    continue;
                }
                idle_ticks += 1;
                if idle_ticks == 1 || idle_ticks.is_multiple_of(4) {
                    if let Some(v) = fetch_recent_json() {
                        ingest_value(
                            &v,
                            slot,
                            seen,
                            true,
                            review_dirty,
                            chat_dirty,
                            run_store,
                            egui_ctx,
                        );
                    }
                }
                if ws.send(Message::Ping(tungstenite::Bytes::new())).is_err() {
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
                    ingest_value(
                        &v,
                        slot,
                        seen,
                        is_snap,
                        review_dirty,
                        chat_dirty,
                        run_store,
                        egui_ctx,
                    );
                }
                idle_ticks = 0;
                quiet_reads = 0;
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
    chat_dirty: &Arc<AtomicBool>,
    run_store: &Arc<Mutex<RunControlStore>>,
    egui_ctx: Option<&egui::Context>,
) {
    let Some(v) = fetch_recent_json() else {
        return;
    };
    ingest_value(
        &v,
        slot,
        seen,
        true,
        review_dirty,
        chat_dirty,
        run_store,
        egui_ctx,
    );
}

fn fetch_recent_json() -> Option<Value> {
    let _held = crate::endpoints::hold();
    let resp = ureq::get(&endpoints::surface("/events/recent"))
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

fn apply_agent_state_value(
    run_val: &Value,
    envelope: &Value,
    run_store: &Arc<Mutex<RunControlStore>>,
    egui_ctx: Option<&egui::Context>,
) {
    if run_val.is_null() {
        return;
    }
    if let Ok(mut run) = serde_json::from_value::<RunSnapshot>(run_val.clone()) {
        if run.agents.is_empty() {
            if let Some(arr) = envelope.get("agents").and_then(|v| v.as_array()) {
                run.agents = arr
                    .iter()
                    .filter_map(|item| serde_json::from_value(item.clone()).ok())
                    .collect();
            }
        }
        if run.debugger_lease.is_none() {
            if let Some(lease_val) = envelope.get("debugger_lease") {
                run.debugger_lease = serde_json::from_value(lease_val.clone()).ok();
            }
        }
        let updated = run_store
            .lock()
            .map(|mut g| g.apply_run_snapshot(run))
            .unwrap_or(false);
        if updated {
            if let Some(ctx) = egui_ctx {
                ctx.request_repaint();
            }
        }
    }
}

fn parse_chat_state_pulse(v: &Value) -> Option<ChatStatePulse> {
    let rev = v.get("rev").and_then(|x| x.as_u64())?;
    let session_id = v
        .get("session_id")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let turn_id = v
        .get("turn_id")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let agent_id = v
        .get("agent_id")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("primary")
        .to_string();
    Some(ChatStatePulse {
        rev,
        turn_id,
        session_id,
        agent_id,
    })
}

fn apply_chat_state_value(
    v: &Value,
    slot: &Arc<Mutex<BusState>>,
    chat_dirty: &Arc<AtomicBool>,
    egui_ctx: Option<&egui::Context>,
) {
    let Some(pulse) = parse_chat_state_pulse(v) else {
        return;
    };
    let accepted = if let Ok(mut g) = slot.lock() {
        let is_stale = g.latest_chat_state.as_ref().is_some_and(|prev| {
            prev.session_id == pulse.session_id && pulse.rev > 0 && prev.rev >= pulse.rev
        });
        if is_stale {
            false
        } else {
            g.latest_chat_rev = pulse.rev;
            g.latest_chat_state = Some(pulse);
            g.chat_dirty = true;
            g.connected = true;
            g.last_error = None;
            g.stub_note = None;
            g.updated_at = Instant::now();
            true
        }
    } else {
        false
    };
    if accepted {
        chat_dirty.store(true, Ordering::Release);
        if let Some(ctx) = egui_ctx {
            ctx.request_repaint();
        }
    }
}

fn apply_project_job(v: &Value, slot: &Arc<Mutex<BusState>>, egui_ctx: Option<&egui::Context>) {
    if let Ok(mut g) = slot.lock() {
        g.latest_project_job = Some(v.clone());
    }
    if let Some(ctx) = egui_ctx {
        ctx.request_repaint();
    }
}

#[allow(clippy::too_many_arguments)]
fn ingest_value(
    v: &Value,
    slot: &Arc<Mutex<BusState>>,
    seen: &mut HashSet<String>,
    from_snapshot: bool,
    review_dirty: &Arc<AtomicBool>,
    chat_dirty: &Arc<AtomicBool>,
    run_store: &Arc<Mutex<RunControlStore>>,
    egui_ctx: Option<&egui::Context>,
) {
    let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    if is_review_ws_event(kind) {
        review_dirty.store(true, Ordering::Release);
    }
    if kind.starts_with("memory_") && crate::memory::live::push_ws_event(v) {
        if let Some(ctx) = egui_ctx {
            ctx.request_repaint();
        }
    }
    if kind == "facts_changed" && crate::facts::live::push_ws_event(v) {
        if let Some(ctx) = egui_ctx {
            ctx.request_repaint();
        }
    }
    match kind {
        "chat_state" => {
            apply_chat_state_value(v, slot, chat_dirty, egui_ctx);
        }
        "project_job" => apply_project_job(v, slot, egui_ctx),
        "agent_state" => {
            if let Some(run_val) = v.get("run") {
                apply_agent_state_value(run_val, v, run_store, egui_ctx);
            }
            if let Ok(mut g) = slot.lock() {
                g.connected = true;
                g.last_error = None;
                g.stub_note = None;
                g.updated_at = Instant::now();
            }
        }
        "debugger_lease" => {
            let lease = v.get("lease").and_then(|lv| {
                serde_json::from_value::<crate::transport::DebuggerLeaseView>(lv.clone()).ok()
            });
            if let Ok(mut g) = run_store.lock() {
                if let crate::transport::HostRunView::Live(run) = &mut g.view {
                    if run.debugger_lease != lease {
                        run.debugger_lease = lease;
                        if let Some(ctx) = egui_ctx {
                            ctx.request_repaint();
                        }
                    }
                }
            }
        }
        "snapshot" => {
            if let Some(agent_state) = v.get("agent_state") {
                let run_val = agent_state.get("run").unwrap_or(agent_state);
                apply_agent_state_value(run_val, agent_state, run_store, egui_ctx);
            }
            if let Some(chat_state) = v.get("chat_state") {
                apply_chat_state_value(chat_state, slot, chat_dirty, egui_ctx);
            }
            if let Some(job) = v.get("project_job").filter(|j| j.is_object()) {
                apply_project_job(job, slot, egui_ctx);
            }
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
                        if ev_kind == "chat_state" {
                            apply_chat_state_value(ev, slot, chat_dirty, egui_ctx);
                            continue;
                        }
                        if ev_kind == "agent_state" {
                            if let Some(run_val) = ev.get("run") {
                                apply_agent_state_value(run_val, ev, run_store, egui_ctx);
                            }
                        }
                        if ev_kind == "facts_changed" && crate::facts::live::push_ws_event(ev) {
                            if let Some(ctx) = egui_ctx {
                                ctx.request_repaint();
                            }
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
    let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    if kind == "run_gate" {
        let turn_id = v.get("turn_id").and_then(|x| x.as_str()).unwrap_or("?");
        let pause_id = v.get("pause_id").and_then(|x| x.as_u64()).unwrap_or(0);
        let decision = v.get("decision").and_then(|x| x.as_str()).unwrap_or("?");
        let dedup_key = format!("run_gate:{turn_id}:{pause_id}:{decision}");
        if !seen.insert(dedup_key) {
            return;
        }
        let tool = v.get("tool").and_then(|x| x.as_str()).unwrap_or("");
        let summary = v.get("summary").and_then(|x| x.as_str()).unwrap_or("");
        let msg = format!(
            "Gate {decision} {}",
            crate::memory::feed::tool_summary(tool, summary)
        )
        .trim()
        .to_string();
        let tone = match decision {
            "approved" | "stepped" | "resumed" | "fast_forwarded" => LogTone::Ok,
            "stopped" | "discarded" => LogTone::Danger,
            _ => LogTone::Cyan,
        };
        if let Ok(mut g) = slot.lock() {
            push_log(&mut g.logs, "[Gate]", &msg, tone);
            g.updated_at = Instant::now();
        }
        return;
    }
    if kind == "target_interrupted" {
        let ts_ms = v.get("ts_ms").and_then(|x| x.as_u64()).unwrap_or(0);
        let pid = v.get("pid").and_then(|x| x.as_i64()).unwrap_or(0);
        let reason = v.get("reason").and_then(|x| x.as_str()).unwrap_or("pause");
        let dedup_key = format!("target_interrupted:{ts_ms}:{pid}:{reason}");
        if !seen.insert(dedup_key) {
            return;
        }
        if let Ok(mut g) = slot.lock() {
            push_log(
                &mut g.logs,
                "[Agent]",
                &format!("Target pid {pid} interrupted ({reason})"),
                LogTone::Cyan,
            );
            g.updated_at = Instant::now();
        }
        return;
    }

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
        let op = ev.op_id.as_ref().map(|id| LogOp {
            op_id: id.clone(),
            tool: tool.to_string(),
        });
        push_line(
            &mut g.logs,
            LogLine {
                ts: wall_clock(),
                tag: tag.into(),
                message,
                tone,
                op,
            },
        );
        g.updated_at = Instant::now();
    }
}

fn map_started(tool: &str, args: &str) -> (&'static str, String, LogTone) {
    let short = short_args(args);
    match classify(tool) {
        TagKind::Agent => {
            let msg = match tool {
                "step" | "step_over" | "step_out" | "run_to" => {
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
    let failed = ev.error.as_ref().map(|e| !e.is_null()).unwrap_or(false)
        || matches!(ev.status.as_deref(), Some("error" | "failed"));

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
                ("step" | "step_over" | "step_out" | "run_to", _) => {
                    "Step complete. Awaiting command...".into()
                }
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
            if matches!(
                tool,
                "step" | "step_over" | "step_out" | "run_to" | "continue" | "launch" | "attach"
            ) {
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
    if matches!(t.as_str(), "snapshot_ir" | "snapshot_ir_delta" | "project") || t.contains("ir") {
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
    push_line(
        logs,
        LogLine {
            ts: wall_clock(),
            tag: tag.into(),
            message: message.into(),
            tone,
            op: None,
        },
    );
}

fn push_line(logs: &mut Vec<LogLine>, line: LogLine) {
    logs.push(line);
    let excess = logs.len().saturating_sub(LOG_CAP);
    logs.drain(..excess);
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
    use crate::transport::{HostRunView, RunState};

    // #493: step_out and run_to are labelled as step and step_over are.
    #[test]
    fn step_out_and_run_to_log_as_steps() {
        let ev: WireEvent = serde_json::from_value(serde_json::json!({
            "type": "op_ended", "tool": "run_to", "status": "ok",
        }))
        .unwrap();
        for tool in ["step", "step_over", "step_out", "run_to"] {
            let (tag, msg, _) = map_started(tool, "");
            assert_eq!((tag, msg.as_str()), ("[Agent]", "Stepping"), "{tool}");
            let (tag, msg, _) = map_ended(tool, "", &ev);
            assert_eq!(
                (tag, msg.as_str()),
                ("[Agent]", "Step complete. Awaiting command..."),
                "{tool}"
            );
        }
    }

    #[test]
    fn run_gate_console_line_names_the_tool_once() {
        let slot = Arc::new(Mutex::new(BusState::default()));
        let mut seen = HashSet::new();
        for (pause, decision, tool, summary) in [
            (1, "stepped", "write_memory", "write_memory"),
            (2, "resumed", "continue", "continue"),
            (3, "approved", "write_memory", "0x401000 <- 2a"),
        ] {
            let v = serde_json::json!({
                "type": "run_gate", "turn_id": "t1", "pause_id": pause,
                "decision": decision, "tool": tool, "summary": summary,
            });
            emit_event_line(&v, &slot, &mut seen);
        }
        let logs: Vec<String> = slot
            .lock()
            .unwrap()
            .logs
            .iter()
            .filter(|l| l.tag == "[Gate]")
            .map(|l| l.message.clone())
            .collect();
        assert_eq!(
            logs,
            vec![
                "Gate stepped write_memory",
                "Gate resumed continue",
                "Gate approved write_memory 0x401000 <- 2a",
            ]
        );
    }

    #[test]
    fn review_ws_events_set_review_dirty_flag() {
        let slot = Arc::new(Mutex::new(BusState::default()));
        let run_store = Arc::new(Mutex::new(RunControlStore::default()));
        let chat_dirty = Arc::new(AtomicBool::new(false));
        let mut seen = HashSet::new();
        for ev_type in ["projection_updated", "review_decided", "constraint_changed"] {
            let dirty = Arc::new(AtomicBool::new(false));
            let val = serde_json::json!({ "type": ev_type, "revision": 3 });
            ingest_value(
                &val,
                &slot,
                &mut seen,
                false,
                &dirty,
                &chat_dirty,
                &run_store,
                None,
            );
            assert!(
                dirty.load(Ordering::Acquire),
                "expected {ev_type} to mark review_dirty"
            );
        }

        let dirty = Arc::new(AtomicBool::new(false));
        let other = serde_json::json!({ "type": "press_timeline" });
        ingest_value(
            &other,
            &slot,
            &mut seen,
            false,
            &dirty,
            &chat_dirty,
            &run_store,
            None,
        );
        assert!(!dirty.load(Ordering::Acquire));
    }

    #[test]
    fn agent_state_ws_event_updates_run_store_with_seq_ordering() {
        let slot = Arc::new(Mutex::new(BusState::default()));
        let run_store = Arc::new(Mutex::new(RunControlStore::default()));
        let dirty = Arc::new(AtomicBool::new(false));
        let chat_dirty = Arc::new(AtomicBool::new(false));
        let mut seen = HashSet::new();

        let ev_new = serde_json::json!({
            "type": "agent_state",
            "ts_ms": 1764256000000u64,
            "run": {
                "epoch": "s-1",
                "seq": 12,
                "state": "paused",
                "mode": "mutation_gate",
                "pause_id": 4,
                "rounds": { "used": 3, "budget": 8, "nudge": 0, "host_local": 0, "final": false }
            }
        });
        ingest_value(
            &ev_new,
            &slot,
            &mut seen,
            false,
            &dirty,
            &chat_dirty,
            &run_store,
            None,
        );
        assert!(matches!(
            run_store.lock().unwrap().view,
            HostRunView::Live(ref r) if r.seq == 12 && r.state == RunState::Paused
        ));

        // Older seq from WS snapshot must be dropped.
        let snap_old = serde_json::json!({
            "type": "snapshot",
            "agent_state": {
                "epoch": "s-1",
                "seq": 10,
                "state": "running",
                "mode": "semantic_step"
            },
            "events": []
        });
        ingest_value(
            &snap_old,
            &slot,
            &mut seen,
            true,
            &dirty,
            &chat_dirty,
            &run_store,
            None,
        );
        assert!(matches!(
            run_store.lock().unwrap().view,
            HostRunView::Live(ref r) if r.seq == 12 && r.state == RunState::Paused
        ));
    }

    #[test]
    fn chat_state_ws_event_sets_dirty_tracks_rev_and_skips_console_logs() {
        let slot = Arc::new(Mutex::new(BusState::default()));
        let initial_logs = slot.lock().unwrap().logs.len();
        let run_store = Arc::new(Mutex::new(RunControlStore::default()));
        let review_dirty = Arc::new(AtomicBool::new(false));
        let chat_dirty = Arc::new(AtomicBool::new(false));
        let mut seen = HashSet::new();

        let ev = serde_json::json!({
            "type": "chat_state",
            "rev": 7,
            "turn_id": "turn-42",
            "session_id": "sess-1"
        });
        ingest_value(
            &ev,
            &slot,
            &mut seen,
            false,
            &review_dirty,
            &chat_dirty,
            &run_store,
            None,
        );
        assert!(chat_dirty.load(Ordering::Acquire));
        assert!(!review_dirty.load(Ordering::Acquire));

        let pulse = slot.lock().unwrap().take_chat_dirty().expect("chat pulse");
        assert_eq!(pulse.rev, 7);
        assert_eq!(pulse.turn_id.as_deref(), Some("turn-42"));
        assert_eq!(pulse.session_id, "sess-1");
        assert_eq!(pulse.agent_id, "primary");
        assert_eq!(slot.lock().unwrap().latest_chat_rev, 7);
        assert_eq!(slot.lock().unwrap().logs.len(), initial_logs);

        // Stale rev for the same session is ignored.
        chat_dirty.store(false, Ordering::Release);
        let stale = serde_json::json!({
            "type": "chat_state",
            "rev": 6,
            "session_id": "sess-1"
        });
        ingest_value(
            &stale,
            &slot,
            &mut seen,
            false,
            &review_dirty,
            &chat_dirty,
            &run_store,
            None,
        );
        assert!(!chat_dirty.load(Ordering::Acquire));
        assert!(slot.lock().unwrap().take_chat_dirty().is_none());

        // Snapshot carrying a newer rev or new session is accepted.
        let snap = serde_json::json!({
            "type": "snapshot",
            "chat_state": {
                "rev": 2,
                "session_id": "sess-2",
                "agent_id": "worker-1"
            },
            "events": []
        });
        ingest_value(
            &snap,
            &slot,
            &mut seen,
            true,
            &review_dirty,
            &chat_dirty,
            &run_store,
            None,
        );
        assert!(chat_dirty.load(Ordering::Acquire));
        let pulse2 = slot.lock().unwrap().take_chat_dirty().expect("pulse2");
        assert_eq!(pulse2.rev, 2);
        assert_eq!(pulse2.session_id, "sess-2");
        assert_eq!(pulse2.agent_id, "worker-1");
    }
    // #984: a debugger console keeps a real history, so evidence links still find their line.
    #[test]
    fn console_log_keeps_hundreds_of_lines_and_caps_the_rest() {
        let mut logs = Vec::new();
        for i in 0..200 {
            push_log(&mut logs, "[Agent]", &format!("line {i}"), LogTone::Ink);
        }
        assert_eq!(logs.len(), 200, "200 lines are all kept");
        assert_eq!(logs[0].message, "line 0");
        for i in 200..LOG_CAP + 50 {
            push_log(&mut logs, "[Agent]", &format!("line {i}"), LogTone::Ink);
        }
        assert_eq!(logs.len(), LOG_CAP);
        assert_eq!(logs[0].message, "line 50", "the oldest lines go first");
    }
}
