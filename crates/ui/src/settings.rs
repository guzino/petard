// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Local UI settings: a versioned, human-readable `settings.json` next to eframe's `data\`
//! directory. Window geometry and Review pane keys stay in eframe storage (`app.ron`); run
//! policy stays on the host. Nothing here ever holds a token or other secret.

use crate::endpoints::{self, Endpoints};
use crate::transport::StepMode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 3: the start page default moved from IR Graph to Agents.
pub const SETTINGS_VERSION: u32 = 3;
pub const FILE_NAME: &str = "settings.json";
pub const UI_SCALE_MIN: f32 = 0.8;
pub const UI_SCALE_MAX: f32 = 1.5;
pub const CODE_FONT_MIN: f32 = crate::review::layout::CODE_FONT_MIN;
pub const CODE_FONT_MAX: f32 = crate::review::layout::CODE_FONT_MAX;
const SAVE_DEBOUNCE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    pub version: u32,
    pub connection: ConnectionSettings,
    pub run: RunSettings,
    pub display: DisplaySettings,
    pub layout: LayoutSettings,
    pub projects: ProjectsSettings,
    /// Non-secret model prefs. The API key is never a field here.
    pub model: ModelSettings,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            connection: ConnectionSettings::default(),
            run: RunSettings::default(),
            display: DisplaySettings::default(),
            layout: LayoutSettings::default(),
            projects: ProjectsSettings::default(),
            model: ModelSettings::default(),
        }
    }
}

/// Toolchains New Project offers; anything else in `settings.json` falls back to `none`.
pub const PROJECT_TOOLCHAINS: &[&str] = &[
    "none",
    "c-gnu",
    "python3",
    "node22",
    "rust-stable",
    "go-stable",
];

/// Providers the Settings model row can apply. Anything else falls back to `stub`. The
/// host's `scripted` test provider is left out: it is gated on the host's environment (#982).
pub const MODEL_PROVIDERS: &[&str] = &["stub", "openai", "xai", "openrouter", "gemini"];

pub const MODEL_ROUNDS_MAX: u32 = 64;

/// Saved model prefs. `applied` is false until the user clicks Apply, so a fresh
/// install does not override the host's env config.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelSettings {
    pub provider: String,
    pub model: String,
    pub fast_model: String,
    pub base_url: String,
    pub max_rounds: u32,
    /// The user set chat rounds. A fresh install stays false so env budget is left alone.
    #[serde(default)]
    pub rounds_set: bool,
    pub applied: bool,
    /// Summarize older history automatically when a request nears the context limit.
    #[serde(default = "default_auto_summarize")]
    pub auto_summarize: bool,
    /// Where that happens, in percent of the context window (50-95).
    #[serde(default = "default_auto_summarize_percent")]
    pub auto_summarize_percent: u8,
    /// The user changed auto-summarize here; until then the host's own default stands.
    #[serde(default)]
    pub auto_set: bool,
    /// Short follow-ups to a live session start on the fast model (#378).
    #[serde(default = "default_fast_lane")]
    pub fast_lane: bool,
    /// The user changed the fast lane here; until then the host's default (on) stands.
    #[serde(default)]
    pub fast_lane_set: bool,
}

fn default_fast_lane() -> bool {
    true
}

fn default_auto_summarize() -> bool {
    true
}

fn default_auto_summarize_percent() -> u8 {
    AUTO_SUMMARIZE_DEFAULT_PERCENT
}

pub const AUTO_SUMMARIZE_DEFAULT_PERCENT: u8 = 80;
pub const AUTO_SUMMARIZE_MIN_PERCENT: u8 = 50;
pub const AUTO_SUMMARIZE_MAX_PERCENT: u8 = 95;

impl Default for ModelSettings {
    fn default() -> Self {
        Self {
            provider: "stub".into(),
            model: String::new(),
            fast_model: String::new(),
            base_url: String::new(),
            max_rounds: 8,
            rounds_set: false,
            applied: false,
            auto_summarize: true,
            auto_summarize_percent: AUTO_SUMMARIZE_DEFAULT_PERCENT,
            auto_set: false,
            fast_lane: true,
            fast_lane_set: false,
        }
    }
}

impl ModelSettings {
    /// Body for `POST /model`. Empty model fields are JSON null (provider default).
    /// Never includes an API key.
    pub fn post_body(&self) -> Value {
        let field = |value: &str| {
            if value.is_empty() {
                Value::Null
            } else {
                json!(value)
            }
        };
        json!({
            "provider": self.provider,
            "model": field(&self.model),
            "fast_model": field(&self.fast_model),
            "base_url": field(&self.base_url),
            "max_rounds": self.max_rounds,
        })
    }

    /// Body for an auto-summarize change (`POST /model` takes these off before the model
    /// fields).
    pub fn auto_summarize_body(&self) -> Value {
        json!({
            "auto_summarize": self.auto_summarize,
            "auto_summarize_percent": self.auto_summarize_percent
                .clamp(AUTO_SUMMARIZE_MIN_PERCENT, AUTO_SUMMARIZE_MAX_PERCENT),
        })
    }

    /// Body for a chat-rounds change. Only the budget, so the next turn picks it up
    /// without rewriting the provider or restarting the host.
    pub fn chat_rounds_body(rounds: u32) -> Value {
        json!({ "max_rounds": clamp_chat_rounds(rounds) })
    }
}

pub fn clamp_chat_rounds(rounds: u32) -> u32 {
    if rounds == 0 {
        8
    } else {
        rounds.min(MODEL_ROUNDS_MAX)
    }
}

/// Public host model view. There is no key field; `key_configured` is only a bool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPublicView {
    pub provider: String,
    pub model: String,
    pub fast_model: String,
    pub base_url: String,
    pub max_rounds: u32,
    pub provider_ready: bool,
    pub key_configured: bool,
    pub key_source: String,
    pub ok: bool,
    pub message: String,
}

