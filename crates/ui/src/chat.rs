// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Host chat client for the Agents tab via surface `:7410` proxies.

use serde::Deserialize;
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SURFACE: &str = "http://127.0.0.1:7410";
const HOST: &str = "http://127.0.0.1:7420";

/// Persistent egui widget ID for the Agents chat composer TextEdit (focused by bottom-bar Play when idle).
pub const COMPOSER_DRAFT_ID: &str = "agents_chat_draft";

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChatMessage {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChatProject {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub mount_status: String,
}

#[derive(Debug, Clone)]
pub struct ChatState {
    pub reachable: bool,
    pub host_status: String,
    pub session_id: String,
    pub provider: String,
    pub provider_ready: bool,
    pub project: Option<ChatProject>,
    pub messages: Vec<ChatMessage>,
    pub last_error: Option<String>,
    pub action_error: Option<String>,
    pub busy: bool,
    pub sending: bool,
}

impl Default for ChatState {
    fn default() -> Self {
        Self {
            reachable: false,
            host_status: String::new(),
            session_id: String::new(),
            provider: String::new(),
            provider_ready: false,
            project: None,
            messages: Vec::new(),
            last_error: None,
            action_error: None,
            busy: false,
            sending: false,
        }
    }
}

impl ChatState {
    pub fn has_chat_project(&self) -> bool {
        self.project
            .as_ref()
            .is_some_and(|p| p.kind == "chat" && !p.id.is_empty())
    }

    pub fn turn_busy(&self) -> bool {
        matches!(
            self.host_status.as_str(),
            "starting" | "running" | "pausing" | "paused" | "stopping"
        ) || self.busy
            || self.sending
    }
}

#[derive(Debug, Deserialize)]
struct StatusBody {
    #[serde(default)]
    status: String,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    provider_ready: bool,
    #[serde(default)]
    last_error: Option<String>,
    #[serde(default)]
    project: Option<ChatProject>,
    #[serde(default)]
    chat: Vec<ChatMessage>,
}

#[derive(Debug, Deserialize)]
struct ChatGetBody {
    #[serde(default)]
    chat: Vec<ChatMessage>,
    #[serde(default)]
    project: Option<ChatProject>,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    provider_ready: bool,
}

#[derive(Debug, Deserialize)]
struct ActionBody {
    #[serde(default)]
    ok: Option<bool>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    last_error: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    provider_ready: bool,
    #[serde(default)]
    project: Option<ChatProject>,
    #[serde(default)]
    chat: Vec<ChatMessage>,
}

/// Merge a successful `/api/host/status` (or host `/status`) payload into chat state.
pub fn apply_status_json(state: &mut ChatState, value: serde_json::Value) {
    match serde_json::from_value::<StatusBody>(value) {
        Ok(body) => {
            state.reachable = true;
            if !state.sending && !state.busy {
                state.host_status = body.status;
                state.session_id = body.session_id;
                state.provider = body.provider;
                state.provider_ready = body.provider_ready;
                state.last_error = body.last_error;
                state.project = body.project;
                // Status chat can lag /api/chat; only adopt when it grows or matches.
                if body.chat.len() >= state.messages.len() {
                    state.messages = body.chat;
                }
            }
        }
        Err(e) => {
            state.reachable = false;
            state.action_error = Some(format!("bad status json: {e}"));
        }
    }
}

pub fn mark_unreachable(state: &mut ChatState) {
    state.reachable = false;
    if state.host_status.is_empty() {
        state.host_status = "offline".into();
    }
}

fn try_urls(path_surface: &str, path_host: &str) -> [(String, String); 2] {
    [
        ("surface".into(), format!("{SURFACE}{path_surface}")),
        ("host".into(), format!("{HOST}{path_host}")),
    ]
}

fn get_json(path_surface: &str, path_host: &str) -> Result<serde_json::Value, String> {
    let mut last = "unreachable".to_string();
    for (_src, url) in try_urls(path_surface, path_host) {
        match ureq::get(&url).timeout(Duration::from_millis(1200)).call() {
            Ok(resp) => {
                return resp
                    .into_json::<serde_json::Value>()
                    .map_err(|e| format!("bad json: {e}"));
            }
            Err(e) => last = e.to_string(),
        }
    }
    Err(last)
}

fn post_json(
    path_surface: &str,
    path_host: &str,
    body: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let mut last = "unreachable".to_string();
    for (_src, url) in try_urls(path_surface, path_host) {
        let result = match &body {
            Some(v) => ureq::post(&url)
                .timeout(Duration::from_secs(30))
                .send_json(v.clone()),
            None => ureq::post(&url).timeout(Duration::from_secs(30)).call(),
        };
        match result {
            Ok(resp) => {
                return resp
                    .into_json::<serde_json::Value>()
                    .map_err(|e| format!("bad json: {e}"));
            }
            Err(e) => last = e.to_string(),
        }
    }
    Err(last)
}

pub fn refresh_chat(slot: &Arc<Mutex<ChatState>>) {
    match get_json("/api/chat", "/chat") {
        Ok(value) => {
            if let Ok(mut g) = slot.lock() {
                if g.sending || g.busy {
                    return;
                }
                match serde_json::from_value::<ChatGetBody>(value) {
                    Ok(body) => {
                        g.reachable = true;
                        g.messages = body.chat;
                        g.project = body.project;
                        if !body.provider.is_empty() {
                            g.provider = body.provider;
                        }
                        g.provider_ready = body.provider_ready;
                    }
                    Err(e) => g.action_error = Some(format!("bad chat json: {e}")),
                }
            }
        }
        Err(e) => {
            if let Ok(mut g) = slot.lock() {
                if !g.reachable {
                    g.action_error = Some(e);
                }
            }
        }
    }
}

pub fn attach(slot: Arc<Mutex<ChatState>>) {
    std::thread::Builder::new()
        .name("petard-chat-attach".into())
        .spawn(move || {
            if let Ok(mut g) = slot.lock() {
                g.busy = true;
                g.action_error = None;
            }
            let result = post_json("/api/host/start", "/start", None);
            if let Ok(mut g) = slot.lock() {
                g.busy = false;
                match result {
                    Ok(value) => apply_action(&mut g, value),
                    Err(e) => g.action_error = Some(format!("attach failed: {e}")),
                }
            }
        })
        .ok();
}

pub fn ensure_chat_project(slot: Arc<Mutex<ChatState>>) {
    std::thread::Builder::new()
        .name("petard-chat-project".into())
        .spawn(move || {
            if let Ok(mut g) = slot.lock() {
                g.busy = true;
                g.action_error = None;
            }
            let body = json!({
                "name": "sandbox",
                "kind": "chat",
                "toolchain": "none",
            });
            let result = post_json("/api/project", "/project", Some(body));
            if let Ok(mut g) = slot.lock() {
                g.busy = false;
                match result {
                    Ok(value) => {
                        apply_action(&mut g, value);
                        // Project create clears/seeds chat on the host; pull history.
                        drop(g);
                        refresh_chat(&slot);
                    }
                    Err(e) => g.action_error = Some(format!("project failed: {e}")),
                }
            }
        })
        .ok();
}

pub fn send_message(slot: Arc<Mutex<ChatState>>, message: String) {
    let message = message.trim().to_string();
    if message.is_empty() {
        return;
    }
    std::thread::Builder::new()
        .name("petard-chat-send".into())
        .spawn(move || {
            if let Ok(mut g) = slot.lock() {
                g.sending = true;
                g.action_error = None;
                g.messages.push(ChatMessage {
                    role: "user".into(),
                    text: message.clone(),
                });
                g.messages.push(ChatMessage {
                    role: "assistant".into(),
                    text: "Sending…".into(),
                });
            }
            let body = json!({ "message": message });
            let result = post_json("/api/chat", "/chat", Some(body));
            if let Ok(mut g) = slot.lock() {
                g.sending = false;
                match result {
                    Ok(value) => {
                        apply_action(&mut g, value);
                        drop(g);
                        refresh_chat(&slot);
                    }
                    Err(e) => {
                        g.action_error = Some(format!("send failed: {e}"));
                        if let Some(last) = g.messages.last_mut() {
                            if last.role == "assistant" {
                                last.text = format!("Send failed: {e}");
                            }
                        }
                    }
                }
            }
        })
        .ok();
}

fn apply_action(state: &mut ChatState, value: serde_json::Value) {
    match serde_json::from_value::<ActionBody>(value.clone()) {
        Ok(body) => {
            state.reachable = true;
            if body.ok == Some(false) {
                state.action_error = body
                    .error
                    .or(body.last_error)
                    .or_else(|| Some("request rejected".into()));
            } else {
                state.action_error = body.error.or(body.last_error);
            }
            if !body.status.is_empty() {
                state.host_status = body.status;
            }
            if !body.session_id.is_empty() {
                state.session_id = body.session_id;
            }
            if !body.provider.is_empty() {
                state.provider = body.provider;
            }
            state.provider_ready = body.provider_ready;
            if body.project.is_some() {
                state.project = body.project;
            }
            if !body.chat.is_empty() {
                state.messages = body.chat;
            }
        }
        Err(_) => {
            // Status-shaped payloads still useful.
            apply_status_json(state, value);
        }
    }
}
