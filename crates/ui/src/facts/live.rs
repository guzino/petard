// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Non-blocking async feed for the Facts tab.
//!
//! All HTTP calls run on short-lived worker threads (`petard-facts-*`) and wake egui via
//! `Context::request_repaint()`. Never blocks the UI thread.

use super::api::{self, FactsApi, FactsApiError, UreqFactsApi};
use super::editor::ConflictState;
use super::model::{
    CompiledFactsDto, FactItemDto, FactsIndexDto, FactsIndexReply, FactsWsEvent, ToolEntryDto,
};
use eframe::egui;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spawner {
    Thread,
    #[cfg(test)]
    Inline,
}

type Job = Box<dyn FnOnce() + Send + 'static>;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FactsLoadState {
    #[default]
    Idle,
    Loading,
    Ready,
    NoProject(String),
    Offline(String),
    Error(String),
}

#[derive(Debug, Default)]
pub struct FactsLiveShared {
    pub project_id: String,
    pub load_state: FactsLoadState,
    pub index: Option<FactsIndexDto>,
    pub inflight_index: bool,
    pub inflight_rescan: bool,
    pub inflight_items: HashSet<String>,
    pub failed_items: HashMap<String, String>,
    pub loaded_items: HashMap<String, FactItemDto>,
    pub saving_items: HashSet<String>,
    pub saved_items: HashMap<String, FactItemDto>,
    pub conflicts: HashMap<String, ConflictState>,
    pub creating_item: bool,
    pub last_created_id: Option<String>,
    pub deleting_item: bool,
    pub last_deleted_id: Option<String>,
    pub compiled: Option<CompiledFactsDto>,
    pub inflight_compiled: bool,
    pub compiled_error: Option<String>,
    pub tools_override: Option<Vec<ToolEntryDto>>,
    pub inflight_tools: bool,
    pub tools_fetched: bool,
    /// `GET /facts/mcp/servers`, fetched with the tool catalog (#165).
    pub mcp_runs: Option<Vec<super::model::McpRunDto>>,
    /// Servers with a Start or Stop on its way, by name.
    pub mcp_pending: HashSet<String>,
    pub pending_refresh: bool,
    pub latest_ws_epoch: u64,
    pub last_endpoint_gen: u64,
    pub pending_toast: Option<(String, bool)>,
}

impl FactsLiveShared {
    pub fn current_epoch(&self) -> u64 {
        self.index.as_ref().map_or(0, |i| i.scan_epoch)
    }

    pub fn apply_ws(&mut self, ev: &FactsWsEvent) -> bool {
        let project_matches = self.project_id.is_empty()
            || ev.project_id.is_empty()
            || self.project_id == ev.project_id;
        let project_switched = !self.project_id.is_empty()
            && !ev.project_id.is_empty()
            && self.project_id != ev.project_id;
        if project_switched {
            self.project_id = ev.project_id.clone();
            self.index = None;
            self.loaded_items.clear();
            self.failed_items.clear();
            self.conflicts.clear();
            self.compiled = None;
            self.tools_override = None;
            self.tools_fetched = false;
            self.mcp_runs = None;
            self.latest_ws_epoch = ev.scan_epoch;
            self.pending_refresh = true;
            return true;
        }
        if project_matches
            && ev.scan_epoch > self.current_epoch()
            && ev.scan_epoch > self.latest_ws_epoch
        {
            self.latest_ws_epoch = ev.scan_epoch;
            self.pending_refresh = true;
            return true;
        }
        false
    }

    fn apply_index(&mut self, idx: FactsIndexDto) {
        if let Some(prev) = &self.index {
            if prev.project_id == idx.project_id && idx.scan_epoch < prev.scan_epoch {
                return;
            }
            if prev.project_id != idx.project_id || prev.index_hash != idx.index_hash {
                self.loaded_items.clear();
                self.failed_items.clear();
            }
        }
        if !idx.project_id.is_empty() {
            self.project_id = idx.project_id.clone();
        }
        self.latest_ws_epoch = self.latest_ws_epoch.max(idx.scan_epoch);
        self.index = Some(idx);
        self.load_state = FactsLoadState::Ready;
        self.pending_refresh = false;
    }