impl ModelPublicView {
    pub fn from_json(v: &Value) -> Option<Self> {
        Some(Self {
            provider: v.get("provider")?.as_str().unwrap_or("stub").to_string(),
            model: v
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            fast_model: v
                .get("fast_model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            base_url: v
                .get("base_url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            max_rounds: v.get("max_rounds").and_then(Value::as_u64).unwrap_or(8) as u32,
            provider_ready: v
                .get("provider_ready")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            key_configured: v
                .get("key_configured")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            key_source: v
                .get("key_source")
                .and_then(Value::as_str)
                .unwrap_or("none")
                .to_string(),
            ok: v.get("ok").and_then(Value::as_bool).unwrap_or(false),
            message: v
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(200)
                .collect(),
        })
    }

    pub fn key_label(&self) -> &'static str {
        if self.key_configured {
            "Key set"
        } else {
            "No key"
        }
    }
}

/// What Apply should do with the host key after the non-secret model post.
/// `Set` owns a copy of the key. `Debug` redacts it.
#[derive(Clone, PartialEq, Eq)]
pub enum KeyPost {
    Leave,
    Set(String),
    Clear,
}

impl std::fmt::Debug for KeyPost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KeyPost::Leave => f.write_str("Leave"),
            KeyPost::Clear => f.write_str("Clear"),
            KeyPost::Set(_) => f.write_str("Set(redacted)"),
        }
    }
}

/// Keys typed in the Settings popup, one per live provider.
///
/// Held in memory and, where the OS has a per-user secret store (Windows Credential
/// Manager), saved there too so an app restart keeps them (#168). Never `settings.json`,
/// never logs. `Debug` lists provider names and omits the values.
#[derive(Clone, Default)]
pub struct PopupKeys {
    by_provider: BTreeMap<String, String>,
    /// Provider whose key this popup last successfully posted. `None` after a clear.
    posted_provider: Option<String>,
    store: Option<std::sync::Arc<dyn crate::key_store::KeyStore>>,
    /// The store's last failure, shown under the key field until the next success.
    store_error: Option<String>,
    /// Providers whose key the store refused: held for this window only.
    unsaved: std::collections::BTreeSet<String>,
}

impl std::fmt::Debug for PopupKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PopupKeys")
            .field("providers", &self.held())
            .field("posted_provider", &self.posted_provider)
            .field("store", &self.store.as_ref().map(|s| s.name()))
            .finish()
    }
}

fn popup_provider(provider: &str) -> String {
    provider.trim().to_ascii_lowercase()
}

fn popup_provider_takes_a_key(provider: &str) -> bool {
    matches!(provider, "openai" | "xai" | "openrouter" | "gemini")
}

fn valid_popup_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= 512 && !key.chars().any(char::is_control)
}

impl PopupKeys {
    /// Keys backed by `store`, starting with the ones it already holds.
    pub fn with_store(store: std::sync::Arc<dyn crate::key_store::KeyStore>) -> Self {
        let mut keys = Self::default();
        for provider in MODEL_PROVIDERS
            .iter()
            .filter(|p| popup_provider_takes_a_key(p))
        {
            if let Some(key) = store.load(provider) {
                let key = key.trim();
                if valid_popup_key(key) {
                    keys.by_provider
                        .insert(provider.to_string(), key.to_string());
                }
            }
        }
        keys.store = Some(store);
        keys
    }

    /// Remember `key` for `provider`. Returns false when the provider takes no key
    /// or the value is empty, too long, or has a control character. A store failure
    /// still keeps the key for this window and is shown in the caption.
    pub fn remember(&mut self, provider: &str, key: &str) -> bool {
        let provider = popup_provider(provider);
        if !popup_provider_takes_a_key(&provider) {
            return false;
        }
        let key = key.trim();
        if !valid_popup_key(key) {
            return false;
        }
        if let Some(store) = &self.store {
            self.store_error = store.save(&provider, key).err();
            if self.store_error.is_some() {
                self.unsaved.insert(provider.clone());
            } else {
                self.unsaved.remove(&provider);
            }
        }
        self.by_provider.insert(provider, key.to_string());
        true
    }

    /// Drop the remembered key, here and in the store. The posted marker stays until
    /// `note_cleared`, so a failed clear can be retried.
    pub fn forget(&mut self, provider: &str) {
        let provider = popup_provider(provider);
        self.by_provider.remove(&provider);
        self.unsaved.remove(&provider);
        if let Some(store) = &self.store {
            self.store_error = store.delete(&provider).err();
        }
    }

    /// Drop every remembered key, trying every provider's store entry even when one
    /// delete fails. True when the host may still hold one we posted.
    pub fn forget_all(&mut self) -> bool {
        self.by_provider.clear();
        self.unsaved.clear();
        if let Some(store) = &self.store {
            let errors: Vec<String> = MODEL_PROVIDERS
                .iter()
                .filter(|p| popup_provider_takes_a_key(p))
                .filter_map(|p| store.delete(p).err())
                .collect();
            self.store_error = (!errors.is_empty()).then(|| errors.join("; "));
        }
        self.posted_provider.is_some()
    }