    pub fn merged_index(&self) -> Option<FactsIndexDto> {
        let mut idx = self.index.clone()?;
        for item in &mut idx.items {
            if let Some(full) = self.loaded_items.get(&item.id) {
                if item.etag.is_empty() || full.etag == item.etag {
                    item.body = full.body.clone();
                    item.raw_text = full.raw_text.clone();
                    item.body_omitted = false;
                }
            }
        }
        if let Some(tools) = &self.tools_override {
            if !tools.is_empty() {
                idx.tools = tools.clone();
            }
        }
        match &self.mcp_runs {
            Some(runs) => super::model::apply_mcp_runs(&mut idx, runs),
            None => super::model::add_running_orphans(&mut idx),
        }
        for m in &mut idx.mcp_servers {
            m.pending = self.mcp_pending.contains(&m.name);
        }
        Some(idx)
    }

    pub fn is_item_loading(&self, id: &str) -> bool {
        self.inflight_items.contains(id)
    }

    pub fn is_item_saving(&self, id: &str) -> bool {
        self.saving_items.contains(id)
    }
}

/// Process-wide WS inbox for `facts_changed` events delivered by `crates/ui/src/bus.rs`.
fn ws_inbox() -> &'static Mutex<Vec<FactsWsEvent>> {
    static INBOX: OnceLock<Mutex<Vec<FactsWsEvent>>> = OnceLock::new();
    INBOX.get_or_init(|| Mutex::new(Vec::new()))
}

/// Called by the WS bus for every event; keeps only `facts_changed` events (bounded).
pub fn push_ws_event(v: &serde_json::Value) -> bool {
    let Some(ev) = FactsWsEvent::parse(v) else {
        return false;
    };
    if let Ok(mut q) = ws_inbox().lock() {
        if q.len() >= 128 {
            q.remove(0);
        }
        q.push(ev);
    }
    true
}

/// The toast after a Start or Stop, read from the servers view the host answered with.
fn mcp_toast(
    name: &str,
    rel_path: &str,
    enabled: bool,
    runs: &[super::model::McpRunDto],
) -> (String, bool) {
    if !enabled {
        return (format!("Stopped {name}"), false);
    }
    let orphan = rel_path.starts_with('(');
    let this = runs
        .iter()
        .find(|r| r.name == name && (orphan || r.rel_path == rel_path));
    match this {
        Some(r) if r.started => {
            let n = r.tools.len();
            let noun = if n == 1 { "tool" } else { "tools" };
            (format!("Started {name}: {n} {noun}"), false)
        }
        _ if runs.iter().any(|r| r.name == name && r.started) => (
            format!("{name} from another config already runs; stop it first"),
            true,
        ),
        _ => (format!("{name} did not start"), true),
    }
}

pub struct FactsLiveFeed {
    shared: Arc<Mutex<FactsLiveShared>>,
    api: Arc<dyn FactsApi>,
    spawner: Spawner,
    repaint: Option<egui::Context>,
}

impl std::fmt::Debug for FactsLiveFeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FactsLiveFeed")
            .field("spawner", &self.spawner)
            .finish_non_exhaustive()
    }
}

impl FactsLiveFeed {
    pub fn new(
        api: Arc<dyn FactsApi>,
        spawner: Spawner,
        repaint: Option<egui::Context>,
        project_id: String,
    ) -> Self {
        let shared = FactsLiveShared {
            project_id,
            last_endpoint_gen: crate::endpoints::generation(),
            ..Default::default()
        };
        Self {
            shared: Arc::new(Mutex::new(shared)),
            api,
            spawner,
            repaint,
        }
    }

    pub fn production(ctx: egui::Context, project_id: String) -> Self {
        Self::new(
            Arc::new(UreqFactsApi),
            Spawner::Thread,
            Some(ctx),
            project_id,
        )
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut FactsLiveShared) -> R) -> R {
        let mut g = self.shared.lock().unwrap_or_else(|p| p.into_inner());
        f(&mut g)
    }

    fn spawn(&self, name: &str, job: Job) {
        match self.spawner {
            #[cfg(test)]
            Spawner::Inline => job(),
            Spawner::Thread => {
                let _ = std::thread::Builder::new()
                    .name(format!("petard-facts-{name}"))
                    .spawn(job);
            }
        }
    }

    fn wake(repaint: &Option<egui::Context>) {
        if let Some(ctx) = repaint {
            ctx.request_repaint();
        }
    }

    #[cfg(test)]
    pub fn apply_ws_event(&self, ev: &FactsWsEvent) -> bool {
        let should_refresh = self.with(|s| s.apply_ws(ev));
        if should_refresh {
            self.fetch_index(false);
        }
        should_refresh
    }

    /// Drains any pending `facts_changed` WS events and schedules a refresh if needed.
    pub fn drain_ws_inbox(&self) {
        let events: Vec<FactsWsEvent> = ws_inbox()
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        let mut trigger = false;
        for ev in &events {
            if self.with(|s| s.apply_ws(ev)) {
                trigger = true;
            }
        }
        if trigger {
            self.fetch_index(false);
        }
    }

    /// Ensures the Facts index is loaded (first open, endpoint change, or pending WS invalidation).
    pub fn ensure_loaded(&self) {
        self.drain_ws_inbox();
        let gen = crate::endpoints::generation();
        let need_fetch = self.with(|s| {
            let endpoint_moved = s.last_endpoint_gen != gen;
            if endpoint_moved {
                s.last_endpoint_gen = gen;
                s.index = None;
                s.loaded_items.clear();
                s.failed_items.clear();
                s.tools_override = None;
                s.tools_fetched = false;
                s.pending_refresh = true;
            }
            if s.inflight_index {
                return false;
            }
            s.pending_refresh || matches!(s.load_state, FactsLoadState::Idle)
        });
        if need_fetch {
            self.fetch_index(false);
        }
    }

    /// Non-blocking `GET /api/facts` (with `?since_epoch=N` unless `force_full` is true).
    pub fn fetch_index(&self, force_full: bool) {
        let since_epoch = self.with(|s| {
            if s.inflight_index {
                return None;
            }
            s.inflight_index = true;
            s.pending_refresh = false;
            if s.index.is_none() {
                s.load_state = FactsLoadState::Loading;
            }
            let epoch = if force_full { 0 } else { s.current_epoch() };
            Some(epoch)
        });
        let Some(epoch) = since_epoch else {
            return;
        };
        let api = Arc::clone(&self.api);
        let shared = Arc::clone(&self.shared);
        let repaint = self.repaint.clone();
        self.spawn(
            "index",
            Box::new(move || {
                let res = api::fetch_index(api.as_ref(), (epoch > 0).then_some(epoch));
                if let Ok(mut s) = shared.lock() {
                    s.inflight_index = false;
                    match res {
                        Ok(FactsIndexReply::Unchanged { scan_epoch }) => {
                            s.latest_ws_epoch = s.latest_ws_epoch.max(scan_epoch);
                            if s.index.is_some() {
                                s.load_state = FactsLoadState::Ready;
                            }
                        }
                        Ok(FactsIndexReply::Full(idx)) => {
                            s.apply_index(*idx);
                        }
                        Err(FactsApiError::NoProject(m)) => {
                            s.index = None;
                            s.load_state = FactsLoadState::NoProject(m);
                        }
                        Err(FactsApiError::Offline(m)) => {
                            if s.index.is_none() {
                                s.load_state = FactsLoadState::Offline(m);
                            } else {
                                s.pending_toast = Some((format!("Surface offline: {m}"), true));
                            }
                        }
                        Err(e) => {
                            if s.index.is_none() {
                                s.load_state = FactsLoadState::Error(e.message());
                            } else {
                                s.pending_toast = Some((e.message(), true));
                            }
                        }
                    }
                }
                Self::wake(&repaint);
            }),
        );
    }

    /// Non-blocking `POST /api/facts/rescan`.
    pub fn rescan(&self) {
        let should_run = self.with(|s| {
            if s.inflight_rescan {
                return false;
            }
            s.inflight_rescan = true;
            if s.index.is_none() {
                s.load_state = FactsLoadState::Loading;
            }
            true
        });
        if !should_run {
            return;
        }
        let api = Arc::clone(&self.api);
        let shared = Arc::clone(&self.shared);
        let repaint = self.repaint.clone();
        self.spawn(
            "rescan",
            Box::new(move || {
                let res = api::rescan(api.as_ref());
                if let Ok(mut s) = shared.lock() {
                    s.inflight_rescan = false;
                    match res {
                        Ok(idx) => {
                            s.apply_index(idx);
                            s.pending_toast = Some(("Facts rescanned".into(), false));
                        }
                        Err(FactsApiError::NoProject(m)) => {
                            s.index = None;
                            s.load_state = FactsLoadState::NoProject(m);
                        }
                        Err(FactsApiError::Offline(m)) => {
                            if s.index.is_none() {
                                s.load_state = FactsLoadState::Offline(m.clone());
                            }
                            s.pending_toast = Some((format!("Rescan failed: {m}"), true));
                        }
                        Err(e) => {
                            s.pending_toast =
                                Some((format!("Rescan failed: {}", e.message()), true));
                        }
                    }
                }
                Self::wake(&repaint);
            }),
        );
    }

    /// Lazy non-blocking `GET /api/facts/items/{id}` when `body_omitted == true`.
    pub fn ensure_item_body(&self, id: &str) {
        let should_fetch = self.with(|s| {
            if s.inflight_items.contains(id)
                || s.loaded_items.contains_key(id)
                || s.failed_items.contains_key(id)
            {
                return false;
            }
            s.inflight_items.insert(id.to_string());
            true
        });
        if !should_fetch {
            return;
        }
        let item_id = id.to_string();
        let api = Arc::clone(&self.api);
        let shared = Arc::clone(&self.shared);
        let repaint = self.repaint.clone();
        self.spawn(
            "item",
            Box::new(move || {
                let res = api::fetch_item(api.as_ref(), &item_id);
                if let Ok(mut s) = shared.lock() {
                    s.inflight_items.remove(&item_id);
                    match res {
                        Ok(reply) => {
                            s.loaded_items.insert(item_id, reply.item);
                        }
                        Err(e) => {
                            s.failed_items.insert(item_id, e.message());
                        }
                    }
                }
                Self::wake(&repaint);
            }),
        );
    }

    /// Non-blocking `GET /api/facts/compiled` (with optional `paths_csv`).
    pub fn fetch_compiled(&self, paths_csv: &str) {
        let should_run = self.with(|s| {
            if s.inflight_compiled {
                return false;
            }
            s.inflight_compiled = true;
            s.compiled_error = None;
            true
        });
        if !should_run {
            return;
        }
        let paths = paths_csv.to_string();
        let api = Arc::clone(&self.api);
        let shared = Arc::clone(&self.shared);
        let repaint = self.repaint.clone();
        self.spawn(
            "compiled",
            Box::new(move || {
                let res = api::fetch_compiled(api.as_ref(), &paths);
                if let Ok(mut s) = shared.lock() {
                    s.inflight_compiled = false;
                    match res {
                        Ok(c) => {
                            s.compiled = Some(c);
                            s.compiled_error = None;
                        }
                        Err(e) => {
                            s.compiled_error = Some(e.message());
                        }
                    }
                }
                Self::wake(&repaint);
            }),
        );
    }

    /// Non-blocking `GET /api/facts/tools` (gracefully ignored on 404/405 until H5 merges).
    pub fn ensure_tools_loaded(&self) {
        let should_run = self.with(|s| {
            if s.inflight_tools || s.tools_fetched {
                return false;
            }
            s.inflight_tools = true;
            true
        });
        if !should_run {
            return;
        }
        let api = Arc::clone(&self.api);
        let shared = Arc::clone(&self.shared);
        let repaint = self.repaint.clone();
        self.spawn(
            "tools",
            Box::new(move || {
                let res = api::fetch_tools(api.as_ref());
                let runs = api::fetch_mcp_servers(api.as_ref()).ok();
                if let Ok(mut s) = shared.lock() {
                    s.inflight_tools = false;
                    s.tools_fetched = true;
                    if let Ok(tools) = res {
                        s.tools_override = Some(tools);
                    }
                    s.mcp_runs = runs;
                }
                Self::wake(&repaint);
            }),
        );
    }

    /// Non-blocking start or stop of a project MCP server (#165); the tool catalog is
    /// fetched again after.
    pub fn set_mcp_server(&self, name: &str, rel_path: &str, fingerprint: &str, enabled: bool) {
        let (name, rel_path, fingerprint) = (
            name.to_string(),
            rel_path.to_string(),
            fingerprint.to_string(),
        );
        // One request per server at a time: a second click waits for the first reply.
        if !self.with(|s| s.mcp_pending.insert(name.clone())) {
            return;
        }
        let api = Arc::clone(&self.api);
        let shared = Arc::clone(&self.shared);
        let repaint = self.repaint.clone();
        self.spawn(
            "mcp-server",
            Box::new(move || {
                let res =
                    api::set_mcp_server(api.as_ref(), &name, &rel_path, &fingerprint, enabled);
                if let Ok(mut s) = shared.lock() {
                    s.mcp_pending.remove(&name);
                    s.tools_fetched = false;
                    if matches!(&res, Err(e) if e.message().contains("changed since")) {
                        // The config changed after the person looked: show it again.
                        s.index = None;
                    }
                    s.pending_toast = Some(match res {
                        Ok(runs) => {
                            let toast = mcp_toast(&name, &rel_path, enabled, &runs);
                            s.mcp_runs = Some(runs);
                            toast
                        }
                        Err(e) => (format!("{name}: {}", e.message()), true),
                    });
                }
                Self::wake(&repaint);
            }),
        );
    }

    /// Non-blocking `PATCH /api/facts/tools/{percent_encoded_id}` with `{ "attached": bool }`
    /// (graceful 404/405 toast until H5 merges).
    pub fn toggle_tool_attach(&self, tool_id: &str, attached: bool) {
        let id = tool_id.to_string();
        let api = Arc::clone(&self.api);
        let shared = Arc::clone(&self.shared);
        let repaint = self.repaint.clone();
        self.spawn(
            "tool-toggle",
            Box::new(move || {
                let res = api::patch_tool_attach(api.as_ref(), &id, attached);
                if let Ok(mut s) = shared.lock() {
                    match res {
                        Ok(Some(updated)) => {
                            let display_name = if updated.name.is_empty() {
                                id.clone()
                            } else {
                                updated.name.clone()
                            };
                            if let Some(list) = &mut s.tools_override {
                                if let Some(slot) =
                                    list.iter_mut().find(|t| t.id == updated.id || t.id == id)
                                {
                                    *slot = updated.clone();
                                }
                            }
                            if let Some(idx) = &mut s.index {
                                if let Some(slot) = idx
                                    .tools
                                    .iter_mut()
                                    .find(|t| t.id == updated.id || t.id == id)
                                {
                                    *slot = updated;
                                }
                            }
                            let verb = if attached { "Attached" } else { "Detached" };
                            s.pending_toast = Some((format!("{verb} {display_name}"), false));
                        }
                        Ok(None) => {
                            s.tools_fetched = false;
                            let verb = if attached { "Attached" } else { "Detached" };
                            s.pending_toast = Some((format!("{verb} {id}"), false));
                        }
                        Err(FactsApiError::Unsupported(_)) => {
                            s.pending_toast = Some((
                                "Tool attach toggle requires host Tools API (H5)".into(),
                                false,
                            ));
                        }
                        Err(e) => {
                            s.pending_toast = Some((e.message(), true));
                        }
                    }
                }
                Self::wake(&repaint);
            }),
        );
    }

    /// Non-blocking content/frontmatter `PUT /api/facts/items/{id}` with `expected_etag`.
    /// On 409 `etag_mismatch`, records a `ConflictState` for the inline conflict banner.
    pub fn save_item_content(&self, id: &str, payload: Value) {
        let should_run = self.with(|s| {
            if s.saving_items.contains(id) {
                return false;
            }
            s.saving_items.insert(id.to_string());
            true
        });
        if !should_run {
            return;
        }
        let item_id = id.to_string();
        let api = Arc::clone(&self.api);
        let shared = Arc::clone(&self.shared);
        let repaint = self.repaint.clone();
        self.spawn(
            "save",
            Box::new(move || {
                let res = api::put_item_content(api.as_ref(), &item_id, &payload);
                if let Ok(mut s) = shared.lock() {
                    s.saving_items.remove(&item_id);
                    match res {
                        Ok(Some(updated)) => {
                            s.conflicts.remove(&item_id);
                            if let Some(idx) = &mut s.index {
                                if let Some(slot) =
                                    idx.items.iter_mut().find(|i| i.id == updated.id)
                                {
                                    *slot = updated.clone();
                                }
                            }
                            s.loaded_items.insert(updated.id.clone(), updated.clone());
                            s.saved_items.insert(item_id, updated);
                            s.pending_toast = Some(("Saved Facts item".into(), false));
                        }
                        Ok(None) => {
                            s.conflicts.remove(&item_id);
                            s.pending_refresh = true;
                            s.pending_toast = Some(("Saved Facts item".into(), false));
                        }
                        Err(FactsApiError::EtagMismatch { message, current }) => {
                            s.conflicts.insert(
                                item_id.clone(),
                                ConflictState {
                                    item_id,
                                    message,
                                    current: current.map(|b| *b),
                                },
                            );
                        }
                        Err(FactsApiError::Unsupported(_)) => {
                            s.pending_toast = Some((
                                "Content editing requires host atomic-edit API (H4)".into(),
                                false,
                            ));
                        }
                        Err(e) => {
                            s.pending_toast = Some((format!("Save failed: {}", e.message()), true));
                        }
                    }
                }
                Self::wake(&repaint);
            }),
        );
    }

    /// Non-blocking `POST /api/facts/items` for `+ New` creation flow.
    pub fn create_item(&self, payload: Value) {
        let should_run = self.with(|s| {
            if s.creating_item {
                return false;
            }
            s.creating_item = true;
            true
        });
        if !should_run {
            return;
        }
        let api = Arc::clone(&self.api);
        let shared = Arc::clone(&self.shared);
        let repaint = self.repaint.clone();
        self.spawn(
            "create",
            Box::new(move || {
                let res = api::post_create_item(api.as_ref(), &payload);
                if let Ok(mut s) = shared.lock() {
                    s.creating_item = false;
                    match res {
                        Ok(Some(item)) => {
                            let new_id = item.id.clone();
                            if let Some(idx) = &mut s.index {
                                idx.items.push(item.clone());
                            }
                            s.loaded_items.insert(new_id.clone(), item);
                            s.last_created_id = Some(new_id);
                            s.pending_refresh = true;
                            s.pending_toast = Some(("Created Facts item".into(), false));
                        }
                        Ok(None) => {
                            s.last_created_id = Some(String::new());
                            s.pending_refresh = true;
                            s.pending_toast = Some(("Created Facts item".into(), false));
                        }
                        Err(FactsApiError::Unsupported(_)) => {
                            s.pending_toast = Some((
                                "Creating Facts items requires host write API (H4)".into(),
                                false,
                            ));
                        }
                        Err(e) => {
                            s.pending_toast =
                                Some((format!("Create failed: {}", e.message()), true));
                        }
                    }
                }
                Self::wake(&repaint);
            }),
        );
    }

    /// Non-blocking `DELETE /api/facts/items/{id}?mode=unlink|delete_file[&expected_etag=...]`.
    pub fn delete_item(&self, id: &str, mode: &str, expected_etag: Option<&str>) {
        let should_run = self.with(|s| {
            if s.deleting_item {
                return false;
            }
            s.deleting_item = true;
            true
        });
        if !should_run {
            return;
        }
        let item_id = id.to_string();
        let mode_s = mode.to_string();
        let etag_s = expected_etag.map(String::from);
        let api = Arc::clone(&self.api);
        let shared = Arc::clone(&self.shared);
        let repaint = self.repaint.clone();
        self.spawn(
            "delete",
            Box::new(move || {
                let res = api::delete_item(api.as_ref(), &item_id, &mode_s, etag_s.as_deref());
                if let Ok(mut s) = shared.lock() {
                    s.deleting_item = false;
                    match res {
                        Ok(reply) => {
                            let removed = if reply.removed_id.is_empty() {
                                item_id.clone()
                            } else {
                                reply.removed_id
                            };
                            if let Some(idx) = &mut s.index {
                                idx.items.retain(|i| i.id != removed);
                            }
                            s.loaded_items.remove(&removed);
                            s.conflicts.remove(&removed);
                            s.last_deleted_id = Some(removed);
                            s.pending_refresh = true;
                            let verb = if mode_s == "unlink" {
                                "Unlinked item"
                            } else {
                                "Moved item to .petard/trash/"
                            };
                            s.pending_toast = Some((verb.into(), false));
                        }
                        Err(FactsApiError::Unsupported(_)) => {
                            s.pending_toast = Some((
                                "Deleting Facts items requires host write API (H4)".into(),
                                false,
                            ));
                        }
                        Err(e) => {
                            s.pending_toast =
                                Some((format!("Delete failed: {}", e.message()), true));
                        }
                    }
                }
                Self::wake(&repaint);
            }),
        );
    }

    /// Wires untrusted-repo Trust CTA to `POST /api/facts/import` (`{ mode: "trust_repo", trusted: true }`).
    pub fn trust_repo(&self) {
        let api = Arc::clone(&self.api);
        let shared = Arc::clone(&self.shared);
        let repaint = self.repaint.clone();
        self.spawn(
            "trust",
            Box::new(move || {
                let res = api::post_trust_repo(api.as_ref(), true);
                if let Ok(mut s) = shared.lock() {
                    match res {
                        Ok(Some(idx)) => {
                            s.apply_index(idx);
                            s.pending_toast = Some(("Repository rules trusted".into(), false));
                        }
                        Ok(None) => {
                            s.pending_refresh = true;
                            s.pending_toast = Some(("Repository rules trusted".into(), false));
                        }
                        Err(FactsApiError::Unsupported(_)) => {
                            s.pending_toast =
                                Some(("Trust repo requires host write API (H2)".into(), false));
                        }
                        Err(e) => {
                            s.pending_toast = Some((e.message(), true));
                        }
                    }
                }
                Self::wake(&repaint);
            }),
        );
    }

    /// Wires Detected file Link CTA to `POST /api/facts/import` (`{ paths, mode: "link" }`).
    pub fn link_detected(&self, rel_path: &str) {
        self.run_import_mutation(
            "link",
            vec![rel_path.to_string()],
            "link",
            &format!("Linked {rel_path}"),
            "Link detected file requires host write API (H2)",
        );
    }

    /// Wires Detected file Copy CTA to `POST /api/facts/import` (`{ paths, mode: "copy" }`).
    pub fn copy_detected(&self, rel_path: &str) {
        self.run_import_mutation(
            "copy",
            vec![rel_path.to_string()],
            "copy",
            &format!("Imported copy of {rel_path}"),
            "Copy detected file requires host write API (H2)",
        );
    }

    /// Wires Detected file Ignore/Restore CTA to `POST /api/facts/import` (`mode: "ignore"|"unignore"`).
    pub fn ignore_detected(&self, rel_path: &str, ignored: bool) {
        let (mode, ok_msg) = if ignored {
            ("ignore", format!("Ignored {rel_path}"))
        } else {
            ("unignore", format!("Restored {rel_path}"))
        };
        self.run_import_mutation(
            mode,
            vec![rel_path.to_string()],
            mode,
            &ok_msg,
            "Ignore detected file requires host write API (H2)",
        );
    }

    fn run_import_mutation(
        &self,
        job_name: &str,
        paths: Vec<String>,
        mode: &'static str,
        ok_msg: &str,
        unsupported_msg: &str,
    ) {
        let api = Arc::clone(&self.api);
        let shared = Arc::clone(&self.shared);
        let repaint = self.repaint.clone();
        let ok_msg = ok_msg.to_string();
        let unsupported_msg = unsupported_msg.to_string();
        self.spawn(
            job_name,
            Box::new(move || {
                let res = api::post_import(api.as_ref(), &paths, mode);
                if let Ok(mut s) = shared.lock() {
                    match res {
                        Ok(Some(idx)) => {
                            s.apply_index(idx);
                            s.pending_toast = Some((ok_msg, false));
                        }
                        Ok(None) => {
                            s.pending_refresh = true;
                            s.pending_toast = Some((ok_msg, false));
                        }
                        Err(FactsApiError::Unsupported(_)) => {
                            s.pending_toast = Some((unsupported_msg, false));
                        }
                        Err(e) => {
                            s.pending_toast = Some((e.message(), true));
                        }
                    }
                }
                Self::wake(&repaint);
            }),
        );
    }

    /// Wires override-only Enable/Disable toggle to `PUT /api/facts/items/{id}` (`{ "enabled": bool }`,
    /// no `expected_etag` per Section 6).
    pub fn toggle_item_enabled(&self, id: &str, enabled: bool) {
        let item_id = id.to_string();
        let api = Arc::clone(&self.api);
        let shared = Arc::clone(&self.shared);
        let repaint = self.repaint.clone();
        self.spawn(
            "toggle",
            Box::new(move || {
                let res = api::put_item_override(api.as_ref(), &item_id, enabled);
                if let Ok(mut s) = shared.lock() {
                    match res {
                        Ok(Some(updated)) => {
                            if let Some(idx) = &mut s.index {
                                if let Some(slot) =
                                    idx.items.iter_mut().find(|i| i.id == updated.id)
                                {
                                    *slot = updated;
                                }
                            }
                            let label = if enabled { "Enabled" } else { "Disabled" };
                            s.pending_toast = Some((format!("{label} item"), false));
                        }
                        Ok(None) => {
                            s.pending_refresh = true;
                            let label = if enabled { "Enabled" } else { "Disabled" };
                            s.pending_toast = Some((format!("{label} item"), false));
                        }
                        Err(FactsApiError::Unsupported(_)) => {
                            s.pending_toast = Some((
                                "Enable/disable toggle requires host write API (H2)".into(),
                                false,
                            ));
                        }
                        Err(e) => {
                            s.pending_toast = Some((e.message(), true));
                        }
                    }
                }
                Self::wake(&repaint);
            }),
        );
    }

    pub fn take_toast(&self) -> Option<(String, bool)> {
        self.with(|s| s.pending_toast.take())
    }
}