    /// The store keys are saved in, e.g. "Windows Credential Manager", if any.
    pub fn store_name(&self) -> Option<&'static str> {
        self.store.as_ref().map(|s| s.name())
    }

    pub fn has(&self, provider: &str) -> bool {
        self.by_provider.contains_key(&popup_provider(provider))
    }

    pub fn held(&self) -> Vec<&'static str> {
        MODEL_PROVIDERS
            .iter()
            .copied()
            .filter(|id| self.by_provider.contains_key(*id))
            .collect()
    }

    pub fn held_caption(&self) -> Option<String> {
        let names = self.held();
        let (saved, window): (Vec<&str>, Vec<&str>) = names
            .iter()
            .partition(|p| self.store.is_some() && !self.unsaved.contains(**p));
        let mut parts = Vec::new();
        if let (Some(store), false) = (self.store_name(), saved.is_empty()) {
            parts.push(format!("Saved in {store}: {}", saved.join(", ")));
        }
        if !window.is_empty() {
            parts.push(format!("In this window: {}", window.join(", ")));
        }
        let held = (!parts.is_empty()).then(|| parts.join(". "));
        match (held, &self.store_error) {
            (Some(held), Some(e)) => Some(format!("{held}. {e}.")),
            (None, Some(e)) => Some(format!("{e}.")),
            (held, None) => held,
        }
    }

    pub fn note_posted(&mut self, provider: &str) {
        let provider = popup_provider(provider);
        if popup_provider_takes_a_key(&provider) {
            self.posted_provider = Some(provider);
        }
    }

    pub fn note_cleared(&mut self) {
        self.posted_provider = None;
    }

    /// The key remembered for `provider`, to re-send after the host restarts.
    pub fn key(&self, provider: &str) -> Option<String> {
        self.by_provider.get(&popup_provider(provider)).cloned()
    }

    /// After a non-secret Apply. `host_key_source` is the public `key_source`
    /// (`env`, `settings`, `none`), or `None` when the host view has not arrived.
    /// A remembered key is sent unless this popup already posted it and the host
    /// still reports `settings`. A posted key is cleared when this provider has
    /// none, so one provider's key is not reused for another. Env is left alone
    /// when this popup never posted a key.
    pub fn on_apply(&self, provider: &str, host_key_source: Option<&str>) -> KeyPost {
        let provider = popup_provider(provider);
        if let Some(key) = self.by_provider.get(&provider) {
            let already = self.posted_provider.as_deref() == Some(provider.as_str())
                && host_key_source == Some("settings");
            if already {
                KeyPost::Leave
            } else {
                KeyPost::Set(key.clone())
            }
        } else if self.posted_provider.is_some() {
            KeyPost::Clear
        } else {
            KeyPost::Leave
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectsSettings {
    /// Preselected in New Project.
    pub default_toolchain: String,
    /// On launch with no open project, reopen the most recent sandbox project.
    pub reopen_last_on_startup: bool,
    /// Keep unsent composer drafts (up to 8 KB) with Recent projects.
    pub keep_drafts_in_recents: bool,
    /// Each project's terminal prompt policy (#293), by project id. Kept here, outside the
    /// sandbox, so the agent cannot rewrite it; the host holds it only in memory and is
    /// sent it again after a restart.
    pub terminal_policies: std::collections::BTreeMap<String, TerminalPolicy>,
}

/// Which terminal prompts the agent must leave to a person, on top of the built-in ones.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalPolicy {
    pub all_prompts: bool,
    pub phrases: Vec<String>,
}

impl TerminalPolicy {
    /// The phrase field's text: one phrase per comma.
    pub fn phrases_text(&self) -> String {
        self.phrases.join(", ")
    }
}

impl Default for ProjectsSettings {
    fn default() -> Self {
        Self {
            default_toolchain: "none".into(),
            reopen_last_on_startup: false,
            keep_drafts_in_recents: true,
            terminal_policies: Default::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectionSettings {
    pub surface_url: String,
    /// Off by default: in the compose topology `:7420` is unreachable from Windows, and a stray
    /// native host there would otherwise answer instead of the stack.
    pub direct_host_fallback: bool,
    pub host_url: String,
}

impl Default for ConnectionSettings {
    fn default() -> Self {
        Self {
            surface_url: endpoints::DEFAULT_SURFACE.into(),
            direct_host_fallback: false,
            host_url: endpoints::DEFAULT_HOST.into(),
        }
    }
}

impl ConnectionSettings {
    pub fn endpoints(&self) -> Endpoints {
        Endpoints::new(
            &self.surface_url,
            self.direct_host_fallback.then_some(self.host_url.as_str()),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopBehavior {
    /// Open the Keep / Kill popover when live targets exist.
    #[default]
    Ask,
    KeepFrozen,
    Kill,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RunSettings {
    /// Re-applied with `POST /run/mode {"scope": "default"}` whenever the host reports a
    /// different `run.default_mode` (for example after a container restart).
    pub default_step_mode: StepMode,
    pub stop_behavior: StopBehavior,
    /// Host turn policy, re-applied with `POST /run/policy` whenever the host reports a
    /// different `run.hard_break_on_fix_loop_close`. Off: the agent finishes on its own after
    /// a verified, projected fix. On: the turn stops at that point.
    pub hard_break_on_fix_loop_close: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DisplaySettings {
    pub ui_scale: f32,
    pub code_font_size: f32,
    pub show_derived_edges: bool,
    pub auto_fit: bool,
    pub show_past_processes: bool,
}

impl Default for DisplaySettings {
    fn default() -> Self {
        Self {
            ui_scale: 1.0,
            code_font_size: crate::review::layout::CODE_FONT_DEFAULT,
            show_derived_edges: true,
            auto_fit: true,
            show_past_processes: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartPage {
    #[default]
    Agents,
    Memory,
    IrGraph,
    Facts,
    Console,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayoutSettings {
    /// `None` = responsive auto-collapse; the `panel-left` toggle and `Ctrl+B` write it too.
    pub sidebar_collapsed: Option<bool>,
    pub start_page: StartPage,
    pub remember_review_layout: bool,
    pub restore_window_geometry: bool,
}

impl Default for LayoutSettings {
    fn default() -> Self {
        Self {
            sidebar_collapsed: None,
            start_page: StartPage::Agents,
            remember_review_layout: true,
            restore_window_geometry: true,
        }
    }
}

impl UiSettings {
    /// Forces every value into its supported range; invalid URLs fall back to the defaults.
    pub fn clamp(mut self) -> Self {
        self.version = SETTINGS_VERSION;
        let d = &mut self.display;
        d.ui_scale = clamp_finite(d.ui_scale, UI_SCALE_MIN, UI_SCALE_MAX, 1.0);
        d.code_font_size = clamp_finite(
            d.code_font_size,
            CODE_FONT_MIN,
            CODE_FONT_MAX,
            crate::review::layout::CODE_FONT_DEFAULT,
        )
        .round();
        let c = &mut self.connection;
        c.surface_url = endpoints::validate(&c.surface_url)
            .map(|v| v.base)
            .unwrap_or_else(|_| endpoints::DEFAULT_SURFACE.into());
        c.host_url = endpoints::validate(&c.host_url)
            .map(|v| v.base)
            .unwrap_or_else(|_| endpoints::DEFAULT_HOST.into());
        if !PROJECT_TOOLCHAINS.contains(&self.projects.default_toolchain.as_str()) {
            self.projects.default_toolchain = "none".into();
        }
        self.model = clamp_model(self.model);
        self
    }
}

fn clamp_model(mut model: ModelSettings) -> ModelSettings {
    let provider = model.provider.trim().to_ascii_lowercase();
    model.provider = if MODEL_PROVIDERS.contains(&provider.as_str()) {
        provider
    } else {
        "stub".into()
    };
    model.model = clamp_model_text(&model.model, 200);
    model.fast_model = clamp_model_text(&model.fast_model, 200);
    model.base_url = clamp_base_url(&model.base_url);
    model.max_rounds = clamp_chat_rounds(model.max_rounds);
    model.auto_summarize_percent = model
        .auto_summarize_percent
        .clamp(AUTO_SUMMARIZE_MIN_PERCENT, AUTO_SUMMARIZE_MAX_PERCENT);
    model
}

fn clamp_model_text(raw: &str, max_chars: usize) -> String {
    raw.trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect()
}

fn clamp_base_url(raw: &str) -> String {
    let s = clamp_model_text(raw, 300);
    let s = s.trim_end_matches('/').to_string();
    if s.is_empty() {
        return s;
    }
    if s.starts_with("https://") || s.starts_with("http://") {
        s
    } else {
        String::new()
    }
}

fn clamp_finite(v: f32, lo: f32, hi: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        v.clamp(lo, hi)
    } else {
        fallback
    }
}

pub fn clamp_ui_scale(v: f32) -> f32 {
    clamp_finite(v, UI_SCALE_MIN, UI_SCALE_MAX, 1.0)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Loaded {
    pub settings: UiSettings,
    /// One-line, user-visible message when the file had to be reset.
    pub notice: Option<String>,
}

pub fn bad_path(path: &Path) -> PathBuf {
    sibling(path, ".bad")
}

fn tmp_path(path: &Path) -> PathBuf {
    sibling(path, ".tmp")
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

/// Missing file: defaults, silently. Unparseable file: moved to `settings.json.bad`, defaults,
/// and a notice. Unknown fields are ignored and missing ones take defaults.
pub fn load(path: &Path) -> Loaded {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Loaded {
                settings: UiSettings::default(),
                notice: None,
            };
        }
        Err(e) => {
            return Loaded {
                settings: UiSettings::default(),
                notice: Some(format!("Settings not loaded: {e}")),
            };
        }
    };
    match serde_json::from_str::<UiSettings>(&raw) {
        Ok(s) => Loaded {
            settings: migrate(s).clamp(),
            notice: None,
        },
        Err(_) => {
            let bad = bad_path(path);
            let notice = match std::fs::rename(path, &bad) {
                Ok(()) => {
                    format!("Settings reset: {FILE_NAME} was unreadable (kept as {FILE_NAME}.bad)")
                }
                Err(e) => format!("Settings reset: {FILE_NAME} was unreadable ({e})"),
            };
            Loaded {
                settings: UiSettings::default(),
                notice: Some(notice),
            }
        }
    }
}

/// Brings a file written by an older version up to date. Before version 3 every file saved
/// the old default start page, IR Graph, so it moves to the new default, Agents; a start page
/// chosen in a version-3 file is kept.
fn migrate(mut s: UiSettings) -> UiSettings {
    if s.version < 3 && s.layout.start_page == StartPage::IrGraph {
        s.layout.start_page = StartPage::Agents;
    }
    s
}

pub fn to_json(settings: &UiSettings) -> String {
    serde_json::to_string_pretty(settings).unwrap_or_else(|_| "{}".into())
}

/// Writes `settings.json.tmp` and renames it over the target, so a crash mid-write never
/// leaves a truncated file behind.
pub fn save_atomic(path: &Path, settings: &UiSettings) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = tmp_path(path);
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(to_json(settings).as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// `PETARD_UI_FRESH_WINDOW=1` ignores saved geometry and opens 1280x800 centered.
pub fn fresh_window_requested(env: Option<&str>) -> bool {
    matches!(
        env.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes")
    )
}

/// Live settings shared with background pollers, plus debounced persistence.
pub struct SettingsStore {
    path: Option<PathBuf>,
    shared: Arc<Mutex<UiSettings>>,
    saved: UiSettings,
    dirty_since: Option<Instant>,
    /// After a failed save: when the next try may run (backs off while it keeps failing).
    retry_at: Option<Instant>,
    /// Failed saves in a row; 0 once a save lands.
    failures: u32,
    /// The bottom-bar error for the current failure streak, until the app takes it.
    unreported_error: Option<String>,
}

impl SettingsStore {
    pub fn open(path: Option<PathBuf>) -> (Self, Option<String>) {
        let loaded = path.as_deref().map(load).unwrap_or(Loaded {
            settings: UiSettings::default(),
            notice: None,
        });
        let store = Self {
            path,
            shared: Arc::new(Mutex::new(loaded.settings.clone())),
            saved: loaded.settings,
            dirty_since: None,
            retry_at: None,
            failures: 0,
            unreported_error: None,
        };
        (store, loaded.notice)
    }

    pub fn shared(&self) -> Arc<Mutex<UiSettings>> {
        Arc::clone(&self.shared)
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn get(&self) -> UiSettings {
        self.shared.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// Deletes `settings.json` (if present) and restores all Local settings to defaults.
    pub fn reset_all(&mut self) {
        self.dirty_since = None;
        self.retry_at = None;
        self.failures = 0;
        if let Some(path) = self.path.as_deref() {
            match std::fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    log::warn!("could not remove {}: {e}", path.display());
                    self.unreported_error =
                        Some(format!("Could not reset the saved settings file: {e}"));
                }
                _ => {}
            }
        }
        let defaults = UiSettings::default();
        if let Ok(mut g) = self.shared.lock() {
            *g = defaults.clone();
        }
        self.saved = defaults;
    }

    /// Applies `f`; a real change starts the save debounce.
    pub fn update(&mut self, f: impl FnOnce(&mut UiSettings)) {
        let changed = match self.shared.lock() {
            Ok(mut g) => {
                let before = g.clone();
                f(&mut g);
                *g = g.clone().clamp();
                *g != before
            }
            Err(_) => false,
        };
        if changed && self.dirty_since.is_none() {
            self.dirty_since = Some(Instant::now());
        }
    }

    /// Call every frame: writes once the debounce has elapsed, and retries a failed save with
    /// backoff.
    pub fn tick(&mut self) {
        let due = self
            .dirty_since
            .is_some_and(|t| t.elapsed() >= SAVE_DEBOUNCE)
            && self.retry_at.is_none_or(|t| Instant::now() >= t);
        if due {
            self.flush();
        }
    }

    /// Writes the current settings now; a failure is kept for the bottom bar (see
    /// [`Self::try_flush`]).
    pub fn flush(&mut self) {
        let _ = self.try_flush();
    }

    /// Writes the current settings now. On failure the change stays pending (`tick` retries
    /// it with backoff) and the first failure of a streak is kept for
    /// [`Self::take_save_error`].
    pub fn try_flush(&mut self) -> Result<(), String> {
        let current = self.get();
        if current == self.saved {
            // Reverted to what is on disk: the failure streak is over, so the next failure
            // reports again.
            self.dirty_since = None;
            self.retry_at = None;
            self.failures = 0;
            return Ok(());
        }
        if let Some(path) = self.path.as_deref() {
            if let Err(e) = save_atomic(path, &current) {
                let err = e.to_string();
                log::warn!("failed to save {}: {err}", path.display());
                if self.failures == 0 {
                    self.unreported_error = Some(format!("Could not save settings: {err}"));
                }
                self.failures = self.failures.saturating_add(1);
                self.dirty_since.get_or_insert_with(Instant::now);
                self.retry_at = Some(Instant::now() + save_retry_delay(self.failures));
                return Err(err);
            }
        }
        self.saved = current;
        self.dirty_since = None;
        self.retry_at = None;
        self.failures = 0;
        Ok(())
    }

    /// Time until the next retry of a failed save, so an idle window still wakes for it.
    pub fn retry_in(&self) -> Option<Duration> {
        self.dirty_since?;
        self.retry_at
            .map(|t| t.saturating_duration_since(Instant::now()))
    }

    /// The error to show in the bottom bar, once per failure streak.
    pub fn take_save_error(&mut self) -> Option<String> {
        self.unreported_error.take()
    }
}

/// Wait before retry `n` (1-based) of a failed save: 1 s, doubling, at most 30 s.
fn save_retry_delay(n: u32) -> Duration {
    Duration::from_secs((1u64 << n.saturating_sub(1).min(5)).min(30))
}

impl Drop for SettingsStore {
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("petard-settings-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(FILE_NAME)
    }

    #[test]
    fn serde_round_trip_keeps_every_section() {
        let mut s = UiSettings::default();
        s.connection.surface_url = "http://10.0.0.5:7410".into();
        s.connection.direct_host_fallback = true;
        s.run.default_step_mode = StepMode::MutationGate;
        s.run.stop_behavior = StopBehavior::Kill;
        s.run.hard_break_on_fix_loop_close = true;
        s.display.ui_scale = 1.2;
        s.display.code_font_size = 14.0;
        s.display.show_derived_edges = false;
        s.layout.sidebar_collapsed = Some(true);
        s.layout.start_page = StartPage::Console;
        let json = to_json(&s);
        assert!(json.contains("\"version\": 3"));
        s.model.provider = "xai".into();
        s.model.model = "grok-4".into();
        s.model.applied = true;
        let json = to_json(&s);
        assert!(json.contains("\"stop_behavior\": \"kill\""));
        assert!(json.contains("\"default_step_mode\": \"mutation_gate\""));
        assert!(json.contains("\"hard_break_on_fix_loop_close\": true"));
        let back: UiSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn unknown_fields_ignored_and_missing_fields_defaulted() {
        let raw = r#"{"version": 1, "future_section": {"x": 1},
                      "display": {"ui_scale": 1.1, "nope": true}}"#;
        let s: UiSettings = serde_json::from_str(raw).unwrap();
        assert_eq!(s.display.ui_scale, 1.1);
        assert_eq!(s.display.code_font_size, 12.0);
        assert!(s.display.show_derived_edges && s.display.auto_fit);
        assert!(!s.connection.direct_host_fallback);
        assert_eq!(s.connection.surface_url, endpoints::DEFAULT_SURFACE);
        assert_eq!(s.run.stop_behavior, StopBehavior::Ask);
        assert!(
            !s.run.hard_break_on_fix_loop_close,
            "hard break is opt-in, also for older files"
        );
        assert_eq!(s.layout, LayoutSettings::default());
    }

    #[test]
    fn clamp_limits_scale_font_and_urls() {
        let mut s = UiSettings::default();
        s.display.ui_scale = 3.0;
        s.display.code_font_size = 40.0;
        s.connection.surface_url = "ftp://x".into();
        s.connection.host_url = "http://127.0.0.1:7420/".into();
        let c = s.clamp();
        assert_eq!(c.display.ui_scale, UI_SCALE_MAX);
        assert_eq!(c.display.code_font_size, CODE_FONT_MAX);
        assert_eq!(c.connection.surface_url, endpoints::DEFAULT_SURFACE);
        assert_eq!(c.connection.host_url, "http://127.0.0.1:7420");

        let mut low = UiSettings::default();
        low.display.ui_scale = 0.1;
        low.display.code_font_size = 2.0;
        let c = low.clamp();
        assert_eq!(c.display.ui_scale, UI_SCALE_MIN);
        assert_eq!(c.display.code_font_size, CODE_FONT_MIN);
        assert_eq!(clamp_ui_scale(f32::NAN), 1.0);
    }

    #[test]
    fn start_page_defaults_to_agents_and_old_files_move_off_ir_graph() {
        assert_eq!(UiSettings::default().layout.start_page, StartPage::Agents);
        let path = scratch("start-page");
        // A version-2 file saved the old default; it moves to Agents.
        std::fs::write(
            &path,
            r#"{"version": 2, "layout": {"start_page": "ir_graph"}}"#,
        )
        .unwrap();
        assert_eq!(load(&path).settings.layout.start_page, StartPage::Agents);
        // Any other page chosen in an old file is kept.
        std::fs::write(
            &path,
            r#"{"version": 2, "layout": {"start_page": "memory"}}"#,
        )
        .unwrap();
        assert_eq!(load(&path).settings.layout.start_page, StartPage::Memory);
        // IR Graph chosen in a current file is kept.
        std::fs::write(
            &path,
            r#"{"version": 3, "layout": {"start_page": "ir_graph"}}"#,
        )
        .unwrap();
        assert_eq!(load(&path).settings.layout.start_page, StartPage::IrGraph);
    }

    #[test]
    fn f21_projects_defaults_and_old_files_without_the_section() {
        let p = ProjectsSettings::default();
        assert_eq!(p.default_toolchain, "none");
        assert!(!p.reopen_last_on_startup, "reopen is opt-in");
        assert!(p.keep_drafts_in_recents);
        let old: UiSettings = serde_json::from_str(r#"{"version": 1}"#).unwrap();
        assert_eq!(old.projects, ProjectsSettings::default());
        let partial: UiSettings =
            serde_json::from_str(r#"{"projects": {"reopen_last_on_startup": true}}"#).unwrap();
        assert!(partial.projects.reopen_last_on_startup);
        assert!(partial.projects.keep_drafts_in_recents);
        let mut s = UiSettings::default();
        s.projects.keep_drafts_in_recents = false;
        let back: UiSettings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.projects, s.projects);
    }

    #[test]
    fn f23_unknown_default_toolchain_clamps_to_none() {
        let ids: Vec<_> = crate::entry::flows::TOOLCHAINS
            .iter()
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(
            ids, PROJECT_TOOLCHAINS,
            "Settings offers what New Project accepts"
        );
        for id in PROJECT_TOOLCHAINS {
            let mut s = UiSettings::default();
            s.projects.default_toolchain = (*id).into();
            assert_eq!(s.clamp().projects.default_toolchain, *id);
        }
        for bad in ["auto", "", "cobol"] {
            let mut s = UiSettings::default();
            s.projects.default_toolchain = bad.into();
            assert_eq!(s.clamp().projects.default_toolchain, "none", "{bad}");
        }
    }

    /// #982: the scripted test provider is env-gated on the host; Settings never offers it,
    /// and a saved `scripted` falls back to `stub`.
    #[test]
    fn settings_never_offer_or_keep_the_scripted_provider() {
        assert!(
            !MODEL_PROVIDERS.contains(&"scripted"),
            "{MODEL_PROVIDERS:?}"
        );
        let mut s = UiSettings::default();
        s.model.provider = "scripted".into();
        assert_eq!(s.clamp().model.provider, "stub");
    }

    #[test]
    fn missing_file_loads_defaults_without_notice() {
        let path = scratch("missing");
        let loaded = load(&path);
        assert_eq!(loaded.settings, UiSettings::default());
        assert!(loaded.notice.is_none());
    }

    #[test]
    fn corrupt_file_is_quarantined_as_bad_with_a_notice() {
        let path = scratch("corrupt");
        std::fs::write(&path, "{ not json").unwrap();
        let loaded = load(&path);
        assert_eq!(loaded.settings, UiSettings::default());
        let notice = loaded.notice.expect("reset notice");
        assert!(notice.contains("settings.json.bad"), "{notice}");
        assert!(!path.exists());
        assert_eq!(
            std::fs::read_to_string(bad_path(&path)).unwrap(),
            "{ not json"
        );
    }

    #[test]
    fn atomic_save_leaves_no_tmp_and_reloads_identically() {
        let path = scratch("atomic").with_file_name("nested").join(FILE_NAME);
        let mut s = UiSettings::default();
        s.display.code_font_size = 15.0;
        save_atomic(&path, &s).unwrap();
        assert!(path.exists());
        assert!(!tmp_path(&path).exists());
        assert_eq!(load(&path).settings, s);
        s.display.code_font_size = 13.0;
        save_atomic(&path, &s).unwrap();
        assert_eq!(load(&path).settings, s);
        assert!(!tmp_path(&path).exists());
    }

    #[test]
    fn saved_keys_come_back_after_a_restart_and_leave_with_clear() {
        use crate::key_store::{KeyStore, MemoryStore};
        use std::sync::Arc;
        let store = Arc::new(MemoryStore::default());
        store.save("xai", "sk-xai-saved").unwrap();
        store.save("stub", "not-a-provider-key").unwrap();
        store.save("openai", "bad\u{7}key").unwrap();

        // A new window starts with what the store holds, valid keys of keyed providers only.
        let mut keys = PopupKeys::with_store(store.clone());
        assert_eq!(keys.key("xai").as_deref(), Some("sk-xai-saved"));
        assert_eq!(keys.key("stub"), None);
        assert_eq!(keys.key("openai"), None);
        assert_eq!(keys.held(), vec!["xai"]);
        assert_eq!(
            keys.held_caption().as_deref(),
            Some("Saved in test store: xai")
        );
        // After a restart nothing has been posted yet, so Apply sends the saved key.
        assert_eq!(
            keys.on_apply("xai", Some("env")),
            KeyPost::Set("sk-xai-saved".into())
        );

        // Save writes through; the next window sees it.
        assert!(keys.remember("Gemini", " gm-key "));
        assert_eq!(store.load("gemini").as_deref(), Some("gm-key"));
        let again = PopupKeys::with_store(store.clone());
        assert_eq!(again.held(), vec!["xai", "gemini"]);

        // Clear removes it from the store too, and Reset removes every one.
        keys.forget("xai");
        assert_eq!(store.load("xai"), None);
        assert_eq!(store.load("gemini").as_deref(), Some("gm-key"));
        keys.forget_all();
        assert_eq!(store.load("gemini"), None);
        assert!(PopupKeys::with_store(store.clone()).held().is_empty());
        let debug = format!("{keys:?}");
        assert!(
            !debug.contains("gm-key") && !debug.contains("sk-xai"),
            "{debug}"
        );
    }

    #[test]
    fn a_store_that_refuses_keeps_the_key_for_this_window_and_says_so() {
        use crate::key_store::MemoryStore;
        use std::sync::Arc;
        let store = Arc::new(MemoryStore {
            fail_saves: true,
            ..Default::default()
        });
        let mut keys = PopupKeys::with_store(store);
        assert!(keys.remember("openai", "sk-o"));
        assert_eq!(keys.key("openai").as_deref(), Some("sk-o"));
        let caption = keys.held_caption().unwrap();
        assert_eq!(caption, "In this window: openai. store refused.");
        assert!(!caption.contains("sk-o"), "{caption}");
    }

    /// Reset tries every provider even when one delete fails, and names each failure.
    #[test]
    fn reset_deletes_every_saved_key_even_when_one_delete_fails() {
        use crate::key_store::{KeyStore, MemoryStore};
        use std::sync::Arc;
        let store = Arc::new(MemoryStore {
            fail_deletes: vec!["openai"],
            ..Default::default()
        });
        for p in ["openai", "xai", "openrouter", "gemini"] {
            store.save(p, &format!("sk-{p}")).unwrap();
        }
        let mut keys = PopupKeys::with_store(store.clone());
        keys.forget_all();
        assert_eq!(store.load("openai").as_deref(), Some("sk-openai"));
        for p in ["xai", "openrouter", "gemini"] {
            assert_eq!(store.load(p), None, "{p}");
        }
        assert_eq!(
            keys.held_caption().as_deref(),
            Some("delete of openai refused.")
        );
    }

    #[test]
    fn no_token_key_is_ever_serialized() {
        let path = scratch("token");
        std::fs::write(
            &path,
            r#"{"version": 1, "token": "s3cret", "connection": {"host_token": "s3cret"},
                "model": {"provider": "xai", "api_key": "sk-sentinel-do-not-leak", "password": "s3cret"}}"#,
        )
        .unwrap();
        let loaded = load(&path);
        assert!(loaded.notice.is_none());
        assert_eq!(loaded.settings.model.provider, "xai");
        let clamped = loaded.settings.clamp();
        let json = to_json(&clamped);
        let lower = json.to_ascii_lowercase();
        assert!(!lower.contains("token"), "{json}");
        assert!(!lower.contains("api_key"), "{json}");
        assert!(!lower.contains("password"), "{json}");
        assert!(!json.contains("s3cret"));
        assert!(!json.contains("sk-sentinel-do-not-leak"));
        assert_eq!(clamped.version, SETTINGS_VERSION);
    }

    /// Every field name `settings.json` can hold, so a new field is a reviewed change and
    /// never a place for a secret (#168).
    fn settings_field_names(v: &serde_json::Value, path: &str, out: &mut Vec<String>) {
        if let Some(obj) = v.as_object() {
            for (k, child) in obj {
                // Project ids key these maps; their entries are still walked.
                let name = if path == "projects.terminal_policies" {
                    "*"
                } else {
                    k.as_str()
                };
                let next = if path.is_empty() {
                    name.to_string()
                } else {
                    format!("{path}.{name}")
                };
                out.push(next.clone());
                settings_field_names(child, &next, out);
            }
        }
    }

    #[test]
    fn settings_hold_only_reviewed_fields_and_no_secret_names() {
        // Every field is serialized, so the walk below sees each name; a skipped empty
        // field could otherwise hide one.
        assert!(
            !include_str!("settings.rs").contains(concat!("skip_serializing", "_if")),
            "settings.json fields are always serialized"
        );
        let mut s = UiSettings::default();
        s.projects
            .terminal_policies
            .insert("p".into(), TerminalPolicy::default());
        let v: serde_json::Value = serde_json::from_str(&to_json(&s)).unwrap();
        let mut names = Vec::new();
        settings_field_names(&v, "", &mut names);
        names.sort();
        names.dedup();
        for name in &names {
            let leaf = name.rsplit('.').next().unwrap().to_ascii_lowercase();
            for bad in [
                "key",
                "token",
                "secret",
                "password",
                "passphrase",
                "credential",
                "auth",
                "bearer",
                "cookie",
            ] {
                assert!(
                    !leaf.contains(bad),
                    "settings.json must never hold a secret, but has a field `{name}`"
                );
            }
        }
        let pinned: Vec<String> = PINNED_FIELDS.iter().map(|s| s.to_string()).collect();
        assert_eq!(
            names, pinned,
            "a settings.json field was added or removed: check it is not a secret, then update PINNED_FIELDS"
        );
    }

    const PINNED_FIELDS: &[&str] = &[
        "connection",
        "connection.direct_host_fallback",
        "connection.host_url",
        "connection.surface_url",
        "display",
        "display.auto_fit",
        "display.code_font_size",
        "display.show_derived_edges",
        "display.show_past_processes",
        "display.ui_scale",
        "layout",
        "layout.remember_review_layout",
        "layout.restore_window_geometry",
        "layout.sidebar_collapsed",
        "layout.start_page",
        "model",
        "model.applied",
        "model.auto_set",
        "model.auto_summarize",
        "model.auto_summarize_percent",
        "model.base_url",
        "model.fast_lane",
        "model.fast_lane_set",
        "model.fast_model",
        "model.max_rounds",
        "model.model",
        "model.provider",
        "model.rounds_set",
        "projects",
        "projects.default_toolchain",
        "projects.keep_drafts_in_recents",
        "projects.reopen_last_on_startup",
        "projects.terminal_policies",
        "projects.terminal_policies.*",
        "projects.terminal_policies.*.all_prompts",
        "projects.terminal_policies.*.phrases",
        "run",
        "run.default_step_mode",
        "run.hard_break_on_fix_loop_close",
        "run.stop_behavior",
        "version",
    ];

    #[test]
    fn auto_summarize_prefs_default_on_and_clamp() {
        let old: ModelSettings = serde_json::from_value(
            serde_json::json!({"provider": "xai", "model": "", "fast_model": "",
                "base_url": "", "max_rounds": 8, "applied": true}),
        )
        .unwrap();
        assert!(
            old.auto_summarize,
            "settings saved before this default to on"
        );
        assert_eq!(old.auto_summarize_percent, AUTO_SUMMARIZE_DEFAULT_PERCENT);
        assert!(!old.auto_set, "the host default stands until changed here");
        let s = UiSettings {
            model: ModelSettings {
                auto_summarize_percent: 99,
                ..ModelSettings::default()
            },
            ..UiSettings::default()
        };
        assert_eq!(
            s.clamp().model.auto_summarize_percent,
            AUTO_SUMMARIZE_MAX_PERCENT
        );
        let body = ModelSettings {
            auto_summarize: false,
            auto_summarize_percent: 70,
            ..ModelSettings::default()
        }
        .auto_summarize_body();
        assert_eq!(
            body,
            serde_json::json!({"auto_summarize": false, "auto_summarize_percent": 70})
        );
    }

    #[test]
    fn model_prefs_clamp_and_post_body_has_no_secret_field() {
        let s = UiSettings {
            model: ModelSettings {
                provider: "nope".into(),
                max_rounds: 0,
                base_url: "ftp://keys.example/v1".into(),
                model: " grok-4 \n".into(),
                ..ModelSettings::default()
            },
            ..UiSettings::default()
        };
        let c = s.clamp();
        assert_eq!(c.model.provider, "stub");
        assert_eq!(c.model.max_rounds, 8);
        assert!(c.model.base_url.is_empty());
        assert_eq!(c.model.model, "grok-4");
        assert!(!c.model.applied);
        let live = ModelSettings {
            provider: "openai".into(),
            model: "gpt-4o-mini".into(),
            applied: true,
            ..ModelSettings::default()
        };
        let body = live.post_body();
        assert_eq!(body["provider"], "openai");
        assert_eq!(body["model"], "gpt-4o-mini");
        assert_eq!(body["max_rounds"], 8);
        assert!(body["fast_model"].is_null());
        let rounds = ModelSettings::chat_rounds_body(12);
        assert_eq!(rounds, serde_json::json!({ "max_rounds": 12 }));
        assert_eq!(ModelSettings::chat_rounds_body(0)["max_rounds"], 8);
        assert_eq!(ModelSettings::chat_rounds_body(10_000)["max_rounds"], 64);
        assert!(body.get("api_key").is_none());
        assert!(!body.to_string().contains("api_key"));
        let view = ModelPublicView::from_json(&serde_json::json!({
            "provider": "xai",
            "model": "grok-4",
            "api_key": "sk-sentinel-do-not-leak",
            "key_configured": true,
            "provider_ready": true,
            "ok": true,
            "message": "Key is set.",
        }))
        .unwrap();
        assert_eq!(view.key_label(), "Key set");
        assert!(!format!("{view:?}").contains("sk-sentinel"));
    }

    #[test]
    fn store_debounces_and_flushes_only_real_changes() {
        let path = scratch("store");
        let (mut store, notice) = SettingsStore::open(Some(path.clone()));
        assert!(notice.is_none());
        store.update(|s| s.display.ui_scale = 1.0);
        store.flush();
        assert!(!path.exists(), "no-op update must not write");

        store.update(|s| s.layout.start_page = StartPage::Agents);
        store.tick();
        assert!(!path.exists(), "write waits for the debounce");
        store.flush();
        assert_eq!(load(&path).settings.layout.start_page, StartPage::Agents);
        assert_eq!(
            store.shared().lock().unwrap().layout.start_page,
            StartPage::Agents
        );
    }

    #[test]
    fn fresh_window_env_values() {
        assert!(fresh_window_requested(Some("1")));
        assert!(fresh_window_requested(Some(" TRUE ")));
        assert!(!fresh_window_requested(Some("0")));
        assert!(!fresh_window_requested(None));
    }

    #[test]
    fn popup_keys_stay_out_of_debug_and_swap_on_apply() {
        let mut keys = PopupKeys::default();
        assert!(!keys.remember("stub", "sk-openai-sentinel"));
        assert!(keys.remember("openai", "sk-openai-sentinel"));
        assert!(keys.remember("xai", "  sk-xai-sentinel  "));
        assert!(!keys.remember("openrouter", "bad\nkey"));
        assert_eq!(keys.held(), vec!["openai", "xai"]);
        assert_eq!(
            keys.held_caption().as_deref(),
            Some("In this window: openai, xai")
        );
        let dumped = format!("{keys:?}");
        assert!(!dumped.contains("sk-openai-sentinel"), "{dumped}");
        assert!(!dumped.contains("sk-xai-sentinel"), "{dumped}");
        assert!(
            dumped.contains("openai") && dumped.contains("xai"),
            "{dumped}"
        );

        match keys.on_apply("openai", Some("env")) {
            KeyPost::Set(k) => assert_eq!(k, "sk-openai-sentinel"),
            other => panic!("expected set, got {other:?}"),
        }
        keys.note_posted("openai");
        assert_eq!(keys.on_apply("openai", Some("settings")), KeyPost::Leave);
        assert!(
            matches!(keys.on_apply("openai", Some("none")), KeyPost::Set(_)),
            "a host that lost the key is posted again"
        );
        match keys.on_apply("xai", Some("settings")) {
            KeyPost::Set(k) => assert_eq!(k, "sk-xai-sentinel"),
            other => panic!("expected the xai key, got {other:?}"),
        }
        assert_eq!(keys.on_apply("stub", Some("settings")), KeyPost::Clear);
        keys.forget("xai");
        keys.note_cleared();
        match keys.on_apply("openai", Some("env")) {
            KeyPost::Set(k) => assert_eq!(k, "sk-openai-sentinel"),
            other => panic!("openai is still held, got {other:?}"),
        }
        keys.forget("openai");
        assert_eq!(keys.on_apply("openai", Some("env")), KeyPost::Leave);
        let saved = serde_json::to_string(&UiSettings::default()).unwrap();
        assert!(!saved.contains("sk-openai-sentinel"));
        assert!(!saved.contains("sk-xai-sentinel"));
    }

    #[test]
    fn connection_settings_drive_endpoints_and_fallback_toggle() {
        let mut c = ConnectionSettings::default();
        assert_eq!(c.endpoints().host("/status"), None);
        c.direct_host_fallback = true;
        assert_eq!(
            c.endpoints().host("/status").as_deref(),
            Some("http://127.0.0.1:7420/status")
        );
    }
    #[test]
    fn a_failed_save_stays_dirty_and_retries() {
        // A directory where settings.json should be: the final rename fails (#984).
        let path = scratch("save-fails");
        std::fs::create_dir_all(&path).unwrap();
        let (mut store, _) = SettingsStore::open(Some(path.clone()));
        store.update(|s| s.layout.start_page = StartPage::Console);
        let err = store
            .try_flush()
            .expect_err("the rename onto a folder fails");
        assert!(
            store.dirty_since.is_some(),
            "a failed save keeps the change pending"
        );
        assert_ne!(store.saved, store.get());
        // One bottom-bar error per failure streak.
        let report = store.take_save_error().expect("the failure is reported");
        assert!(report.starts_with("Could not save settings: "), "{report}");
        assert!(report.contains(&err), "{report}");
        assert!(store.try_flush().is_err());
        assert_eq!(
            store.take_save_error(),
            None,
            "the same streak reports once"
        );
        // Retries back off: the next try waits even though the debounce has passed.
        store.dirty_since = Instant::now().checked_sub(SAVE_DEBOUNCE * 2);
        assert!(store.retry_at.is_some_and(|t| t > Instant::now()));
        // The path is fixed; the next due retry saves it.
        std::fs::remove_dir_all(&path).unwrap();
        store.retry_at = Some(Instant::now());
        store.tick();
        assert!(store.dirty_since.is_none(), "saved once the path works");
        assert_eq!(store.saved, store.get());
        assert_eq!(load(&path).settings.layout.start_page, StartPage::Console);
        // A new streak reports again.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir_all(&path).unwrap();
        store.update(|s| s.layout.start_page = StartPage::Memory);
        assert!(store.try_flush().is_err());
        assert!(store.take_save_error().is_some());
        std::fs::remove_dir_all(&path).unwrap();
    }

    /// #984 review: fail, revert to what is saved, then fail again: the second failure
    /// still shows the pill.
    #[test]
    fn a_failure_after_a_revert_is_reported_again() {
        let path = scratch("save-fails-revert");
        std::fs::create_dir_all(&path).unwrap();
        let (mut store, _) = SettingsStore::open(Some(path.clone()));
        let before = store.get().layout.start_page;
        store.update(|s| s.layout.start_page = StartPage::Console);
        assert!(store.try_flush().is_err());
        assert!(store.take_save_error().is_some());
        store.update(|s| s.layout.start_page = before);
        assert!(
            store.try_flush().is_ok(),
            "nothing to save after the revert"
        );
        store.update(|s| s.layout.start_page = StartPage::Memory);
        assert!(store.try_flush().is_err());
        assert!(
            store.take_save_error().is_some(),
            "the failure after a revert is a new streak"
        );
        std::fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn facts_is_a_start_page() {
        let mut s = UiSettings::default();
        s.layout.start_page = StartPage::Facts;
        let json = to_json(&s);
        assert!(json.contains("\"start_page\": \"facts\""), "{json}");
        let back: UiSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(back.layout.start_page, StartPage::Facts);
    }
}
