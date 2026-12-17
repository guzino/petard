// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Petard native shell: mockup chrome + host status + Console nav (WS logs) + Agents chat + IR graph.

mod activity;
mod app_state;
mod brand;
mod bus;
mod chat;
mod cli;
mod close_guard;
mod command_palette;
mod console;
mod context_tab;
mod dock;
#[doc(hidden)]
pub mod e2e_support;
mod endpoints;
mod entry;
mod facts;
mod github;
mod github_session;
mod human_key;
// Shared with petard-control and petard-host so all three build the same signed string (#778).
#[path = "../../control/src/human_sig.rs"]
#[allow(dead_code)]
mod human_sig;
mod icons;
mod ir_graph;
mod key_store;
mod logging;
mod markdown_doc;
mod memory;
mod menu;
mod motion;
mod nav_history;
mod readiness;
mod review;
mod settings;
mod settings_modal;
mod shell;
mod shortcuts;
mod ssh_tunnel;
mod terminal_tab;
mod theme;
mod titlebar;
mod transport;
mod widgets;
mod window_frame;
mod workspace_ui;

use app_state::{AppState, Effect, Event, HostView, LaunchIntent, Overlay, ProjectRef};
use brand::BrandLogo;
use bus::BusState;
use chat::ChatState;
use close_guard::GuardFacts;
use eframe::egui::{self, Color32, CornerRadius, Frame, RichText, Sense, Stroke, Ui, Vec2};
use eframe::{egui_wgpu, wgpu};
use endpoints::Endpoints;
use ir_graph::IrFeedState;
use memory::{MemoryAction, MemoryDeepLink};
use review::{ReviewAction, ReviewFeedState, ReviewMode, ReviewViewState};
use serde::Deserialize;
use settings::{ModelSettings, SettingsStore, StartPage, UiSettings};
use settings_modal::{ModalContext, SettingsCategory, SettingsModalState};
use shortcuts::ModalShortcutAction;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use theme::Tokens;
use titlebar::{TitlebarAction, TitlebarModel};
use transport::{BottomBarContext, LatestSnapshotInfo, RunControlStore, TransportUiEffect};
use workspace_ui::WorkspaceUi;

/// OS-visible application name and eframe persistence ID.
pub const APP_NAME: &str = "Petard";
/// Legacy app ID used prior to renaming `Petard IDE` -> `Petard` (migrated safely on startup).
pub const LEGACY_APP_NAME: &str = "Petard IDE";

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct HostProject {
    #[serde(default)]
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) toolchain: String,
    /// Sanitized origin (clone URL or upload name); never carries credentials.
    #[serde(default)]
    pub(crate) source: Option<String>,
    #[serde(default)]
    pub(crate) git_branch: Option<String>,
    #[serde(default)]
    pub(crate) workspace_path: String,
    #[serde(default)]
    pub(crate) mount_status: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct HostPublishPin {
    #[serde(default)]
    pub(crate) repo: String,
    #[serde(default)]
    pub(crate) base_branch: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct HostRunInfo {
    #[serde(default)]
    pub(crate) guard: Option<String>,
    #[serde(default)]
    pub(crate) live_targets: usize,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub(crate) struct AutoSummarizeStatus {
    #[serde(default)]
    pub(crate) enabled: bool,
    #[serde(default)]
    pub(crate) percent: u8,
    #[serde(default)]
    pub(crate) limit_tokens: Option<u32>,
}

/// `route` in the host status: where the turn's model rounds went (#378).
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub(crate) struct HostRoute {
    /// `primary`, `fast` or `handed_off`.
    #[serde(default)]
    pub(crate) lane: String,
    #[serde(default)]
    pub(crate) fast_rounds: u32,
    #[serde(default)]
    pub(crate) handoff_reason: Option<String>,
    /// The model the turn is on now.
    #[serde(default)]
    pub(crate) model: String,
}

impl HostRoute {
    /// The composer's pill text while a turn runs, and its tooltip line.
    pub(crate) fn label(&self) -> Option<(String, String)> {
        match self.lane.as_str() {
            "fast" => Some((
                "Fast lane".into(),
                format!(
                    "Short follow-up: this turn started on the fast model {}.",
                    self.model
                ),
            )),
            "handed_off" => Some((
                format!("Switched to {}", self.model),
                format!(
                    "Started in the fast lane; switched after {} fast round(s): {}.",
                    self.fast_rounds,
                    self.handoff_reason
                        .as_deref()
                        .unwrap_or("needed the main model")
                ),
            )),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct HostStatus {
    #[serde(default)]
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) session_id: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub(crate) ok: bool,
    #[serde(default)]
    pub(crate) provider: String,
    #[serde(default)]
    pub(crate) model: String,
    #[serde(default)]
    pub(crate) fast_model: String,
    #[serde(default)]
    pub(crate) reasoning_effort: String,
    #[serde(default)]
    pub(crate) context_window_tokens: u32,
    #[serde(default)]
    pub(crate) context_window_max_tokens: u32,
    #[serde(default)]
    pub(crate) context_used_tokens: u32,
    /// Auto-summarize: on/off, percent, and the request size it triggers at.
    #[serde(default)]
    pub(crate) auto_summarize: AutoSummarizeStatus,
    #[serde(default)]
    pub(crate) last_context_pack_chars: u32,
    #[serde(default)]
    #[allow(dead_code)]
    pub(crate) model_pinned: bool,
    #[serde(default)]
    pub(crate) fast_active: bool,
    /// The running (or last) turn's route: fast lane or primary (#378).
    #[serde(default)]
    pub(crate) route: HostRoute,
    #[serde(default)]
    pub(crate) turn_model: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub(crate) turn_reasoning_effort: Option<String>,
    #[serde(default)]
    pub(crate) provider_ready: bool,
    #[serde(default)]
    pub(crate) control: String,
    #[serde(default)]
    pub(crate) last_error: Option<String>,
    #[serde(default)]
    pub(crate) project: Option<HostProject>,
    /// The open project's pinned publish destination (#965); `None` when none is pinned.
    #[serde(default)]
    pub(crate) publish_pin: Option<HostPublishPin>,
    #[serde(default)]
    pub(crate) run: Option<HostRunInfo>,
    /// Host `CARGO_PKG_VERSION`; empty on hosts that predate the field.
    #[serde(default)]
    pub(crate) version: String,
}

#[derive(Debug, Clone)]
pub(crate) struct StatusSnapshot {
    pub(crate) source: String,
    pub(crate) host: Option<HostStatus>,
    pub(crate) error: Option<String>,
    pub(crate) health_host_guard: Option<String>,
    pub(crate) surface_latency_ms: Option<u64>,
    /// Control surface version and sandbox backend from `/health` (absent on older stacks).
    pub(crate) health_version: Option<String>,
    pub(crate) health_sandbox_backend: Option<String>,
    /// Public key the stack checks human-only requests against (#778); `None` when it has
    /// none, so approve, restore, git and model settings are refused.
    pub(crate) health_human_key: Option<String>,
}

impl Default for StatusSnapshot {
    fn default() -> Self {
        Self {
            source: String::new(),
            host: None,
            error: Some(NOT_POLLED.into()),
            health_host_guard: None,
            surface_latency_ms: None,
            health_version: None,
            health_sandbox_backend: None,
            health_human_key: None,
        }
    }
}

/// The fields of control `GET /health` the shell uses; each is `None` when absent or blank.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SurfaceHealth {
    pub(crate) host_guard: Option<String>,
    pub(crate) version: Option<String>,
    pub(crate) sandbox_backend: Option<String>,
    pub(crate) human_key: Option<String>,
}

pub(crate) fn parse_health(value: &serde_json::Value) -> SurfaceHealth {
    let field = |k: &str| {
        value
            .get(k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    SurfaceHealth {
        host_guard: field("host_guard"),
        version: field("version"),
        sandbox_backend: field("sandbox_backend"),
        human_key: field("human_key"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NavId {
    IrGraph,
    Memory,
    Facts,
    Agents,
    Console,
}

/// Turns Compact session keeps as they are (the host's default too).
const CONTEXT_COMPACT_KEEP_TURNS: usize = 2;

const NAV_WIDTH_EXPANDED: f32 = 180.0;
const NAV_WIDTH_COLLAPSED: f32 = 64.0;
const NAV_AUTO_COLLAPSE_WIDTH: f32 = 1020.0;

// Left-to-right gradient stops sampled from `media/menu-design.png` (selected IR Graph pill):
// brighter purple-violet on the left fading smoothly to dimmer dark slate-indigo on the right.
const NAV_ITEM_SELECTED_FILL_LEFT: Color32 = Color32::from_rgb(0x23, 0x1E, 0x4A);
const NAV_ITEM_SELECTED_FILL_RIGHT: Color32 = Color32::from_rgb(0x17, 0x16, 0x30);
const NAV_ITEM_SELECTED_BORDER_LEFT: Color32 = Color32::from_rgb(0x5A, 0x44, 0x9C);
const NAV_ITEM_SELECTED_BORDER_RIGHT: Color32 = Color32::from_rgb(0x24, 0x23, 0x40);
const NAV_ITEM_SELECTED_ICON: Color32 = Color32::from_rgb(0x8E, 0x6B, 0xFF);
const NAV_ITEM_SELECTED_TEXT: Color32 = Color32::from_rgb(0xF2, 0xF5, 0xFA);
pub(crate) const NAV_ITEM_HOVER_FILL: Color32 = Color32::from_rgba_premultiplied(10, 10, 10, 10);
const NAV_ITEM_HOVER_BORDER: Color32 = Color32::from_rgb(0x23, 0x2A, 0x38);
const NAV_ITEM_IDLE_INK: Color32 = Color32::from_rgb(0x9A, 0xA4, 0xB8);

#[allow(dead_code)]
fn is_nav_collapsed(pref: Option<bool>, window_width: f32) -> bool {
    pref.unwrap_or(window_width < NAV_AUTO_COLLAPSE_WIDTH)
}

/// How long the settings-reset notice stays up unless clicked away.
const TOAST_SECS: u64 = 12;

/// Machine-local stores `PetardApp` reads at start.
struct Boot {
    /// `recents.json`; `None` keeps the list in memory only.
    recents_path: Option<PathBuf>,
    /// Where saved model API keys live; `None` keeps typed keys for this window only.
    key_store: Option<Arc<dyn key_store::KeyStore>>,
    /// The desktop `./workspace` folder Open Project maps into; `None` imports as a copy.
    workspace_root: Option<PathBuf>,
}

struct PetardApp {
    tokens: Tokens,
    backdrop: shell::ShellBackdropCache,
    settings: SettingsStore,
    toast: Option<(String, Instant)>,
    logo: BrandLogo,
    /// `None` means responsive auto-collapse below `NAV_AUTO_COLLAPSE_WIDTH` (or 1400 px when
    /// Review is Expanded).
    nav_collapsed: Option<bool>,
    status: Arc<Mutex<StatusSnapshot>>,
    bus: Arc<Mutex<BusState>>,
    chat: Arc<Mutex<ChatState>>,
    ir_feed: Arc<Mutex<IrFeedState>>,
    review_feed: Arc<Mutex<ReviewFeedState>>,
    review_dirty: Arc<AtomicBool>,
    chat_dirty: Arc<AtomicBool>,
    chat_refresh_inflight: Arc<AtomicBool>,
    /// Review pane layout is app-global; its per-project state is reset on every project change.
    review_view: ReviewViewState,
    run_store: Arc<Mutex<RunControlStore>>,
    /// Latest `GET /api/index/status`. `None` hides the bottom-bar indicator (including 404).
    index_status: Arc<Mutex<Option<transport::IndexStatus>>>,
    settings_modal: SettingsModalState,
    last_poll: Option<Instant>,
    state: AppState,
    /// Present exactly while `state.screen` is `Workspace`.
    workspace: Option<WorkspaceUi>,
    /// Back / forward clicked in the titlebar, applied to the workspace this frame.
    nav_request: Option<nav_history::NavStep>,
    /// Ctrl+Tab (`false`) / Ctrl+Shift+Tab (`true`) taken from this frame's raw input.
    page_tab: Option<bool>,
    /// Last `chat::client::project_create_marker` count folded into a project switch.
    seen_project_creates: u64,
    /// The page the open workspace showed last frame; `None` outside a workspace. A project
    /// switch that rebuilds the workspace in place keeps it (#305).
    live_nav: Option<NavId>,
    /// Host project id the last status poll showed, so a newly opened one is recorded once.
    last_host_project: Option<String>,
    /// Sandbox (`surface_key`) `last_host_project` belongs to.
    last_host_surface: String,
    /// Close guard Stop result, written by its worker thread.
    stop_result: Arc<Mutex<Option<Result<(), String>>>>,
    /// `POST /api/project/close` result, written by its worker thread.
    close_result: Arc<Mutex<Option<Result<(), String>>>>,
    app_menu: menu::AppMenuState,
    /// Ctrl+Shift+P command palette / Ctrl+P quick open (#288).
    palette: command_palette::PaletteState,
    recents: entry::recents::Recents,
    entry_ui: entry::EntryUiState,
    /// `POST /api/project/open` result with the project id it was for.
    open_result: OpenSlot,
    /// Off-thread workspace construction + recents persistence result.
    enter_result: EnterSlot,
    /// Monotonic counter matching in-flight `petard-workspace-enter` jobs.
    enter_seq: u64,
    /// Wakes `petard-status-ping` immediately after open/create succeeds.
    status_wake: Arc<AtomicBool>,
    /// Preserved context for an Entry-initiated open so failures offer inline Retry.
    pending_open_origin: Option<OpenOrigin>,
    /// Inline open failure banner shown on Entry after a failed Entry-initiated open.
    entry_open_error: Option<entry::loading::OpenFailure>,
    /// Missing-check worker output: ids of entries whose project is gone.
    missing_result: Arc<Mutex<Option<std::collections::HashSet<String>>>>,
    missing_checked_at: Option<Instant>,
    /// The toast showing this message offers Undo for the last recents removal.
    undo_toast: Option<String>,
    /// For posting to the bottom-bar activity feed from helpers that are not handed a context.
    ui_ctx: egui::Context,
    /// The window minimum last sent, in UI points (None = not yet).
    min_size_sent: Option<Vec2>,
    /// The toast showing this message offers Reopen for this host project id.
    reopen_toast: Option<(String, String)>,
    /// New Project / Open Project sheet.
    flow: Option<entry::flows::Flow>,
    /// The workspace opened while the sheet's request was running.
    flow_entered: bool,
    /// Host `./workspace` mount on this machine, for opening folders in place.
    workspace_root: Option<PathBuf>,
    create_result: Arc<Mutex<Option<Result<(), String>>>>,
    create_inflight: Arc<AtomicBool>,
    create_cancel: Arc<AtomicBool>,
    classify_result: Arc<Mutex<Vec<(String, entry::flows::local::LocalClass)>>>,
    pick_result: PickSlot,
    /// Recent entry the open folder picker relocates; `None` when it feeds the sheet.
    pick_locate: Option<String>,
    sandbox_result: Arc<Mutex<Option<Result<entry::recents::ProjectList, String>>>>,
    /// Folder on this machine behind the sheet's pending local or import request.
    pending_local_path: Option<String>,
    /// Credential for the clone being submitted; moved into the create worker, never stored.
    pending_clone_auth: Option<entry::flows::clone::AuthSource>,
    /// Clone job progress written by the create worker's poll loop.
    clone_progress: Arc<Mutex<Option<entry::flows::JobProgress>>>,
    /// Live `ssh -N -L` tunnel; while set, every request goes to the remote sandbox.
    ssh_tunnel: Option<ssh_tunnel::SshTunnel>,
    ssh_result: Arc<Mutex<Option<entry::flows::ssh::SshOutcome>>>,
    key_pick_result: PickSlot,
    gh_status_result: Arc<Mutex<Option<github::GhAuthStatus>>>,
    gh_repos_result: RepoListSlot,
    gh_session_result: Arc<Mutex<Option<github_session::SessionUpdate>>>,
    /// `Reopen last project on startup` has had its one chance.
    reopen_checked: bool,
}

type OpenSlot = Arc<Mutex<Option<(String, Result<(), chat::client::OpenError>)>>>;
type EnterSlot = Arc<Mutex<Option<EnterWorkspaceResult>>>;
type PickSlot = Arc<Mutex<Option<Option<PathBuf>>>>;
type RepoListSlot = Arc<Mutex<Option<Result<Vec<github::GithubRepo>, String>>>>;

struct EnterWorkspaceResult {
    seq: u64,
    workspace: WorkspaceUi,
    from_flow: bool,
    save_error: Option<String>,
    /// Recents entry for the project. Its saved chat draft is taken only when this result is
    /// applied, so a superseded enter never loses it.
    recent_id: Option<String>,
}

#[derive(Debug, Clone)]
struct OpenOrigin {
    project_id: Option<String>,
    project_name: Option<String>,
    recent_id: Option<String>,
}

enum SshJob {
    Test(ssh_tunnel::SshProfile),
    Connect(ssh_tunnel::SshProfile),
    Trust {
        profile: ssh_tunnel::SshProfile,
        raw_key_line: String,
        connect: bool,
    },
}

/// How often the Entry page re-runs the Recent Projects missing check.
const MISSING_CHECK_EVERY: Duration = Duration::from_secs(30);

impl PetardApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        settings: SettingsStore,
        settings_notice: Option<String>,
        intent: LaunchIntent,
    ) -> Self {
        let boot = Boot {
            recents_path: settings_path().map(|p| p.with_file_name(entry::recents::FILE_NAME)),
            key_store: key_store::os_store(),
            workspace_root: entry::flows::local::workspace_root_from_env(),
        };
        Self::with_boot(cc, settings, settings_notice, intent, boot)
    }

    /// `new` with the machine-local stores named by the caller: the e2e target passes none, so
    /// a scenario never reads or writes the user's recents or saved model keys.
    fn with_boot(
        cc: &eframe::CreationContext<'_>,
        settings: SettingsStore,
        settings_notice: Option<String>,
        intent: LaunchIntent,
        boot: Boot,
    ) -> Self {
        let prefs = settings.get();
        let tokens = Tokens::default();
        if let Some(render) = &cc.wgpu_render_state {
            let info = render.adapter.get_info();
            log::info!(
                "renderer: wgpu {:?} on {} ({:?}, driver {})",
                info.backend,
                info.name,
                info.device_type,
                info.driver_info
            );
        }
        egui_material_icons::initialize(&cc.egui_ctx);
        theme::install_symbol_fallback(&cc.egui_ctx);
        theme::apply(&cc.egui_ctx, &tokens);
        let logo = BrandLogo::new(&cc.egui_ctx);
        let status = Arc::new(Mutex::new(StatusSnapshot::default()));
        let bus = Arc::new(Mutex::new(BusState::default()));
        let chat = Arc::new(Mutex::new(ChatState::default()));
        let ir_feed = Arc::new(Mutex::new(IrFeedState::default()));
        let review_feed = Arc::new(Mutex::new(ReviewFeedState::default()));
        let review_dirty = Arc::new(AtomicBool::new(false));
        let chat_dirty = Arc::new(AtomicBool::new(false));
        let chat_refresh_inflight = Arc::new(AtomicBool::new(false));
        let run_store = Arc::new(Mutex::new(RunControlStore::default()));
        let index_status = Arc::new(Mutex::new(None));
        let host_up = Arc::new(Mutex::new(false));
        let status_wake = Arc::new(AtomicBool::new(false));
        // Keys typed in Settings, also saved in the OS secret store where there is one so
        // an app restart keeps them (#168). The status poller shares them to re-send the
        // saved provider's key when the host restarts.
        let provider_keys = Arc::new(Mutex::new(match boot.key_store {
            Some(store) => settings::PopupKeys::with_store(store),
            None => settings::PopupKeys::default(),
        }));
        spawn_status_poller(
            Arc::clone(&status),
            Arc::clone(&chat),
            Arc::clone(&host_up),
            Arc::clone(&run_store),
            Arc::clone(&index_status),
            settings.shared(),
            Arc::clone(&provider_keys),
            Arc::clone(&status_wake),
            Some(cc.egui_ctx.clone()),
        );
        bus::spawn_bus_poller(
            Arc::clone(&bus),
            host_up,
            Arc::clone(&review_dirty),
            Arc::clone(&chat_dirty),
            Arc::clone(&run_store),
            Some(cc.egui_ctx.clone()),
        );
        ir_graph::spawn_ir_poller(Arc::clone(&ir_feed));
        review::spawn_review_poller(Arc::clone(&review_feed), Arc::clone(&review_dirty));
        let mut review_view = ReviewViewState::default();
        review_view.terminal.set_closed_store(
            settings_path().map(|p| p.with_file_name(terminal_tab::CLOSED_FILE_NAME)),
        );
        if prefs.layout.remember_review_layout {
            if let Some(storage) = cc.storage {
                review_view.load_from_storage(storage);
            }
        }
        let (recents, recents_notice) = entry::recents::Recents::load(boot.recents_path);
        let notice = settings_notice
            .into_iter()
            .chain(recents_notice)
            .chain(intent.notes.iter().cloned())
            .collect::<Vec<_>>()
            .join(" ");
        let mut app = Self {
            tokens,
            backdrop: shell::ShellBackdropCache::default(),
            settings,
            toast: None,
            logo,
            nav_collapsed: prefs.layout.sidebar_collapsed,
            status,
            bus,
            chat,
            ir_feed,
            review_feed,
            review_dirty,
            chat_dirty,
            chat_refresh_inflight,
            review_view,
            run_store,
            index_status,
            settings_modal: SettingsModalState::with_provider_keys(provider_keys),
            last_poll: None,
            state: AppState::new(intent, Instant::now()),
            workspace: None,
            nav_request: None,
            page_tab: None,
            seen_project_creates: 0,
            live_nav: None,
            last_host_project: None,
            last_host_surface: String::new(),
            stop_result: Arc::new(Mutex::new(None)),
            close_result: Arc::new(Mutex::new(None)),
            app_menu: menu::AppMenuState::default(),
            palette: command_palette::PaletteState::default(),
            recents,
            entry_ui: entry::EntryUiState::default(),
            open_result: Arc::new(Mutex::new(None)),
            enter_result: Arc::new(Mutex::new(None)),
            enter_seq: 0,
            status_wake,
            pending_open_origin: None,
            entry_open_error: None,
            missing_result: Arc::new(Mutex::new(None)),
            missing_checked_at: None,
            undo_toast: None,
            ui_ctx: cc.egui_ctx.clone(),
            min_size_sent: None,
            reopen_toast: None,
            flow: None,
            flow_entered: false,
            workspace_root: boot.workspace_root,
            create_result: Arc::new(Mutex::new(None)),
            create_inflight: Arc::new(AtomicBool::new(false)),
            create_cancel: Arc::new(AtomicBool::new(false)),
            classify_result: Arc::new(Mutex::new(Vec::new())),
            pick_result: Arc::new(Mutex::new(None)),
            pick_locate: None,
            sandbox_result: Arc::new(Mutex::new(None)),
            pending_local_path: None,
            pending_clone_auth: None,
            clone_progress: Arc::new(Mutex::new(None)),
            ssh_tunnel: None,
            ssh_result: Arc::new(Mutex::new(None)),
            key_pick_result: Arc::new(Mutex::new(None)),
            gh_status_result: Arc::new(Mutex::new(None)),
            gh_repos_result: Arc::new(Mutex::new(None)),
            gh_session_result: Arc::new(Mutex::new(None)),
            reopen_checked: false,
        };
        app.apply_settings(&cc.egui_ctx, &prefs);
        if !notice.is_empty() {
            activity::warn(&cc.egui_ctx, notice);
        }
        app
    }

    /// Pushes Local settings into the subsystems that read them. Safe to call on every change.
    fn apply_settings(&mut self, ctx: &egui::Context, prefs: &UiSettings) {
        endpoints::configure(match &self.ssh_tunnel {
            Some(t) => endpoints::Endpoints::new(t.local_surface_url(), None),
            None => prefs.connection.endpoints(),
        });
        ctx.set_zoom_factor(prefs.display.ui_scale);
        self.review_view
            .set_code_font_size(prefs.display.code_font_size);
        if let Some(ws) = self.workspace.as_mut() {
            ws.apply_prefs(prefs);
        }
    }

    /// Writes back values the user changed outside Settings: egui's `Ctrl+=/-/0` zoom and the
    /// sidebar toggle. Out-of-range zoom is pulled back into the supported range.
    fn sync_settings_from_ui(&mut self, ctx: &egui::Context) {
        let zoom = ctx.zoom_factor();
        let clamped = settings::clamp_ui_scale(zoom);
        if (clamped - zoom).abs() > 1e-4 {
            ctx.set_zoom_factor(clamped);
        }
        let current = self.settings.get();
        let nav_collapsed = self.nav_collapsed;
        if (current.display.ui_scale - clamped).abs() > 1e-4
            || current.layout.sidebar_collapsed != nav_collapsed
        {
            self.settings.update(|s| {
                s.display.ui_scale = clamped;
                s.layout.sidebar_collapsed = nav_collapsed;
            });
        }
        // The minimum window size is in UI points, so it grows with zoom: a 760 px window at
        // 1.5x would otherwise leave the title bar about 507 pt (#984).
        let monitor = ctx.input(|i| i.viewport().monitor_size);
        let target = min_window_target(ctx.zoom_factor(), monitor);
        if let Some(cmd) = min_size_command(self.min_size_sent, target) {
            ctx.send_viewport_cmd(cmd);
            self.min_size_sent = Some(target);
        }
        self.settings.tick();
        if let Some(err) = self.settings.take_save_error() {
            activity::error(ctx, err);
        }
        if let Some(wait) = self.settings.retry_in() {
            ctx.request_repaint_after(wait);
        }
    }

    /// Draws the toast; returns a host project id when its Reopen button was clicked.
    fn show_toast(&mut self, ctx: &egui::Context) -> Option<String> {
        let (msg, shown_at) = self.toast.as_ref()?;
        let remaining = Duration::from_secs(TOAST_SECS).saturating_sub(shown_at.elapsed());
        if remaining.is_zero() {
            self.toast = None;
            return None;
        }
        let t = &self.tokens;
        let offer = toast_offer(
            msg,
            self.undo_toast.as_deref(),
            self.recents.can_undo(),
            self.reopen_toast.as_ref(),
        );
        let mut clicked = false;
        let resp = egui::Area::new(egui::Id::new("settings_toast"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_BOTTOM, Vec2::new(0.0, -72.0))
            .show(ctx, |ui| {
                shell::popover_frame(egui::Margin::symmetric(12, 8)).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        // An amber dot marks the notice; the frame itself has no border.
                        let (dot, _) =
                            ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                        ui.painter()
                            .circle_filled(dot.center(), 3.5, t.amber.gamma_multiply(0.85));
                        ui.label(RichText::new(msg.as_str()).color(t.ink).size(12.0));
                        if let Some(label) = offer.label() {
                            clicked = shell::themed_ghost_button(ui, t, label, true).clicked();
                        }
                    });
                });
            })
            .response;
        let dismissed = offer == ToastOffer::None
            && resp
                .interact(Sense::click())
                .on_hover_text("Click to dismiss")
                .clicked();
        if clicked {
            self.toast = None;
            match offer {
                ToastOffer::Undo => {
                    self.recents.undo();
                    self.save_recents();
                    self.undo_toast = None;
                }
                ToastOffer::Reopen(id) => {
                    self.reopen_toast = None;
                    return Some(id);
                }
                ToastOffer::None => {}
            }
        } else if dismissed {
            self.toast = None;
        } else {
            ctx.request_repaint_after(remaining);
        }
        None
    }

    fn snapshot(&self) -> StatusSnapshot {
        self.status.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn bus_snapshot(&self) -> BusState {
        self.bus.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn chat_snapshot(&self) -> ChatState {
        self.chat.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn ir_snapshot(&self) -> IrFeedState {
        self.ir_feed.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn guard_facts(
        &self,
        snap: &StatusSnapshot,
        chat: &ChatState,
        ir_feed: &IrFeedState,
    ) -> GuardFacts {
        let run_view = self
            .run_store
            .lock()
            .map(|g| g.view.clone())
            .unwrap_or_default();
        let host_live = snap
            .host
            .as_ref()
            .and_then(|h| h.run.as_ref())
            .map(|r| r.live_targets)
            .unwrap_or(0);
        let proposed = self.review_feed.lock().ok().and_then(|g| {
            g.projection
                .as_ref()
                .filter(|p| p.status == review::feed::ProjectionStatus::Proposed)
                .map(|p| p.revision)
        });
        let mut facts = close_guard::collect_facts(
            &run_view,
            chat.turn_busy(),
            host_live,
            extract_live_target_labels(ir_feed),
            proposed,
        );
        if let Some(ws) = self.workspace.as_ref() {
            (facts.queued_messages, facts.draft_chars) = ws.unsent_work();
            facts.unsaved_facts_drafts = ws.unsaved_facts_drafts();
        }
        facts.stop_behavior = self.settings.get().run.stop_behavior;
        facts
    }

    fn dispatch(&mut self, ctx: &egui::Context, event: Event, facts: &GuardFacts) {
        let now = Instant::now();
        let effects = self.state.handle(event, now, facts);
        self.apply_effects(ctx, effects, now);
    }

    /// Feeds this frame's host status, timers, worker results and the window close request into
    /// the state machine.
    fn drive_state(
        &mut self,
        ctx: &egui::Context,
        snap: &StatusSnapshot,
        facts: &GuardFacts,
        now: Instant,
    ) {
        let was_opening = self.state.open_progress().cloned();
        self.remember_host_project(snap);
        let marker = chat::client::project_create_marker();
        let self_initiated = marker.is_some_and(|(seq, at)| {
            seq != self.seen_project_creates && at.elapsed() < app_state::OPEN_TIMEOUT
        });
        let mut effects = self.state.handle(
            Event::Poll {
                host: host_view(snap),
                self_initiated,
            },
            now,
            facts,
        );
        if self
            .create_inflight
            .load(std::sync::atomic::Ordering::Acquire)
        {
            self.state.keep_opening(now);
        }
        effects.extend(self.state.handle(Event::Tick, now, facts));
        let created = self.create_result.lock().ok().and_then(|mut g| g.take());
        match created {
            Some(Ok(())) => {
                if let Some(f) = self.flow.as_mut() {
                    f.job_mut().apply(entry::sheet::JobEvent::Accepted);
                }
                effects.extend(self.state.handle(Event::CreateAccepted, now, facts));
            }
            Some(Err(e)) => effects.extend(self.state.handle(Event::OpenFailed(e), now, facts)),
            None => {}
        }
        let stop = self.stop_result.lock().ok().and_then(|mut g| g.take());
        if let Some(result) = stop {
            effects.extend(self.state.handle(Event::StopFinished(result), now, facts));
        }
        let mut open_failure_gone = false;
        let opened = self.open_result.lock().ok().and_then(|mut g| g.take());
        match opened {
            Some((project_id, Ok(()))) => {
                if let Some(entry::flows::Flow::Open(f)) = self.flow.as_mut() {
                    f.job.apply(entry::sheet::JobEvent::Accepted);
                }
                effects.extend(
                    self.state
                        .handle(Event::OpenAccepted(project_id), now, facts),
                );
            }
            Some((project_id, Err(e))) => {
                open_failure_gone = e.gone;
                if e.gone {
                    let surface = self.surface_key();
                    let id = self
                        .recents
                        .find_host(&project_id, &surface)
                        .map(|r| r.id.clone());
                    if let Some(id) = id {
                        self.recents.mark_missing(&id);
                        self.entry_ui.expanded = Some(id);
                    }
                }
                effects.extend(self.state.handle(Event::OpenFailed(e.message), now, facts));
            }
            None => {}
        }
        let entered = self.enter_result.lock().ok().and_then(|mut g| g.take());
        if let Some(res) = entered {
            if res.seq == self.enter_seq {
                let project = res.workspace.project.clone();
                let prefs = self.settings.get();
                let mut ws = res.workspace;
                // Take the saved chat draft only now that this workspace is the one entered.
                if let Some(draft) = res.recent_id.and_then(|id| self.recents.take_draft(&id)) {
                    if prefs.projects.keep_drafts_in_recents && ws.chat_draft.is_empty() {
                        ws.chat_draft = draft;
                    }
                    self.save_recents();
                }
                self.workspace = Some(ws);
                self.flow_entered |= res.from_flow;
                self.pending_open_origin = None;
                self.entry_open_error = None;
                if let Ok(mut g) = self.chat.lock() {
                    g.on_reconnect();
                }
                self.chat_dirty
                    .store(true, std::sync::atomic::Ordering::Release);
                self.review_view
                    .reset_project_state(prefs.display.code_font_size);
                if let Some((seq, _)) = chat::client::project_create_marker() {
                    self.seen_project_creates = seq;
                }
                if let Some(err) = res.save_error {
                    activity::error(
                        &self.ui_ctx,
                        format!("Could not save recent projects: {err}"),
                    );
                }
                effects.extend(
                    self.state
                        .handle(Event::WorkspaceReady(project), now, facts),
                );
            }
        }
        let closed = self.close_result.lock().ok().and_then(|mut g| g.take());
        if let Some(result) = closed {
            effects.extend(self.state.handle(Event::CloseFinished(result), now, facts));
        }
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::ALT, egui::Key::F4)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            effects.extend(self.state.handle(Event::WindowCloseRequested, now, facts));
        }
        if matches!(self.state.screen, app_state::Screen::Booting { .. })
            || self.state.overlay != Overlay::None
            || self.state.closing()
        {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        self.route_open_failure(&mut effects, was_opening.as_ref(), open_failure_gone);
        self.apply_effects(ctx, effects, now);
    }

    /// Routes an open/create failure or timeout to the active flow sheet (inline error + Retry)
    /// or to Entry's inline recovery banner (preserving which project/recent failed).
    fn route_open_failure(
        &mut self,
        effects: &mut Vec<Effect>,
        was_opening: Option<&app_state::OpenProgress>,
        gone: bool,
    ) {
        let entered_now = effects
            .iter()
            .any(|e| matches!(e, Effect::EnterWorkspace(_)));
        let Some(msg) = effects.iter().find_map(|e| match e {
            Effect::Toast(m) => Some(m.clone()),
            _ => None,
        }) else {
            return;
        };
        if let Some(flow) = self.flow.as_mut() {
            if flow.tracks_project_request()
                && flow.job().busy()
                && !self.flow_entered
                && !self.state.project_action_pending()
                && !entered_now
            {
                effects.retain(|e| !matches!(e, Effect::Toast(_)));
                let cancelled =
                    msg == entry::flows::local::CANCELLED || msg == entry::flows::clone::CANCELLED;
                if let entry::flows::Flow::Open(open_flow) = flow {
                    if open_flow.job.phase == entry::sheet::JobPhase::Cancelling && cancelled {
                        open_flow.clear_opening();
                        open_flow.job.apply(entry::sheet::JobEvent::Cancelled);
                    } else {
                        open_flow.on_open_failed(msg, gone);
                    }
                } else {
                    let job = flow.job_mut();
                    if job.phase == entry::sheet::JobPhase::Cancelling && cancelled {
                        job.apply(entry::sheet::JobEvent::Cancelled);
                    } else {
                        job.apply(entry::sheet::JobEvent::Fail(msg));
                    }
                }
                self.pending_local_path = None;
                self.pending_clone_auth = None;
                self.pending_open_origin = None;
                return;
            }
        }

        // No flow sheet owns this failure: if an Entry-initiated open just failed or timed out,
        // surface an inline themed error banner on Entry with Retry instead of a toast-only notice.
        if was_opening.is_some()
            && !self.state.is_opening()
            && !self.state.is_workspace()
            && !entered_now
        {
            effects.retain(|e| !matches!(e, Effect::Toast(_)));
            let origin = self.pending_open_origin.take();
            let project_id = origin
                .as_ref()
                .and_then(|o| o.project_id.clone())
                .or_else(|| was_opening.and_then(|p| p.project_id.clone()));
            let project_name = origin
                .as_ref()
                .and_then(|o| o.project_name.clone())
                .or_else(|| was_opening.and_then(|p| p.project_name.clone()));
            let recent_id = origin.and_then(|o| o.recent_id);
            self.entry_open_error = Some(entry::loading::OpenFailure {
                message: msg,
                project_id,
                project_name,
                recent_id,
                gone,
            });
        }
    }

    fn apply_effects(&mut self, ctx: &egui::Context, effects: Vec<Effect>, now: Instant) {
        for effect in effects {
            match effect {
                Effect::EnterWorkspace(project) => {
                    self.spawn_enter_workspace(ctx, project);
                }
                Effect::LeaveWorkspace => {
                    self.live_nav = None;
                    self.enter_seq = self.enter_seq.wrapping_add(1);
                    if let Ok(mut g) = self.enter_result.lock() {
                        *g = None;
                    }
                    if let Some(ws) = self.workspace.take() {
                        let surface = self.surface_key();
                        let id = self
                            .recents
                            .find_host(&ws.project.id, &surface)
                            .map(|r| r.id.clone())
                            .filter(|_| self.settings.get().projects.keep_drafts_in_recents);
                        if let Some(id) = id {
                            self.recents.set_draft(&id, &ws.chat_draft);
                            self.save_recents();
                        }
                    }
                    self.missing_checked_at = None;
                    let font = self.settings.get().display.code_font_size;
                    self.review_view.reset_project_state(font);
                }
                Effect::CreateProject(spec) => self.spawn_create_request(ctx, spec),
                Effect::OpenProject(id) => self.spawn_open_request(ctx, id),
                Effect::CloseRequest(req) => self.spawn_close_request(ctx, req),
                Effect::CancelClose => ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose),
                Effect::SendClose => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                Effect::Stop(target) => self.spawn_guard_stop(ctx, target),
                // A failed or refused project action (open, close, follow).
                Effect::Toast(msg) => activity::error(ctx, msg),
                Effect::ClosedToast {
                    message,
                    project_id,
                } => {
                    self.reopen_toast = Some((message.clone(), project_id));
                    self.toast = Some((message, now));
                }
            }
        }
    }

    /// Runs workspace construction and recents persistence on a named worker thread so entering
    /// a workspace never blocks the egui frame loop.
    fn spawn_enter_workspace(&mut self, ctx: &egui::Context, project: ProjectRef) {
        let prefs = self.settings.get();
        let live = self.workspace.as_ref().map(|ws| ws.nav).or(self.live_nav);
        let nav = enter_nav(
            live,
            std::env::var("PETARD_UI_NAV").ok().as_deref(),
            prefs.layout.start_page,
        );
        log::info!(
            "entering workspace {} on {nav:?} ({})",
            project.id,
            if live.is_some() {
                "switched in place, page kept"
            } else {
                "start page"
            }
        );
        let from_flow = self
            .flow
            .as_ref()
            .is_some_and(|f| f.tracks_project_request() && f.job().busy());
        let local_path = self.pending_local_path.take().filter(|_| from_flow);
        let recent_id = self.upsert_recent_in_memory(&project, local_path);
        let recents_snapshot = self.recents.save_snapshot();
        self.enter_seq = self.enter_seq.wrapping_add(1);
        let seq = self.enter_seq;
        let slot = Arc::clone(&self.enter_result);
        if let Ok(mut g) = slot.lock() {
            *g = None;
        }
        let ctx_worker = ctx.clone();
        let spawned = spawn_enter_workspace_worker(
            ctx_worker,
            project.clone(),
            nav,
            prefs.clone(),
            recents_snapshot,
            seq,
            from_flow,
            recent_id.clone(),
            Arc::clone(&slot),
        );
        if spawned.is_err() {
            let ws = WorkspaceUi::production(ctx, project, nav, &prefs);
            let save_error = self.recents.save().err().map(|e| e.to_string());
            if let Ok(mut g) = slot.lock() {
                *g = Some(EnterWorkspaceResult {
                    seq,
                    workspace: ws,
                    from_flow,
                    save_error,
                    recent_id,
                });
            }
            ctx.request_repaint();
        }
    }

    fn spawn_guard_stop(&self, ctx: &egui::Context, target: transport::StopTargetOption) {
        let store = Arc::clone(&self.run_store);
        let slot = Arc::clone(&self.stop_result);
        let review_dirty = Arc::clone(&self.review_dirty);
        let ctx = ctx.clone();
        let run = match store.lock().map(|g| g.view.clone()) {
            Ok(transport::HostRunView::Live(r)) => *r,
            _ => serde_json::from_value(serde_json::json!({}))
                .unwrap_or_else(|_| unreachable!("an empty object always parses as a RunSnapshot")),
        };
        std::thread::Builder::new()
            .name("petard-guard-stop".into())
            .spawn(move || {
                let res = transport::send_control_blocking(
                    &store,
                    transport::ControlAction::Stop(target),
                    &run,
                    &ctx,
                );
                if res.is_ok() {
                    review_dirty.store(true, std::sync::atomic::Ordering::Release);
                }
                if let Ok(mut g) = slot.lock() {
                    *g = Some(res);
                }
                ctx.request_repaint();
            })
            .ok();
    }

    fn spawn_close_request(&self, ctx: &egui::Context, req: close_guard::CloseRequest) {
        let slot = Arc::clone(&self.close_result);
        let review_dirty = Arc::clone(&self.review_dirty);
        let chat_dirty = Arc::clone(&self.chat_dirty);
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("petard-project-close".into())
            .spawn(move || {
                let res = chat::client::close_project_blocking(&req);
                if res.is_ok() {
                    review_dirty.store(true, std::sync::atomic::Ordering::Release);
                    chat_dirty.store(true, std::sync::atomic::Ordering::Release);
                }
                if let Ok(mut g) = slot.lock() {
                    *g = Some(res);
                }
                ctx.request_repaint();
            })
            .ok();
    }

    fn save_recents(&mut self) {
        save_recents_to_feed(&self.ui_ctx, &self.recents);
    }

    /// Sandbox projects the host opened on its own (an agent's clone job, a switch the user did
    /// not follow) join Recent Projects the first time a poll shows them (#303).
    fn remember_host_project(&mut self, snap: &StatusSnapshot) {
        let host = host_view(snap);
        let surface = self.surface_key();
        // The same project id on another sandbox (local vs SSH) is a different entry.
        if self.last_host_surface != surface {
            self.last_host_project = None;
            self.last_host_surface = surface.clone();
        }
        let recents = &self.recents;
        let new = host_project_to_remember(&mut self.last_host_project, host, |id| {
            recents.find_host(id, &surface).is_some()
        });
        if let Some(project) = new {
            self.upsert_recent_in_memory(&project, None);
            self.save_recents();
        }
    }

    /// Upserts the entered project into Recent Projects in memory without blocking on disk I/O.
    fn upsert_recent_in_memory(
        &mut self,
        project: &ProjectRef,
        local_path: Option<String>,
    ) -> Option<String> {
        let snap = self.snapshot();
        let host_project = snap
            .host
            .as_ref()
            .and_then(|h| h.project.clone())
            .filter(|p| p.id == project.id)
            .unwrap_or_else(|| HostProject {
                id: project.id.clone(),
                name: project.name.clone(),
                ..HostProject::default()
            });
        let surface = self.surface_key();
        let mut entry =
            entry::recents::from_host(&host_project, &surface, entry::recents::now_unix());
        if let Some(t) = &self.ssh_tunnel {
            let p = t.profile();
            entry.locator = entry::recents::Locator::Ssh {
                user: p.user.clone(),
                host: p.host.clone(),
                port: p.port,
                path: host_project.workspace_path.clone(),
            };
        } else if let Some(path) =
            local_path.filter(|_| matches!(host_project.kind.as_str(), "local" | "upload"))
        {
            entry.locator = entry::recents::Locator::Local { path };
        }
        Some(self.recents.upsert(entry))
    }

    /// Recents key for the sandbox in use: the SSH destination while tunnelled (stable across
    /// local tunnel ports), else the configured surface URL.
    fn surface_key(&self) -> String {
        match &self.ssh_tunnel {
            Some(t) => entry::flows::ssh::surface_key(t.profile()),
            None => endpoints::current().surface_base().to_string(),
        }
    }

    fn spawn_create_request(&mut self, ctx: &egui::Context, spec: app_state::ProjectSpec) {
        use std::sync::atomic::Ordering;
        let slot = Arc::clone(&self.create_result);
        let inflight = Arc::clone(&self.create_inflight);
        let cancel = Arc::clone(&self.create_cancel);
        let review_dirty = Arc::clone(&self.review_dirty);
        let chat_dirty = Arc::clone(&self.chat_dirty);
        let status_wake = Arc::clone(&self.status_wake);
        let progress = Arc::clone(&self.clone_progress);
        let auth = self
            .pending_clone_auth
            .take()
            .filter(|_| matches!(spec, app_state::ProjectSpec::Clone { .. }));
        if let Ok(mut g) = progress.lock() {
            *g = None;
        }
        let ctx = ctx.clone();
        cancel.store(false, Ordering::Release);
        inflight.store(true, Ordering::Release);
        let spawned = std::thread::Builder::new()
            .name("petard-project-create".into())
            .spawn(move || {
                let res = chat::client::create_project_blocking(&spec, &cancel, auth, &progress);
                if res.is_ok() {
                    review_dirty.store(true, Ordering::Release);
                    chat_dirty.store(true, Ordering::Release);
                    status_wake.store(true, Ordering::Release);
                }
                if let Ok(mut g) = slot.lock() {
                    *g = Some(res);
                }
                inflight.store(false, Ordering::Release);
                ctx.request_repaint();
            });
        if spawned.is_err() {
            self.create_inflight.store(false, Ordering::Release);
            if let Ok(mut g) = self.create_result.lock() {
                *g = Some(Err("Could not start the project request.".into()));
            }
        }
    }

    fn spawn_classify(&self, ctx: &egui::Context, path: PathBuf) {
        let slot = Arc::clone(&self.classify_result);
        let root = self.workspace_root.clone();
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("petard-folder-check".into())
            .spawn(move || {
                let class = entry::flows::local::classify_local(&path, root.as_deref());
                if let Ok(mut g) = slot.lock() {
                    g.push((path.display().to_string(), class));
                }
                ctx.request_repaint();
            })
            .ok();
    }

    fn spawn_sandbox_list(&mut self, ctx: &egui::Context) {
        if let Some(entry::flows::Flow::Open(f)) = self.flow.as_mut() {
            if f.sandbox.loading {
                return;
            }
            f.sandbox.loading = true;
            f.sandbox.error = None;
        }
        let slot = Arc::clone(&self.sandbox_result);
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("petard-project-list".into())
            .spawn(move || {
                let res = chat::client::list_projects_blocking()
                    .map_err(|e| format!("Could not list sandbox projects: {e}"));
                if let Ok(mut g) = slot.lock() {
                    *g = Some(res);
                }
                ctx.request_repaint();
            })
            .ok();
    }

    /// Runs a sandbox project rename or delete off the UI thread, then lists the sandbox
    /// again; a refusal shows above the list, which stays as it was.
    fn spawn_sandbox_edit(
        &mut self,
        ctx: &egui::Context,
        op: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) {
        if let Some(entry::flows::Flow::Open(f)) = self.flow.as_mut() {
            if f.sandbox.loading {
                return;
            }
            f.sandbox.loading = true;
            f.sandbox.error = None;
        }
        let slot = Arc::clone(&self.sandbox_result);
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("petard-project-edit".into())
            .spawn(move || {
                let res = op().and_then(|()| {
                    chat::client::list_projects_blocking()
                        .map_err(|e| format!("Could not list sandbox projects: {e}"))
                });
                if let Ok(mut g) = slot.lock() {
                    *g = Some(res);
                }
                ctx.request_repaint();
            })
            .ok();
    }

    fn spawn_picker(&mut self, ctx: &egui::Context, locate: Option<String>) {
        if self.pick_locate.is_some()
            || matches!(&self.flow, Some(entry::flows::Flow::Open(f)) if f.picking)
        {
            return;
        }
        let title = if locate.is_some() {
            "Locate the project folder"
        } else {
            if let Some(entry::flows::Flow::Open(f)) = self.flow.as_mut() {
                f.picking = true;
            }
            "Open a folder"
        };
        self.pick_locate = locate;
        entry::flows::local::spawn_pick_folder(ctx, title, Arc::clone(&self.pick_result));
    }

    fn open_flow(&mut self, flow: entry::flows::Flow) {
        if self.flow.as_ref().is_some_and(|f| f.job().busy()) {
            return;
        }
        self.flow_entered = false;
        self.pending_local_path = None;
        self.flow = Some(flow);
    }

    fn open_new_project_sheet(&mut self) {
        if !matches!(self.flow, Some(entry::flows::Flow::New(_))) {
            let toolchain = self.settings.get().projects.default_toolchain;
            self.open_flow(entry::flows::Flow::New(entry::flows::NewProjectFlow::new(
                &toolchain,
            )));
        }
    }

    fn open_clone_sheet(&mut self, url: &str, branch: Option<&str>) {
        let flow = if url.is_empty() {
            entry::flows::CloneFlow::new()
        } else {
            entry::flows::CloneFlow::prefilled(url, branch, None)
        };
        self.open_flow(entry::flows::Flow::Clone(flow));
    }

    fn open_ssh_sheet(&mut self, ctx: &egui::Context, profile_id: Option<&str>) {
        if matches!(self.flow, Some(entry::flows::Flow::Ssh(_))) && profile_id.is_none() {
            return;
        }
        let connected = self.ssh_tunnel.as_ref().map(|t| {
            let p = t.profile();
            format!(
                "{}:{} (local port {})",
                p.destination(),
                p.port,
                t.local_port()
            )
        });
        let selected = profile_id
            .map(str::to_string)
            .or_else(|| self.ssh_tunnel.as_ref().map(|t| t.profile().id.clone()));
        self.open_flow(entry::flows::Flow::Ssh(entry::flows::SshFlow::new(
            self.recents.ssh_profiles().to_vec(),
            selected.as_deref(),
            connected,
        )));
        ctx.request_repaint();
    }

    fn open_github_sheet(&mut self, ctx: &egui::Context) {
        if matches!(self.flow, Some(entry::flows::Flow::Github(_))) {
            return;
        }
        self.open_flow(entry::flows::Flow::Github(entry::flows::GithubFlow::new()));
        if matches!(self.flow, Some(entry::flows::Flow::Github(_))) {
            self.spawn_gh_status(ctx);
            self.spawn_session_status(ctx);
        }
    }

    fn spawn_gh_status(&self, ctx: &egui::Context) {
        let slot = Arc::clone(&self.gh_status_result);
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("petard-gh-status".into())
            .spawn(move || {
                let status = github::check_gh_auth_status();
                if let Ok(mut g) = slot.lock() {
                    *g = Some(status);
                }
                ctx.request_repaint();
            })
            .ok();
    }

    fn spawn_session_connect(&self, ctx: &egui::Context, offer: Option<github::TransientToken>) {
        let slot = Arc::clone(&self.gh_session_result);
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("petard-gh-session".into())
            .spawn(move || {
                let result = github_session::run_session_connect(offer);
                if let Ok(mut g) = slot.lock() {
                    *g = Some(github_session::SessionUpdate {
                        refresh: false,
                        result,
                    });
                }
                ctx.request_repaint();
            })
            .ok();
    }

    fn spawn_session_disconnect(&self, ctx: &egui::Context) {
        let slot = Arc::clone(&self.gh_session_result);
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("petard-gh-session".into())
            .spawn(move || {
                let result = github_session::run_session_disconnect();
                if let Ok(mut g) = slot.lock() {
                    *g = Some(github_session::SessionUpdate {
                        refresh: false,
                        result,
                    });
                }
                ctx.request_repaint();
            })
            .ok();
    }

    fn spawn_session_status(&self, ctx: &egui::Context) {
        let slot = Arc::clone(&self.gh_session_result);
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("petard-gh-session".into())
            .spawn(move || {
                let result = github_session::run_session_status();
                if let Ok(mut g) = slot.lock() {
                    *g = Some(github_session::SessionUpdate {
                        refresh: true,
                        result,
                    });
                }
                ctx.request_repaint();
            })
            .ok();
    }

    fn spawn_gh_list(&self, ctx: &egui::Context, owner: Option<String>, limit: usize) {
        let login = match &self.flow {
            Some(entry::flows::Flow::Github(f)) => f.login().map(str::to_string),
            _ => None,
        };
        let slot = Arc::clone(&self.gh_repos_result);
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("petard-gh-repos".into())
            .spawn(move || {
                let res = github::list_repos(limit, owner.as_deref(), login.as_deref());
                if let Ok(mut g) = slot.lock() {
                    *g = Some(res);
                }
                ctx.request_repaint();
            })
            .ok();
    }

    fn spawn_ssh(&mut self, ctx: &egui::Context, job: SshJob) {
        let slot = Arc::clone(&self.ssh_result);
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("petard-ssh".into())
            .spawn(move || {
                let out = match job {
                    SshJob::Test(p) => entry::flows::ssh::run_test(&p),
                    SshJob::Connect(p) => entry::flows::ssh::run_connect(&p),
                    SshJob::Trust {
                        profile,
                        raw_key_line,
                        connect,
                    } => entry::flows::ssh::run_trust(&profile, &raw_key_line, connect),
                };
                if let Ok(mut g) = slot.lock() {
                    *g = Some(out);
                }
                ctx.request_repaint();
            });
        if spawned.is_err() {
            if let Some(entry::flows::Flow::Ssh(f)) = self.flow.as_mut() {
                f.on_probe(entry::flows::ssh::SshProbe::Failed(
                    "Could not start the SSH check.".into(),
                ));
            }
        }
    }

    /// Points the shell at the remote sandbox behind `tunnel`.
    fn attach_tunnel(&mut self, ctx: &egui::Context, tunnel: ssh_tunnel::SshTunnel) {
        let profile = tunnel.profile().clone();
        if let Some(mut old) = self.ssh_tunnel.replace(tunnel) {
            old.disconnect();
        }
        let prefs = self.settings.get();
        self.apply_settings(ctx, &prefs);
        self.recents.upsert_ssh_profile(profile.clone());
        self.save_recents();
        self.missing_checked_at = None;
        self.flow = None;
        activity::post(
            ctx,
            activity::Activity::new(
                activity::ActivityKind::Done,
                format!(
                    "Connected to {}:{}. Pick a project from the remote sandbox.",
                    profile.destination(),
                    profile.port
                ),
            ),
        );
        self.open_flow(entry::flows::Flow::Open(
            entry::flows::OpenProjectFlow::new(entry::flows::OpenTab::Sandbox),
        ));
        self.spawn_sandbox_list(ctx);
    }

    /// Closes the tunnel and returns to the sandbox from Settings.
    fn detach_tunnel(&mut self, ctx: &egui::Context, notice: Option<String>) {
        let Some(mut t) = self.ssh_tunnel.take() else {
            return;
        };
        t.disconnect();
        let prefs = self.settings.get();
        self.apply_settings(ctx, &prefs);
        self.missing_checked_at = None;
        if let Some(entry::flows::Flow::Ssh(f)) = self.flow.as_mut() {
            f.connected = None;
        }
        activity::post(
            ctx,
            activity::Activity::new(
                activity::ActivityKind::Info,
                notice.unwrap_or_else(|| "Disconnected. Back on the local sandbox.".into()),
            ),
        );
    }

    fn open_project_sheet(&mut self, ctx: &egui::Context, path: Option<PathBuf>) {
        if !matches!(self.flow, Some(entry::flows::Flow::Open(_))) {
            self.open_flow(entry::flows::Flow::Open(
                entry::flows::OpenProjectFlow::new(entry::flows::OpenTab::Local),
            ));
        }
        if let (Some(path), Some(entry::flows::Flow::Open(f))) = (path, self.flow.as_mut()) {
            if let Some(entry::flows::FlowAction::Classify(p)) = f.choose_path(path) {
                self.spawn_classify(ctx, p);
            }
        }
    }

    /// A folder dropped on the window feeds the Open sheet; on Entry it opens the sheet.
    fn route_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input(|i| i.raw.dropped_files.first().and_then(|f| f.path.clone()));
        let Some(path) = dropped else {
            return;
        };
        let accepts = match &self.flow {
            Some(entry::flows::Flow::Open(f)) => !f.job.busy() && !self.state.is_opening(),
            Some(_) => false,
            None => {
                !self.state.is_workspace()
                    && !self.state.is_opening()
                    && !self.settings_modal.open
                    && !self.state.modal_overlay()
            }
        };
        if accepts {
            self.open_project_sheet(ctx, Some(path));
        }
    }

    fn show_flow(&mut self, ctx: &egui::Context, snap: &StatusSnapshot, facts: &GuardFacts) {
        let Some(mut flow) = self.flow.take() else {
            return;
        };
        let reachable = host_view(snap).reachable;
        let pending = self.state.project_action_pending();
        let blocked_reason = if !reachable {
            "The sandbox is offline. Reconnect to continue."
        } else {
            "Another project action is still running."
        };
        let hovering_files = ctx.input(|i| !i.raw.hovered_files.is_empty());
        let progress = matches!(flow, entry::flows::Flow::Clone(_))
            .then(|| self.clone_progress_now())
            .flatten();
        // SSH reaches another machine, so the local sandbox being offline does not block it.
        let needs_local = !matches!(flow, entry::flows::Flow::Ssh(_));
        let env = entry::flows::FlowEnv {
            can_submit: (reachable || !needs_local) && !pending,
            blocked_reason,
            workspace_root: self.workspace_root.as_deref(),
            now_unix: entry::recents::now_unix(),
            hovering_files,
            job_progress: progress.as_ref(),
            open_progress: self.state.open_progress(),
            in_workspace: self.state.is_workspace(),
        };
        let actions = flow.show(ctx, &self.tokens, &env);
        self.flow = Some(flow);
        for action in actions {
            self.run_flow_action(ctx, action, facts);
        }
    }

    /// The clone job as last seen by the worker's poll, or by a newer WS `project_job` pulse.
    fn clone_progress_now(&self) -> Option<entry::flows::JobProgress> {
        let polled = self.clone_progress.lock().ok().and_then(|g| g.clone())?;
        let pushed = self
            .bus
            .lock()
            .ok()
            .and_then(|g| g.latest_project_job.clone())
            .and_then(|v| entry::flows::JobProgress::from_json(&v))
            .filter(|p| p.job_id == polled.job_id && p.updated_at_ms > polled.updated_at_ms);
        Some(pushed.unwrap_or(polled))
    }

    fn run_flow_action(
        &mut self,
        ctx: &egui::Context,
        action: entry::flows::FlowAction,
        facts: &GuardFacts,
    ) {
        use entry::flows::FlowAction as A;
        match action {
            A::Close => {
                if !self.flow.as_ref().is_some_and(|f| f.job().busy()) {
                    self.flow = None;
                    self.pending_clone_auth = None;
                }
            }
            A::Submit(spec) => {
                self.pending_local_path = match &spec {
                    app_state::ProjectSpec::Local { source, .. } => self
                        .workspace_root
                        .as_ref()
                        .map(|root| root.join(source).display().to_string()),
                    app_state::ProjectSpec::Import { path, .. } => Some(path.display().to_string()),
                    app_state::ProjectSpec::Chat { .. } | app_state::ProjectSpec::Clone { .. } => {
                        None
                    }
                };
                // Held until a create worker takes it or the Clone sheet goes away, so a
                // submit that waits on the close guard still has it.
                if let Some(entry::flows::Flow::Clone(f)) = self.flow.as_mut() {
                    if let Some(auth) = f.take_auth() {
                        self.pending_clone_auth = Some(auth);
                    }
                }
                self.flow_entered = false;
                self.dispatch(ctx, Event::NewProject(spec), facts);
            }
            A::OpenSandboxList => {
                self.flow = None;
                self.open_flow(entry::flows::Flow::Open(
                    entry::flows::OpenProjectFlow::new(entry::flows::OpenTab::Sandbox),
                ));
                self.spawn_sandbox_list(ctx);
            }
            A::SshTest(p) => self.spawn_ssh(ctx, SshJob::Test(p)),
            A::SshConnect(p) => {
                if self.state.is_workspace() {
                    if let Some(entry::flows::Flow::Ssh(f)) = self.flow.as_mut() {
                        f.on_probe(entry::flows::ssh::SshProbe::Failed(
                            "Close the current project before switching sandboxes.".into(),
                        ));
                    }
                } else {
                    self.spawn_ssh(ctx, SshJob::Connect(p));
                }
            }
            A::SshTrust {
                profile,
                raw_key_line,
                connect,
            } => self.spawn_ssh(
                ctx,
                SshJob::Trust {
                    profile,
                    raw_key_line,
                    connect: connect && !self.state.is_workspace(),
                },
            ),
            A::SshDisconnect => {
                if !self.state.is_workspace() {
                    self.detach_tunnel(ctx, None);
                }
            }
            A::SshRemoveProfile(id) => {
                if self.recents.remove_ssh_profile(&id) {
                    self.save_recents();
                }
            }
            A::PickKeyFile => {
                if let Some(entry::flows::Flow::Ssh(f)) = self.flow.as_mut() {
                    if !f.picking_key {
                        f.picking_key = true;
                        entry::flows::local::spawn_pick_file(
                            ctx,
                            "Choose an SSH key file",
                            Arc::clone(&self.key_pick_result),
                        );
                    }
                }
            }
            A::GhStatus => self.spawn_gh_status(ctx),
            A::GhList { owner, limit } => self.spawn_gh_list(ctx, owner, limit),
            A::ConnectSession => {
                let offer = match self.flow.as_mut() {
                    Some(entry::flows::Flow::Github(f)) => f.take_session_offer(),
                    _ => None,
                };
                self.spawn_session_connect(ctx, offer);
            }
            A::DisconnectSession => self.spawn_session_disconnect(ctx),
            A::OpenClone { url, branch } => {
                let auth = match self.flow.as_mut() {
                    Some(entry::flows::Flow::Github(f)) => f.take_auth(),
                    _ => None,
                };
                self.flow = None;
                self.open_clone_sheet(&url, branch.as_deref());
                if let Some(entry::flows::Flow::Clone(f)) = self.flow.as_mut() {
                    f.set_auth(auth);
                }
            }
            A::OpenSandbox(id) => {
                let already_open = self.state.workspace_project().is_some_and(|p| p.id == id);
                if already_open {
                    self.flow = None;
                } else {
                    let name = match self.flow.as_ref() {
                        Some(entry::flows::Flow::Open(f)) => f.sandbox_display_name(&id),
                        _ => None,
                    };
                    self.pending_local_path = None;
                    self.pending_open_origin = None;
                    self.entry_open_error = None;
                    self.flow_entered = false;
                    let ev = match name {
                        Some(name) if !name.is_empty() => Event::OpenProjectWithName { id, name },
                        _ => Event::OpenProject(id),
                    };
                    self.dispatch(ctx, ev, facts);
                }
            }
            A::Browse => self.spawn_picker(ctx, None),
            A::Classify(path) => self.spawn_classify(ctx, path),
            A::RefreshSandbox => self.spawn_sandbox_list(ctx),
            A::RenameSandbox { id, name } => self.spawn_sandbox_edit(ctx, move || {
                chat::client::rename_project_blocking(&id, &name)
                    .map_err(|e| format!("Could not rename the project: {e}"))
            }),
            A::DeleteSandbox(id) => self.spawn_sandbox_edit(ctx, move || {
                chat::client::delete_project_blocking(&id)
                    .map_err(|e| format!("Could not delete the project: {e}"))
            }),
            A::ShowInExplorer(dir) => {
                if let Err(e) = chat::popups::show_in_folder(&dir) {
                    activity::error(&self.ui_ctx, format!("Could not show the folder: {e}"));
                }
            }
            A::CancelJob => {
                self.create_cancel
                    .store(true, std::sync::atomic::Ordering::Release);
                if let Some(f) = self.flow.as_mut() {
                    f.job_mut().apply(entry::sheet::JobEvent::Cancel);
                }
            }
        }
    }

    /// Folds SSH and GitHub worker results into their sheets.
    fn poll_remote_workers(&mut self, ctx: &egui::Context) {
        use entry::flows::Flow;
        let key = self.key_pick_result.lock().ok().and_then(|mut g| g.take());
        if let (Some(choice), Some(Flow::Ssh(f))) = (key, self.flow.as_mut()) {
            f.picking_key = false;
            if let Some(path) = choice {
                f.form.key_path = path.display().to_string();
                f.probe = None;
            }
        }
        let ssh = self.ssh_result.lock().ok().and_then(|mut g| g.take());
        match ssh {
            Some(entry::flows::ssh::SshOutcome::Connected(mut tunnel)) => {
                if matches!(self.flow, Some(Flow::Ssh(_))) && !self.state.is_workspace() {
                    self.attach_tunnel(ctx, tunnel);
                } else {
                    tunnel.disconnect();
                }
            }
            Some(entry::flows::ssh::SshOutcome::Probe(p)) => {
                if let Some(Flow::Ssh(f)) = self.flow.as_mut() {
                    f.on_probe(p);
                }
            }
            None => {}
        }
        let status = self.gh_status_result.lock().ok().and_then(|mut g| g.take());
        let mut list = None;
        if let (Some(status), Some(Flow::Github(f))) = (status, self.flow.as_mut()) {
            list = f.on_status(status);
        }
        if let Some(entry::flows::FlowAction::GhList { owner, limit }) = list {
            self.spawn_gh_list(ctx, owner, limit);
        }
        let repos = self.gh_repos_result.lock().ok().and_then(|mut g| g.take());
        if let (Some(repos), Some(Flow::Github(f))) = (repos, self.flow.as_mut()) {
            f.on_repos(repos);
        }
        let session = self
            .gh_session_result
            .lock()
            .ok()
            .and_then(|mut g| g.take());
        if let (Some(session), Some(Flow::Github(f))) = (session, self.flow.as_mut()) {
            f.on_session(session);
        }
    }

    /// A tunnel whose `ssh` process died drops back to the local sandbox.
    fn poll_tunnel(&mut self, ctx: &egui::Context) {
        if self.ssh_tunnel.as_mut().is_some_and(|t| !t.is_alive()) {
            self.detach_tunnel(
                ctx,
                Some("The SSH tunnel closed. Back on the local sandbox.".into()),
            );
        }
    }

    /// `Reopen last project on startup`: once, on Entry, when nothing else asked for a page.
    fn maybe_reopen_last(&mut self, ctx: &egui::Context, facts: &GuardFacts) {
        if self.reopen_checked
            || matches!(self.state.screen, app_state::Screen::Booting { .. })
            || !host_view(&self.snapshot()).reachable
        {
            return;
        }
        self.reopen_checked = true;
        let prefs = self.settings.get();
        let intent = self.state.intent();
        if !prefs.projects.reopen_last_on_startup
            || self.state.is_workspace()
            || intent.force_entry
            || intent.open.is_some()
            || intent.project.is_some()
            || self.flow.is_some()
            || self.state.overlay != Overlay::None
        {
            return;
        }
        let surface = self.surface_key();
        let last = self
            .recents
            .all()
            .iter()
            .filter(|r| r.host_project_id.is_some() && r.surface_url == surface)
            .max_by_key(|r| r.last_opened_unix)
            .cloned();
        if let Some(r) = last {
            if let Some(hid) = r.host_project_id {
                self.entry_open_error = None;
                self.pending_open_origin = Some(OpenOrigin {
                    project_id: Some(hid.clone()),
                    project_name: Some(r.name.clone()),
                    recent_id: Some(r.id),
                });
                self.dispatch(
                    ctx,
                    Event::OpenProjectWithName {
                        id: hid,
                        name: r.name,
                    },
                    facts,
                );
            }
        }
    }

    /// Folds worker results into the sheet and the recents list.
    fn poll_flow_workers(&mut self, ctx: &egui::Context) {
        self.poll_remote_workers(ctx);
        let picked = self.pick_result.lock().ok().and_then(|mut g| g.take());
        if let Some(picked) = picked {
            if let Some(id) = self.pick_locate.take() {
                if let Some(path) = picked {
                    let path = path.display().to_string();
                    if self.recents.set_local_path(&id, &path) {
                        self.save_recents();
                    }
                }
            } else if let Some(entry::flows::Flow::Open(f)) = self.flow.as_mut() {
                f.picking = false;
                if let Some(entry::flows::FlowAction::Classify(p)) =
                    picked.and_then(|p| f.choose_path(p))
                {
                    self.spawn_classify(ctx, p);
                }
            }
        }
        let classified = self
            .classify_result
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        let listed = self.sandbox_result.lock().ok().and_then(|mut g| g.take());
        let Some(entry::flows::Flow::Open(f)) = self.flow.as_mut() else {
            return;
        };
        for (path, class) in classified {
            f.set_class(&path, class);
        }
        if let Some(res) = listed {
            f.sandbox.loading = false;
            match res {
                Ok(list) => {
                    f.sandbox.error = None;
                    f.sandbox.list = Some(list);
                }
                Err(e) => f.sandbox.error = Some(e),
            }
        }
    }

    fn spawn_open_request(&self, ctx: &egui::Context, project_id: String) {
        let slot = Arc::clone(&self.open_result);
        let review_dirty = Arc::clone(&self.review_dirty);
        let chat_dirty = Arc::clone(&self.chat_dirty);
        let status_wake = Arc::clone(&self.status_wake);
        let ctx = ctx.clone();
        spawn_open_request_worker(
            ctx,
            project_id,
            slot,
            review_dirty,
            chat_dirty,
            status_wake,
            chat::client::open_project_blocking,
        );
    }

    /// Re-runs the missing check while Entry is showing, at most every `MISSING_CHECK_EVERY`.
    fn maybe_check_missing(&mut self, ctx: &egui::Context) {
        if let Some(missing) = self.missing_result.lock().ok().and_then(|mut g| g.take()) {
            self.recents.set_missing(missing);
        }
        if self.recents.is_empty()
            || self
                .missing_checked_at
                .is_some_and(|at| at.elapsed() < MISSING_CHECK_EVERY)
        {
            return;
        }
        self.missing_checked_at = Some(Instant::now());
        let entries = self.recents.all().to_vec();
        let surface = self.surface_key();
        let slot = Arc::clone(&self.missing_result);
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("petard-recents-check".into())
            .spawn(move || {
                let sandbox = chat::client::list_projects_blocking().ok();
                let missing = entry::recents::compute_missing(
                    &entries,
                    &surface,
                    sandbox.as_ref().map(|l| l.projects.as_slice()),
                    |p: &Path| p.exists(),
                );
                if let Ok(mut g) = slot.lock() {
                    *g = Some(missing);
                }
                ctx.request_repaint();
            })
            .ok();
    }

    fn open_recent(&mut self, ctx: &egui::Context, id: &str, facts: &GuardFacts) {
        let Some(r) = self.recents.get(id).cloned() else {
            return;
        };
        let other_sandbox = !r.surface_url.is_empty() && r.surface_url != self.surface_key();
        if r.host_project_id.is_some() && other_sandbox {
            self.reopen_elsewhere(ctx, &r);
            return;
        }
        match r.host_project_id.clone() {
            Some(hid) if !self.recents.is_missing(id) => {
                self.entry_open_error = None;
                self.pending_open_origin = Some(OpenOrigin {
                    project_id: Some(hid.clone()),
                    project_name: Some(r.name.clone()),
                    recent_id: Some(id.to_string()),
                });
                self.dispatch(
                    ctx,
                    Event::OpenProjectWithName {
                        id: hid,
                        name: r.name,
                    },
                    facts,
                )
            }
            Some(_) => {
                self.entry_ui.expanded = Some(id.to_string());
                if self.state.is_workspace() {
                    activity::warn(ctx, format!("{} is no longer in the sandbox.", r.name));
                }
            }
            None => match r.locator.clone() {
                entry::recents::Locator::Local { path } => {
                    self.open_project_sheet(ctx, Some(PathBuf::from(path)));
                }
                _ => self.reopen_elsewhere(ctx, &r),
            },
        }
    }

    /// A recent entry this sandbox cannot open by id: clone it again, or reconnect over SSH.
    fn reopen_elsewhere(&mut self, ctx: &egui::Context, r: &entry::recents::RecentProject) {
        use entry::recents::Locator;
        match &r.locator {
            Locator::Git { url, branch } => {
                self.open_clone_sheet(&entry::recents::strip_userinfo(url), branch.as_deref())
            }
            Locator::Github {
                owner,
                repo,
                branch,
            } => self.open_clone_sheet(
                &format!("https://github.com/{owner}/{repo}"),
                branch.as_deref(),
            ),
            Locator::Ssh {
                user, host, port, ..
            } => {
                let id = entry::flows::ssh::profile_id(user, host, *port);
                let known = self.recents.ssh_profiles().iter().any(|p| p.id == id);
                self.open_ssh_sheet(ctx, known.then_some(id.as_str()));
            }
            Locator::Local { .. } | Locator::Sandbox { .. } => {
                activity::warn(
                    ctx,
                    format!(
                        "{} belongs to another sandbox. Connect to it first.",
                        r.name
                    ),
                );
            }
        }
    }

    fn remove_recent(&mut self, id: &str) {
        if let Some(name) = self.recents.remove(id) {
            self.save_recents();
            let msg = format!("Removed {name} from Recent projects.");
            self.undo_toast = Some(msg.clone());
            self.toast = Some((msg, Instant::now()));
        }
    }

    fn clear_recents(&mut self) {
        if self.recents.is_empty() {
            return;
        }
        self.recents.clear();
        self.save_recents();
        let msg = "Cleared Recent projects.".to_string();
        self.undo_toast = Some(msg.clone());
        self.toast = Some((msg, Instant::now()));
    }

    fn menu_gates(&self, snap: &StatusSnapshot) -> menu::MenuGates {
        menu::MenuGates {
            workspace: self.state.is_workspace(),
            host_reachable: host_view(snap).reachable,
            idle: self.state.overlay == Overlay::None && !self.state.closing(),
            has_recents: !self.recents.is_empty(),
        }
    }

    /// The palette's commands, built when it opens: menu commands (enabled ones), recent
    /// projects, pages, panes and Facts items. Also returns the project root the palette
    /// lists files from (off the UI thread).
    fn palette_entries(
        &mut self,
        snap: &StatusSnapshot,
    ) -> (
        Vec<command_palette::PaletteEntry>,
        Option<std::path::PathBuf>,
    ) {
        use command_palette::{PaletteCommand as C, PaletteEntry as E};
        let mut cmds = Vec::new();
        for row in menu::rows(&self.menu_gates(snap)) {
            if !row.enabled {
                continue;
            }
            let action = match row.item {
                menu::MenuItem::NewProject => menu::AppMenuAction::NewProject,
                menu::MenuItem::OpenProject => menu::AppMenuAction::OpenProject,
                menu::MenuItem::CloseProject => menu::AppMenuAction::CloseProject,
                menu::MenuItem::Settings => menu::AppMenuAction::OpenSettings,
                menu::MenuItem::KeyboardShortcuts => menu::AppMenuAction::ShowShortcuts,
                menu::MenuItem::Exit => menu::AppMenuAction::Exit,
                // Listed one by one below.
                menu::MenuItem::OpenRecent => continue,
            };
            cmds.push(E::command(
                row.label.trim_end_matches("..."),
                row.shortcut,
                C::Menu(action),
            ));
        }
        if self.menu_gates(snap).idle {
            for r in self.recents.menu_entries() {
                cmds.push(E::command(
                    &format!("Open Recent: {}", r.name),
                    "",
                    C::Menu(menu::AppMenuAction::OpenRecent(r.id.clone())),
                ));
            }
        }
        let mut root = None;
        if let Some(ws) = self.workspace.as_mut() {
            // Sidebar order, with the Ctrl+1..5 chords that open them.
            const CHORDS: [&str; 5] = ["Ctrl+1", "Ctrl+2", "Ctrl+3", "Ctrl+4", "Ctrl+5"];
            for (i, (nav, label)) in icons::NAV.iter().enumerate() {
                let chord = CHORDS.get(i).copied().unwrap_or("");
                cmds.push(E::command(&format!("Go to {label}"), chord, C::Go(*nav)));
            }
            cmds.push(E::command(
                "Toggle Review pane",
                "Ctrl+Alt+B",
                C::ToggleReview,
            ));
            cmds.push(E::command("Toggle sidebar", "Ctrl+B", C::ToggleSidebar));
            for item in &ws.facts_view.index.items {
                let title = if item.title.is_empty() {
                    &item.slug
                } else {
                    &item.title
                };
                cmds.push(E::command_with_detail(
                    &format!("Fact: {title}"),
                    item.kind.label(),
                    "",
                    C::OpenFact(item.id.clone()),
                ));
            }
            root = ws.chat_view.stream.workspace_root.clone();
        }
        (cmds, root)
    }

    fn run_palette_command(
        &mut self,
        ctx: &egui::Context,
        cmd: command_palette::PaletteCommand,
        facts: &GuardFacts,
    ) {
        use command_palette::PaletteCommand as C;
        match cmd {
            C::Menu(action) => self.run_menu_action(ctx, action, facts),
            C::ToggleReview => toggle_review_pane(&mut self.review_view),
            C::ToggleSidebar => {
                let collapsed = review::should_collapse_nav(
                    self.nav_collapsed,
                    ctx.screen_rect().width(),
                    self.review_view.dock.mode,
                );
                self.nav_collapsed = Some(!collapsed);
            }
            C::Go(nav) => {
                if let Some(ws) = self.workspace.as_mut() {
                    ws.go_to(nav);
                }
            }
            C::OpenFact(id) => {
                if let Some(ws) = self.workspace.as_mut() {
                    ws.go_to(NavId::Facts);
                    ws.facts_view.selected = Some(facts::FactsSelection::Item(id));
                    ws.facts_view.scroll_to_selected = true;
                }
            }
            C::OpenFile(path) => {
                if let Some(ws) = self.workspace.as_mut() {
                    ws.go_to(NavId::Agents);
                    ws.chat_view.active_popup = Some(chat::popups::ChatPopup::open_file(
                        ws.chat_view.stream.workspace_root.as_deref(),
                        path,
                        None,
                    ));
                }
            }
        }
    }

    fn toggle_settings(&mut self) {
        if self.settings_modal.open {
            self.settings_modal.close(&mut self.settings);
        } else {
            self.settings_modal
                .open_preserving_category(&self.settings.get());
        }
    }

    /// Settings opened on (or switched to) the Shortcuts page.
    fn show_shortcuts(&mut self) {
        self.settings_modal.open_to(
            settings_modal::SettingsCategory::Shortcuts,
            &self.settings.get(),
        );
    }

    fn run_menu_action(
        &mut self,
        ctx: &egui::Context,
        action: menu::AppMenuAction,
        facts: &GuardFacts,
    ) {
        match action {
            menu::AppMenuAction::NewProject => self.open_new_project_sheet(),
            menu::AppMenuAction::CloseProject => self.dispatch(ctx, Event::CloseProject, facts),
            menu::AppMenuAction::OpenProject => self.open_project_sheet(ctx, None),
            menu::AppMenuAction::OpenRecent(id) => self.open_recent(ctx, &id, facts),
            menu::AppMenuAction::ClearRecents => self.clear_recents(),
            menu::AppMenuAction::OpenSettings => {
                if !self.settings_modal.open {
                    self.toggle_settings();
                }
            }
            menu::AppMenuAction::ShowShortcuts => self.show_shortcuts(),
            menu::AppMenuAction::Exit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
        }
    }

    fn update_entry(&mut self, ctx: &egui::Context, snap: &StatusSnapshot, facts: &GuardFacts) {
        let tokens = self.tokens;
        let t = &tokens;
        self.maybe_check_missing(ctx);
        let readiness = readiness::classify(snap, &self.ir_snapshot());
        let banner = self.state.banner();
        let requested_open = self.state.intent().open.clone();
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .ok();
        let host_version = snap
            .host
            .as_ref()
            .map(|h| h.version.as_str())
            .filter(|v| !v.is_empty())
            .unwrap_or("-");
        let footer = format!(
            "Petard {} ({}) - surface {} - host {host_version}",
            env!("CARGO_PKG_VERSION"),
            env!("PETARD_GIT_SHA"),
            endpoints::current().surface_base(),
        );
        let model = entry::EntryModel {
            readiness: &readiness,
            banner: banner.as_ref(),
            opening: self.state.open_progress(),
            open_error: self.entry_open_error.as_ref(),
            requested_open: requested_open.as_deref(),
            recents: &self.recents,
            now_unix: entry::recents::now_unix(),
            home: home.as_deref(),
            footer: &footer,
        };
        let mut actions = Vec::new();
        let entry_ui = &mut self.entry_ui;
        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(Color32::TRANSPARENT))
            .show(ctx, |ui| {
                actions = entry::show(ui, t, &model, entry_ui);
            });
        for action in actions {
            self.run_entry_action(ctx, action, facts);
        }
    }

    fn run_entry_action(
        &mut self,
        ctx: &egui::Context,
        action: entry::EntryAction,
        facts: &GuardFacts,
    ) {
        use entry::EntryAction as A;
        match action {
            A::OpenActive => {
                self.entry_open_error = None;
                let active = self.state.host.project.clone();
                self.pending_open_origin = active.map(|p| OpenOrigin {
                    project_id: Some(p.id),
                    project_name: Some(p.name),
                    recent_id: None,
                });
                self.dispatch(ctx, Event::OpenActive, facts);
            }
            A::NewProject => self.open_new_project_sheet(),
            A::OpenProject => self.open_project_sheet(ctx, None),
            A::CloneRepo => {
                if !matches!(self.flow, Some(entry::flows::Flow::Clone(_))) {
                    self.open_clone_sheet("", None);
                }
            }
            A::ConnectSsh => self.open_ssh_sheet(ctx, None),
            A::ConnectGithub => self.open_github_sheet(ctx),
            A::LocateBrowse(id) => self.spawn_picker(ctx, Some(id)),
            A::OpenRecent(id) => self.open_recent(ctx, &id, facts),
            A::RetryOpen => {
                if let Some(err) = self.entry_open_error.take() {
                    if let Some(recent_id) = err.recent_id {
                        self.open_recent(ctx, &recent_id, facts);
                    } else if let Some(project_id) = err.project_id {
                        let name = err.project_name.clone();
                        self.pending_open_origin = Some(OpenOrigin {
                            project_id: Some(project_id.clone()),
                            project_name: name.clone(),
                            recent_id: None,
                        });
                        let ev = match name {
                            Some(n) if !n.is_empty() => Event::OpenProjectWithName {
                                id: project_id,
                                name: n,
                            },
                            _ => Event::OpenProject(project_id),
                        };
                        self.dispatch(ctx, ev, facts);
                    }
                }
            }
            A::DismissOpenError => {
                self.entry_open_error = None;
            }
            A::SetPinned(id, pinned) => match self.recents.set_pinned(&id, pinned) {
                Ok(()) => self.save_recents(),
                Err(e) => activity::error(ctx, e),
            },
            A::Remove(id) => self.remove_recent(&id),
            A::Copy(text) => ctx.copy_text(text),
            A::ShowInExplorer(path) => {
                #[cfg(windows)]
                let _ = std::process::Command::new("explorer")
                    .arg(format!("/select,{path}"))
                    .spawn();
                // Finder (`open -R`) or the file manager (`xdg-open`) elsewhere (#790).
                #[cfg(not(windows))]
                if let Err(e) = chat::popups::show_in_folder(Path::new(&path)) {
                    activity::error(&self.ui_ctx, format!("Could not show the folder: {e}"));
                }
            }
            A::Locate { id, path } => {
                if self.recents.set_local_path(&id, &path) {
                    if !Path::new(&path).exists() {
                        self.recents.mark_missing(&id);
                    }
                    self.save_recents();
                }
            }
        }
    }

    fn show_guard_dialog(&mut self, ctx: &egui::Context, facts: &GuardFacts) {
        let Some(session) = self.state.guard_session().cloned() else {
            return;
        };
        let name = self
            .state
            .workspace_project()
            .map(|p| p.display_name().to_string());
        let action = close_guard::show_dialog(ctx, &self.tokens, &session, name.as_deref());
        if let Some(s) = self.state.guard_session_mut() {
            s.focus_cancel = false;
        }
        let event = match action {
            Some(close_guard::DialogAction::Choose(c)) => Event::GuardChoose(c),
            Some(close_guard::DialogAction::Confirm) => Event::GuardConfirm,
            Some(close_guard::DialogAction::Cancel) => Event::GuardCancel,
            Some(close_guard::DialogAction::ForceProceed) => Event::ForceProceed,
            None => return,
        };
        self.dispatch(ctx, event, facts);
    }

    #[allow(clippy::too_many_arguments)]
    fn update_workspace(
        &mut self,
        ctx: &egui::Context,
        ws: &mut WorkspaceUi,
        snap: &StatusSnapshot,
        bus: &BusState,
        chat: &ChatState,
        ir_feed: &IrFeedState,
        facts: &GuardFacts,
    ) {
        let tokens = self.tokens;
        let t = &tokens;

        if let Some(banner) = self.state.banner() {
            match workspace_ui::show_drift_banner(ctx, t, &banner) {
                Some(workspace_ui::DriftAction::Follow) => {
                    self.dispatch(ctx, Event::OpenActive, facts);
                    return;
                }
                Some(workspace_ui::DriftAction::BackToStart) => {
                    self.dispatch(ctx, Event::BackToStart, facts);
                    return;
                }
                None => {}
            }
        }

        let shortcut_effect = transport::handle_shortcuts(
            ctx,
            &mut ws.transport_ui,
            &self.run_store,
            &self.review_dirty,
        );
        let focus_chord = !shortcuts::is_modal_open(ctx) && handle_focus_composer_shortcut(ctx);
        if shortcut_effect == TransportUiEffect::FocusComposer || focus_chord {
            ws.go_to(NavId::Agents);
            ws.focus_chat_composer = true;
        }

        let index_status = self.index_status.lock().ok().and_then(|g| g.clone());
        ws.transport_ui.agents_page = ws.nav == NavId::Agents;
        let bar_ctx = BottomBarContext {
            latest_snapshot: extract_latest_snapshot(&self.review_feed),
            live_target_labels: extract_live_target_labels(ir_feed),
            index_status,
        };
        let (bar_effect, _bar_report) = transport::show_bottom_bar(
            ctx,
            t,
            &mut ws.transport_ui,
            &self.run_store,
            &self.review_dirty,
            &bar_ctx,
        );
        // A file picked from the bottom-bar activity history reopens on the Agents page.
        if activity::has_pending_reopen(ctx) {
            ws.go_to(NavId::Agents);
        }
        if let Some(path) = activity::take_reveal(ctx) {
            if let Err(e) = chat::popups::reveal_project_file(
                ws.chat_view.stream.workspace_root.as_deref(),
                &path,
            ) {
                activity::post(
                    ctx,
                    activity::Activity::new(activity::ActivityKind::Warn, e),
                );
            }
        }
        match bar_effect {
            TransportUiEffect::FocusComposer => {
                ws.go_to(NavId::Agents);
                ws.focus_chat_composer = true;
            }
            TransportUiEffect::InspectPendingWrite => {
                ws.memory_view
                    .queue_deep_link(pending_write_link(&self.run_store));
                ws.go_to(NavId::Memory);
            }
            TransportUiEffect::None => {}
        }

        let collapsed = review::should_collapse_nav(
            self.nav_collapsed,
            ctx.screen_rect().width(),
            self.review_view.dock.mode,
        );
        let nav_width = if collapsed {
            NAV_WIDTH_COLLAPSED
        } else {
            NAV_WIDTH_EXPANDED
        };
        let _nav_resp = egui::SidePanel::left("nav")
            .exact_width(nav_width)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                Frame::NONE
                    .fill(Color32::TRANSPARENT)
                    .inner_margin(egui::Margin {
                        left: 10,
                        right: 4,
                        top: 6,
                        bottom: 6,
                    }),
            )
            .show(ctx, |ui| {
                if let Some(page) = draw_nav(ui, t, ws.nav, collapsed) {
                    ws.go_to(page);
                }
            });

        let live_target_attached = ir_feed
            .graph
            .as_ref()
            .and_then(|g| g.active_process_id.as_ref())
            .is_some();

        // Compact session is enabled only when a summarize would do something.
        if let Ok(c) = self.chat.lock() {
            let blocked = if c.compacting {
                Some("Summarizing the conversation")
            } else if c.turn_busy() {
                Some("Available once the turn ends")
            } else if !c.has_conversation() {
                Some("Nothing to compact yet")
            } else {
                None
            };
            if let Some(err) = self
                .review_view
                .context
                .set_compact(blocked, c.compaction_error.clone())
            {
                activity::error(ctx, err);
            }
        }

        if let Ok(snap) = self.status.lock() {
            // The near-limit dot follows the live request size, whether or not the tab shows.
            self.review_view
                .context
                .set_live(snap.host.as_ref().map(|h| {
                    (
                        u64::from(h.context_used_tokens),
                        h.auto_summarize.limit_tokens.map(u64::from),
                    )
                }));
            let project = snap.host.as_ref().and_then(|host| host.project.as_ref());
            let pin = snap
                .host
                .as_ref()
                .and_then(|host| host.publish_pin.as_ref())
                .filter(|pin| review::pr::parse_owner_repo(&pin.repo).is_some());
            // The project record is agent-writable: it is shown only to be compared with
            // the pin, never as the destination (#965).
            self.review_view.record_repo = project
                .and_then(|project| project.source.as_deref())
                .and_then(review::pr::github_repo)
                .unwrap_or_default();
            self.review_view.github_backed =
                pin.is_some() || !self.review_view.record_repo.is_empty();
            if !self.review_view.commit_open && !self.review_view.pr_open {
                // The sheet shows (and the signed request names) the pinned repository as
                // it was when the sheet opened; a later poll does not change it (#947).
                self.review_view.github_repo = pin.map(|pin| pin.repo.clone()).unwrap_or_default();
                // The base branch starts from the pin, never from the record (#965).
                self.review_view.default_base_branch = pin
                    .and_then(|pin| pin.base_branch.clone())
                    .filter(|branch| !branch.trim().is_empty())
                    .unwrap_or_else(|| "main".to_string());
            } else if self.review_view.pr_repo.is_empty() {
                // The person just pinned from the open sheet: show the pin they made.
                if let Some(pin) = pin {
                    self.review_view.github_repo = pin.repo.clone();
                    self.review_view.pr_repo = pin.repo.clone();
                }
            }
        }
        let context_visible = self.review_view.dock.is_open()
            && self.review_view.dock.active == dock::DockTab::Context;
        self.review_view.context.poll(ctx, context_visible);
        let terminal_visible = self.review_view.dock.is_open()
            && self.review_view.dock.active == dock::DockTab::Terminal;
        // The Terminal tab follows the host's project; the app keeps each project's policy.
        let host_project = self
            .status
            .lock()
            .ok()
            .and_then(|s| s.host.as_ref()?.project.as_ref().map(|p| p.id.clone()))
            .filter(|id| !id.is_empty());
        let stored = host_project.as_ref().and_then(|id| {
            self.settings
                .get()
                .projects
                .terminal_policies
                .get(id)
                .cloned()
        });
        self.review_view
            .terminal
            .set_project(host_project.as_deref(), stored);
        self.review_view.terminal.poll(ctx, terminal_visible);
        if let Some((id, policy)) = self.review_view.terminal.take_saved_policy() {
            self.settings.update(|s| {
                if policy == settings::TerminalPolicy::default() {
                    s.projects.terminal_policies.remove(&id);
                } else {
                    s.projects.terminal_policies.insert(id, policy);
                }
            });
        }
        let review_actions = review::show_review_panel(
            ctx,
            t,
            nav_width,
            live_target_attached,
            &mut self.review_view,
            &self.review_feed,
        );
        if !review_actions.is_empty() {
            for act in review_actions {
                match act {
                    ReviewAction::Context(context_tab::ContextAction::Compact) => {
                        chat::client::summarize_chat(
                            Arc::clone(&self.chat),
                            CONTEXT_COMPACT_KEEP_TURNS,
                        );
                        self.review_view.context.refresh_soon();
                    }
                    ReviewAction::Context(context_tab::ContextAction::SetAutoSummarize {
                        enabled,
                        percent,
                    }) => {
                        // Saved locally and posted to the host, like the other model settings.
                        self.settings.update(|s| {
                            s.model.auto_summarize = enabled;
                            s.model.auto_summarize_percent = percent;
                            s.model.auto_set = true;
                        });
                        settings_modal::spawn_auto_summarize_post(
                            self.settings.get().model,
                            ctx.clone(),
                        );
                        self.review_view.context.refresh_soon();
                    }
                    ReviewAction::Context(context_tab::ContextAction::OpenFact(id)) => {
                        ws.go_to(NavId::Facts);
                        ws.facts_view.selected = Some(facts::FactsSelection::Item(id));
                        ws.facts_view.scroll_to_selected = true;
                    }
                    ReviewAction::Context(context_tab::ContextAction::OpenTool(name)) => {
                        ws.go_to(NavId::Facts);
                        // Facts ids tools by provider (`tool:builtin:workspace_read`); the
                        // request knows only the function name.
                        if let Some(tool) =
                            ws.facts_view.index.tools.iter().find(|x| x.name == name)
                        {
                            ws.facts_view.selected =
                                Some(facts::FactsSelection::Tool(tool.id.clone()));
                            ws.facts_view.scroll_to_selected = true;
                        }
                    }
                    ReviewAction::JumpToIrNode(id) => {
                        ws.go_to(NavId::IrGraph);
                        ir_graph::reveal_node(&mut ws.ir_view, &id);
                    }
                    ReviewAction::JumpToConsoleOp { op_id, tool } => {
                        ws.go_to(NavId::Console);
                        ws.console_flash = Some(console::ConsoleFlash::new(op_id, tool));
                    }
                    ReviewAction::JumpToMemoryOp {
                        op_id,
                        tool,
                        summary,
                    } => {
                        ws.memory_view.queue_deep_link(MemoryDeepLink::Op {
                            op_id,
                            tool,
                            summary,
                        });
                        ws.go_to(NavId::Memory);
                    }
                    // Change Story row menu (#276): open and attach go to the Agents page,
                    // where the file viewer and the composer live.
                    ReviewAction::OpenFile { path, line } => {
                        ws.chat_view.active_popup = Some(chat::popups::ChatPopup::open_file(
                            ws.chat_view.stream.workspace_root.as_deref(),
                            path,
                            line.map(|l| l as usize),
                        ));
                        ws.go_to(NavId::Agents);
                    }
                    ReviewAction::RevealFile(path) => {
                        if let Err(e) = chat::popups::reveal_project_file(
                            ws.chat_view.stream.workspace_root.as_deref(),
                            &path,
                        ) {
                            activity::post(
                                ctx,
                                activity::Activity::new(activity::ActivityKind::Warn, e),
                            );
                        }
                    }
                    ReviewAction::AttachLinesToChat {
                        path,
                        first,
                        last,
                        excerpt,
                    } => {
                        ws.chat_view
                            .composer
                            .chips
                            .push(chat::chips::ContextChip::from_selection(
                                &path,
                                first as usize,
                                last as usize,
                                excerpt,
                            ));
                        activity::post(
                            ctx,
                            activity::Activity::new(
                                activity::ActivityKind::Done,
                                format!("Attached {path} :{first}–{last} to Chat"),
                            ),
                        );
                    }
                    ReviewAction::AskAgent(text) => {
                        chat::apply_ask_agent(&mut ws.chat_draft, &text);
                        ws.go_to(NavId::Agents);
                        ws.focus_chat_composer = true;
                    }
                    ReviewAction::AttachFileToChat(path) => {
                        let label = path.rsplit('/').next().unwrap_or(&path).to_string();
                        if let Some(chip) = chat::chips::ContextChip::from_mention_pick(
                            &label,
                            &format!("[file {path}]"),
                        ) {
                            ws.chat_view.composer.chips.push(chip);
                            activity::post(
                                ctx,
                                activity::Activity::new(
                                    activity::ActivityKind::Done,
                                    format!("Attached {label} to Chat"),
                                ),
                            );
                        }
                    }
                    ReviewAction::ShowFullChangeSet(rev) => {
                        if let Ok(mut g) = self.review_feed.lock() {
                            review::feed::show_full_change_set(&mut g, rev);
                        }
                    }
                    other => {
                        self.review_view
                            .dispatch_http_action(other, &self.review_dirty);
                    }
                }
            }
        }

        if ws.nav == NavId::Memory {
            let review_drawer_open = review::layout::is_drawer_mode(
                ctx.screen_rect().width(),
                self.review_view.dock.mode,
            );
            memory::handle_memory_shortcuts_gated(
                ctx,
                &mut ws.memory_view,
                memory::ShortcutGates {
                    review_drawer_open,
                    review_pane_hovered: self.review_view.dock.pane_hovered,
                },
            );
        }

        let mut memory_actions: Vec<MemoryAction> = Vec::new();
        let mut ir_action: Option<ir_graph::IrAction> = None;
        let mut console_action: Option<console::ConsoleAction> = None;
        let mut chat_actions: Vec<chat::ChatAction> = Vec::new();
        let mut facts_actions: Vec<facts::FactsAction> = Vec::new();

        let screen_w = ctx.screen_rect().width();
        let review_drawer_mode =
            review::layout::is_drawer_mode(screen_w, self.review_view.dock.mode);
        let right_margin = if review_drawer_mode {
            shell::outer_right_bezel(screen_w) as i8
        } else {
            0
        };

        egui::CentralPanel::default()
            .frame(
                Frame::NONE
                    .fill(Color32::TRANSPARENT)
                    .inner_margin(egui::Margin {
                        left: shell::SHELL_GUTTER_X as i8,
                        right: right_margin,
                        top: shell::SHELL_OUTER_Y as i8,
                        bottom: shell::SHELL_OUTER_Y as i8,
                    }),
            )
            .show(ctx, |ui| {
                if ws.nav == NavId::Memory {
                    // Memory renders its own borderless multi-island layout directly over the
                    // transparent CentralPanel so the unified silk backdrop flows through its
                    // internal 6 pt / 8 pt gutters.
                    let review_snap = self
                        .review_feed
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    let run_snap = self.run_store.lock().map(|g| g.clone()).unwrap_or_default();
                    let mut mem_model = memory::feed::MemoryModel::from_sources(
                        ir_feed,
                        bus,
                        &review_snap,
                        &run_snap,
                        snap,
                    );
                    ws.memory_live.drain_ws_inbox();
                    let agent_pid = mem_model.active_pid.clone();
                    let chosen = ws.memory_view.chosen_target.clone();
                    let probe = memory::feed::LiveView::capture(
                        &ws.memory_live,
                        chosen.as_deref(),
                        agent_pid.as_deref(),
                    );
                    ws.memory_live.tick(probe.target_id());
                    mem_model.apply_live(memory::feed::LiveView::capture(
                        &ws.memory_live,
                        chosen.as_deref(),
                        agent_pid.as_deref(),
                    ));
                    let code_font = self.settings.get().display.code_font_size;
                    let (acts, _) = memory::draw_memory_panel_live(
                        ui,
                        t,
                        &mem_model,
                        &mut ws.memory_view,
                        code_font,
                        Some(&ws.memory_live),
                    );
                    memory_actions = acts;
                    if ws.memory_live.take_review_refresh() {
                        self.review_dirty
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    return;
                }
                if ws.nav == NavId::Facts {
                    let (acts, _) = facts::draw_facts_panel_live(
                        ui,
                        t,
                        &mut ws.facts_view,
                        Some(&ws.facts_live),
                    );
                    facts_actions = acts;
                    return;
                }
                // Agents paints its own page island (see chat::draw_agents_page).
                let (page_frame, inner_margin) = if ws.nav == NavId::Agents {
                    (Frame::NONE, egui::Margin::ZERO)
                } else {
                    let m = egui::Margin::same(12);
                    (shell::island_frame(t, m), m)
                };
                let avail = ui.available_size();
                let inner_w = (avail.x - inner_margin.sum().x).max(1.0);
                let inner_h = (avail.y - inner_margin.sum().y).max(1.0);
                page_frame.show(ui, |ui| {
                    ui.set_min_size(Vec2::new(inner_w, inner_h));
                    ui.set_max_width(inner_w);
                    match ws.nav {
                        NavId::Agents => {
                            let run_view = self
                                .run_store
                                .lock()
                                .map(|g| g.view.clone())
                                .unwrap_or_default();
                            let matrix = transport::compute_control_matrix(&run_view);
                            let run = match &run_view {
                                transport::HostRunView::Live(r) => Some(r.as_ref()),
                                _ => None,
                            };
                            let host = snap.host.as_ref();
                            let mut controls = composer_controls(host);
                            if let Some(pending_cw) = ws.chat_view.pending_context_window {
                                let max_cw = controls.effective_context_max();
                                let clamped = if max_cw > 0 {
                                    pending_cw.min(max_cw)
                                } else {
                                    pending_cw
                                };
                                if controls.context_window == clamped {
                                    ws.chat_view.pending_context_window = None;
                                } else {
                                    controls.context_window = clamped;
                                }
                            }
                            let page = chat::ChatPage {
                                chat,
                                run,
                                mode_enabled: matrix.mode_dropdown.enabled,
                                mode_tooltip: matrix.mode_dropdown.tooltip.clone(),
                                stop_enabled: matrix.stop.enabled,
                                model_label: chat_model_label(host, chat),
                                model_tooltip: chat_model_tooltip(host, chat),
                                controls,
                                target_label: extract_live_target_labels(ir_feed)
                                    .into_iter()
                                    .next(),
                                mentions: if ws.chat_draft.contains('@') {
                                    build_chat_mentions(
                                        ir_feed,
                                        &ws.memory_live,
                                        ws.memory_view.chosen_target.as_deref(),
                                        &self.review_feed,
                                    )
                                } else {
                                    Vec::new()
                                },
                            };
                            let host_project_path = host
                                .and_then(|h| h.project.as_ref())
                                .filter(|hp| hp.id == ws.project.id)
                                .map(|hp| hp.workspace_path.as_str());
                            let project_root = resolve_project_workspace_root(
                                self.workspace_root.as_deref(),
                                host_project_path,
                                &ws.project.id,
                            );
                            ws.chat_view.stream.sync_workspace_root(project_root);
                            ws.chat_view.stream.sync_waiting_model(
                                run.and_then(|r| r.substate)
                                    == Some(transport::RunSubstate::WaitingModel),
                            );
                            ws.chat_view.stream.sync_live_run(run);
                            let focus_now = std::mem::take(&mut ws.focus_chat_composer);
                            chat_actions = chat::draw_agents_page(
                                ui,
                                t,
                                &page,
                                &mut ws.chat_view,
                                &mut ws.chat_draft,
                                &self.chat,
                                focus_now,
                            );
                            if let Some(reuse_text) = ws.chat_view.stream.take_pending_reuse() {
                                ws.chat_draft = reuse_text;
                                ws.focus_chat_composer = true;
                            }
                            for link in ws.chat_view.stream.take_pending_links() {
                                match link {
                                    chat::stream::StreamDeepLink::MemoryAddr { raw, addr } => {
                                        ws.memory_view.queue_deep_link(MemoryDeepLink::Address {
                                            addr: Some(addr),
                                            label: raw,
                                            ir_node_id: String::new(),
                                        });
                                        ws.go_to(NavId::Memory);
                                    }
                                    chat::stream::StreamDeepLink::ConsoleOp { op_id, tool } => {
                                        ws.console_flash =
                                            Some(console::ConsoleFlash::new(op_id, tool));
                                        ws.go_to(NavId::Console);
                                    }
                                    chat::stream::StreamDeepLink::ReviewRev(_rev) => {
                                        if self.review_view.dock.mode == ReviewMode::Collapsed {
                                            self.review_view.reopen_from_collapsed();
                                        }
                                    }
                                    chat::stream::StreamDeepLink::FilePath { path, line } => {
                                        ws.chat_view.active_popup =
                                            Some(chat::popups::ChatPopup::open_file(
                                                ws.chat_view.stream.workspace_root.as_deref(),
                                                path,
                                                line,
                                            ));
                                    }
                                }
                            }
                        }
                        NavId::IrGraph => {
                            let cites = self
                                .review_feed
                                .lock()
                                .ok()
                                .and_then(|g| g.projection.as_ref().map(review_ir_cites));
                            ws.ir_view.set_review_cites(cites);
                            ir_action = ir_graph::draw_ir_panel(
                                ui,
                                t,
                                "SEMANTIC IR GRAPH",
                                ir_feed,
                                &mut ws.ir_view,
                            );
                        }
                        NavId::Memory => {}
                        NavId::Console => {
                            console_action = console::draw_console(
                                ui,
                                t,
                                bus,
                                &mut ws.console_flash,
                                &mut ws.console_view,
                            );
                        }
                        other => draw_nav_stub(ui, t, other),
                    }
                });
            });

        match ir_action {
            Some(ir_graph::IrAction::InspectInMemory(link)) => {
                ws.memory_view.queue_deep_link(link);
                ws.go_to(NavId::Memory);
            }
            Some(ir_graph::IrAction::MentionInChat { node_id, label }) => {
                if let Some(chip) =
                    chat::chips::ContextChip::from_mention_pick(&label, &format!("[ir {node_id}]"))
                {
                    ws.chat_view.composer.chips.push(chip);
                }
                ws.go_to(NavId::Agents);
                ws.focus_chat_composer = true;
            }
            Some(ir_graph::IrAction::RevealInReview { revision, node_id }) => {
                self.review_view.focus_evidence(revision, Some(node_id));
            }
            None => {}
        }
        match console_action {
            Some(console::ConsoleAction::AskAgent(text)) => {
                chat::apply_ask_agent_with_chips(
                    &mut ws.chat_draft,
                    &mut ws.chat_view.composer.chips,
                    &text,
                );
                ws.go_to(NavId::Agents);
                ws.focus_chat_composer = true;
            }
            Some(console::ConsoleAction::InspectMemoryOp {
                op_id,
                tool,
                summary,
            }) => {
                ws.memory_view.queue_deep_link(MemoryDeepLink::Op {
                    op_id,
                    tool,
                    summary,
                });
                ws.go_to(NavId::Memory);
            }
            None => {}
        }
        for act in chat_actions {
            match act {
                chat::ChatAction::Stop => {
                    if !transport::request_stop(
                        ctx,
                        &mut ws.transport_ui,
                        &self.run_store,
                        &self.review_dirty,
                    ) {
                        activity::warn(ctx, "Stop is not available in the current run state");
                    }
                }
                chat::ChatAction::SetMode(mode) => {
                    transport::dispatch_mode_async(Arc::clone(&self.run_store), mode, ctx.clone());
                }
                chat::ChatAction::OpenRunSettings => {
                    let cur = self.settings.get();
                    self.settings_modal.open_to(SettingsCategory::Run, &cur);
                }
                chat::ChatAction::SetModel(choice) => {
                    ws.chat_view.pending_context_window = None;
                    let scope = if choice.this_turn { "turn" } else { "session" };
                    dispatch_model_patch(
                        ctx.clone(),
                        serde_json::json!({ "scope": scope, "model": choice.value }),
                    );
                }
                chat::ChatAction::SetEffort(choice) => {
                    let scope = if choice.this_turn { "turn" } else { "session" };
                    dispatch_model_patch(
                        ctx.clone(),
                        serde_json::json!({ "scope": scope, "reasoning_effort": choice.value }),
                    );
                }
                chat::ChatAction::SetContextWindow(tokens) => {
                    ws.chat_view.pending_context_window = Some(tokens);
                    dispatch_model_patch(
                        ctx.clone(),
                        serde_json::json!({
                            "scope": "session",
                            "context_window_tokens": tokens
                        }),
                    );
                }
                chat::ChatAction::SetPin(on) => {
                    dispatch_model_patch(ctx.clone(), serde_json::json!({ "pin": on }));
                }
                chat::ChatAction::SetFast(on) => {
                    dispatch_model_patch(ctx.clone(), serde_json::json!({ "fast": on }));
                }
                chat::ChatAction::OpenMemory => ws.go_to(NavId::Memory),
                chat::ChatAction::ApproveGate => {
                    if !transport::approve_gate_once(ctx, &mut ws.transport_ui, &self.run_store) {
                        activity::warn(
                            ctx,
                            "Approve already sent for this pause, or Step is unavailable",
                        );
                    }
                }
                chat::ChatAction::DenyGate(note) => {
                    if !transport::deny_gate_once(ctx, &mut ws.transport_ui, &self.run_store, note)
                    {
                        activity::warn(
                            ctx,
                            "Nothing to deny: no call is held at a gate, or it was already answered",
                        );
                    }
                }
                chat::ChatAction::RejectGate => {
                    if !transport::request_stop(
                        ctx,
                        &mut ws.transport_ui,
                        &self.run_store,
                        &self.review_dirty,
                    ) {
                        activity::warn(ctx, "Stop is not available in the current run state");
                    }
                }
                chat::ChatAction::InspectGate => inspect_pending_write(ws, &self.run_store),
                chat::ChatAction::OpenDiff { rev, path } => {
                    let known = match (rev, self.review_feed.lock()) {
                        (Some(rev), Ok(mut feed)) => review::feed::show_revision(&mut feed, rev),
                        _ => true,
                    };
                    // A revision Review no longer holds: show Review as it is, with no
                    // focus left pending for a later revision of that number.
                    self.review_view.open_diff(rev, path.filter(|_| known));
                }
                chat::ChatAction::OpenConsole(op_id) => {
                    if let Some(id) = op_id {
                        ws.console_flash = Some(console::ConsoleFlash::new(id, String::new()));
                    }
                    ws.go_to(NavId::Console);
                }
                chat::ChatAction::QueueMemory { raw, addr } => {
                    ws.memory_view.queue_deep_link(MemoryDeepLink::Address {
                        addr: Some(addr),
                        label: raw.clone(),
                        ir_node_id: String::new(),
                    });
                    activity::post(
                        ctx,
                        activity::Activity::new(
                            activity::ActivityKind::Info,
                            format!("{raw} queued in Memory"),
                        ),
                    );
                }
                chat::ChatAction::QueueConsole(op_id) => {
                    activity::post(
                        ctx,
                        activity::Activity::new(
                            activity::ActivityKind::Info,
                            format!("{op_id} queued in Console"),
                        ),
                    );
                    ws.console_flash = Some(console::ConsoleFlash::queued(op_id, String::new()));
                }
                chat::ChatAction::OpenContext => {
                    self.review_view.dock.open_tab(dock::DockTab::Context);
                    self.review_view.context.refresh_soon();
                }
                chat::ChatAction::OpenSettings => {
                    let cur = self.settings.get();
                    self.settings_modal.open_to(SettingsCategory::Run, &cur);
                }
                chat::ChatAction::OpenTerminal => {
                    self.review_view.dock.open_tab(dock::DockTab::Terminal);
                }
                chat::ChatAction::Toast(msg) => {
                    activity::post(
                        ctx,
                        activity::Activity::new(activity::ActivityKind::Info, msg),
                    );
                }
            }
        }
        for act in memory_actions {
            match act {
                MemoryAction::RevealIrNode(id) => {
                    ws.go_to(NavId::IrGraph);
                    ir_graph::reveal_node(&mut ws.ir_view, &id);
                }
                MemoryAction::ShowInConsole { op_id, tool } => {
                    ws.go_to(NavId::Console);
                    ws.console_flash = Some(console::ConsoleFlash::new(op_id, tool));
                }
                MemoryAction::OpenAgents => {
                    ws.go_to(NavId::Agents);
                    ws.focus_chat_composer = true;
                }
                MemoryAction::OpenConnectionSettings => {
                    let cur = self.settings.get();
                    self.settings_modal
                        .open_to(SettingsCategory::Connection, &cur);
                }
                MemoryAction::FocusReview => {
                    if self.review_view.dock.mode == ReviewMode::Collapsed {
                        self.review_view.reopen_from_collapsed();
                    }
                }
                MemoryAction::Pause => {
                    if !transport::request_pause(
                        ctx,
                        &mut ws.transport_ui,
                        &self.run_store,
                        &self.review_dirty,
                    ) {
                        activity::warn(ctx, "Pause is not available in the current run state");
                    }
                }
                MemoryAction::ApproveGate => {
                    if !transport::approve_gate_once(ctx, &mut ws.transport_ui, &self.run_store) {
                        activity::warn(
                            ctx,
                            "Approve already sent for this pause, or Step is unavailable",
                        );
                    }
                }
                MemoryAction::StopRun => {
                    if !transport::request_stop(
                        ctx,
                        &mut ws.transport_ui,
                        &self.run_store,
                        &self.review_dirty,
                    ) {
                        activity::warn(ctx, "Stop is not available in the current run state");
                    }
                }
                MemoryAction::AskAgent(text) => {
                    chat::apply_ask_agent_with_chips(
                        &mut ws.chat_draft,
                        &mut ws.chat_view.composer.chips,
                        &text,
                    );
                    ws.go_to(NavId::Agents);
                    ws.focus_chat_composer = true;
                }
                MemoryAction::OpenReviewRev { revision, op_id } => {
                    self.review_view.focus_evidence(revision, op_id);
                }
            }
        }
        for act in facts_actions {
            match act {
                facts::FactsAction::InsertCommandInChat(cmd) => {
                    ws.chat_draft = cmd;
                    ws.go_to(NavId::Agents);
                    ws.focus_chat_composer = true;
                }
                facts::FactsAction::RevealPath(path) => {
                    if let Err(e) = chat::popups::reveal_project_file(
                        ws.chat_view.stream.workspace_root.as_deref(),
                        &path,
                    ) {
                        activity::post(
                            ctx,
                            activity::Activity::new(activity::ActivityKind::Warn, e),
                        );
                    }
                }
                facts::FactsAction::OpenConnectionSettings => {
                    let cur = self.settings.get();
                    self.settings_modal
                        .open_to(SettingsCategory::Connection, &cur);
                }
                facts::FactsAction::ShowToast(msg, is_err) => {
                    // Workspace results go to the bottom-bar activity feed, not a toast.
                    let kind = if is_err {
                        activity::ActivityKind::Error
                    } else {
                        activity::ActivityKind::Done
                    };
                    activity::post(ctx, activity::Activity::new(kind, msg));
                }
                _ => {}
            }
        }
    }
}

impl eframe::App for PetardApp {
    /// Ctrl+Tab leaves the raw input before egui sees it: egui's focus pass treats it as
    /// Tab and would move keyboard focus as well as the page (#287).
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        self.page_tab = take_page_tab(&mut raw_input.events);
        if self.palette.open {
            command_palette::take_tab(&mut raw_input.events);
        } else {
            ir_graph::take_tab(_ctx, &mut raw_input.events);
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        self.review_view.save_to_storage(storage);
        self.settings.flush();
    }

    fn on_exit(&mut self) {
        let _ = github_session::delete_github_session();
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        window_frame::enable_native_shadow(frame);
        self.backdrop.paint(ctx);
        // Keep console log lines live without busy-looping.
        if self
            .last_poll
            .map(|t| t.elapsed() > Duration::from_millis(400))
            .unwrap_or(true)
        {
            self.last_poll = Some(Instant::now());
            ctx.request_repaint_after(Duration::from_millis(400));
        }

        let snap = self.snapshot();
        let bus = self.bus_snapshot();
        let chat = self.chat_snapshot();
        let ir_feed = self.ir_snapshot();
        let now = Instant::now();
        let facts = self.guard_facts(&snap, &chat, &ir_feed);
        self.drive_state(ctx, &snap, &facts, now);
        self.poll_flow_workers(ctx);
        if !matches!(self.flow, Some(entry::flows::Flow::Clone(_))) {
            self.pending_clone_auth = None;
        }
        self.poll_tunnel(ctx);
        self.maybe_reopen_last(ctx, &facts);
        if let Some(f) = self.flow.as_mut().filter(|f| f.tracks_project_request()) {
            let was_busy = f.job().busy();
            f.job_mut()
                .sync(self.state.project_action_pending(), self.flow_entered);
            if was_busy && !f.job().busy() {
                if let entry::flows::Flow::Open(open_flow) = f {
                    open_flow.clear_opening();
                }
            }
            if f.job().phase == entry::sheet::JobPhase::Succeeded {
                self.flow = None;
                self.flow_entered = false;
            }
        }
        self.route_dropped_files(ctx);

        // Esc unwinds the open menu first, then the guard dialog, then the sheet, then Settings.
        self.app_menu.sync(ctx);
        if self.app_menu.open && (self.state.modal_overlay() || self.settings_modal.open) {
            self.app_menu.close(ctx);
        }
        let menu_rows = menu::rows(&self.menu_gates(&snap));
        let menu_recents = self.recents.menu_entries();
        let mut menu_action = menu::handle_keys(ctx, &mut self.app_menu, &menu_rows, &menu_recents);

        // The guard dialog owns Esc next, so nothing behind it reacts to the same press.
        if self.state.modal_overlay()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.dispatch(ctx, Event::GuardCancel, &facts);
        }

        let tokens = self.tokens;
        let t = &tokens;

        if !self.state.modal_overlay() && !self.app_menu.open {
            let busy = self.flow.as_ref().is_some_and(|f| {
                !f.on_escape() || (f.tracks_project_request() && self.state.is_opening())
            });
            match entry::sheet::escape_target(self.flow.is_some(), busy, self.settings_modal.open) {
                entry::sheet::EscTarget::Sheet => {
                    if entry::sheet::take_escape(ctx)
                        && !self.flow.as_mut().is_some_and(|f| f.cancel_row_edit())
                    {
                        self.flow = None;
                    }
                }
                entry::sheet::EscTarget::Hold => {
                    entry::sheet::take_escape(ctx);
                }
                entry::sheet::EscTarget::Page => {
                    if self.state.is_opening() {
                        // Do not abandon an in-flight sandbox open on plain Esc.
                        entry::sheet::take_escape(ctx);
                    } else if !self.state.is_workspace()
                        && self.entry_open_error.is_some()
                        && !ctx.wants_keyboard_input()
                        && entry::sheet::take_escape(ctx)
                    {
                        self.entry_open_error = None;
                    }
                }
                entry::sheet::EscTarget::Settings => {}
            }
        }

        // Highest-priority modal shortcuts: Ctrl+, (works even in TextEdit) and Esc (consumed
        // so transport, review, and IR graph never see it in the same frame).
        if !self.state.modal_overlay() {
            match shortcuts::handle_modal_shortcuts(ctx, self.settings_modal.open) {
                ModalShortcutAction::ToggleSettings => {
                    self.app_menu.close(ctx);
                    self.toggle_settings();
                }
                ModalShortcutAction::CloseSettings => {
                    self.settings_modal.close(&mut self.settings);
                }
                ModalShortcutAction::ShowShortcuts => {
                    self.app_menu.close(ctx);
                    self.show_shortcuts();
                }
                ModalShortcutAction::None => {}
            }
        }
        let app_blocked = self.settings_modal.open
            || self.state.modal_overlay()
            || self.state.is_opening()
            || self.flow.is_some();
        let facts_active = !app_blocked
            && self
                .workspace
                .as_ref()
                .is_some_and(|w| w.nav == NavId::Facts);
        let shortcut_action =
            match shortcuts::handle_app_shortcuts(ctx, app_blocked || self.palette.open) {
                shortcuts::AppShortcut::NewProject if facts_active => {
                    if let Some(ws) = &mut self.workspace {
                        ws.facts_view.open_new_item_strip();
                    }
                    None
                }
                shortcuts::AppShortcut::NewProject => Some(menu::AppMenuAction::NewProject),
                shortcuts::AppShortcut::OpenProject => Some(menu::AppMenuAction::OpenProject),
                shortcuts::AppShortcut::CloseProject => Some(menu::AppMenuAction::CloseProject),
                shortcuts::AppShortcut::ToggleMenu => {
                    self.app_menu.toggle(ctx, &menu_rows, true);
                    None
                }
                shortcuts::AppShortcut::None => None,
            };
        if let Some(action) = shortcut_action {
            self.app_menu.close(ctx);
            menu_action = Some(action);
        }
        if app_blocked {
            self.palette.close();
        } else if let Some(mode) = command_palette::open_requested(ctx) {
            self.app_menu.close(ctx);
            let (cmds, root) = self.palette_entries(&snap);
            self.palette.open(mode, cmds, root);
        }
        // Drawn before the pages so its Esc / arrows / Enter are taken first; it is a
        // Foreground area, so it still paints over them.
        if let Some(cmd) = command_palette::show(ctx, t, &mut self.palette) {
            self.run_palette_command(ctx, cmd, &facts);
        }
        shortcuts::set_modal_open(
            ctx,
            self.palette.open
                || self.settings_modal.open
                || self.state.modal_overlay()
                || self.app_menu.open
                || self.flow.is_some()
                || self.review_view.commit_open
                || self.review_view.pr_open,
        );

        let collapsed = review::should_collapse_nav(
            self.nav_collapsed,
            ctx.screen_rect().width(),
            self.review_view.dock.mode,
        );
        if self.state.is_workspace() && !shortcuts::is_modal_open(ctx) {
            handle_sidebar_shortcut(ctx, collapsed, &mut self.nav_collapsed);
            if handle_review_toggle_shortcut(ctx) {
                toggle_review_pane(&mut self.review_view);
            }
        }

        let mut tb_model = TitlebarModel::from_state(
            &snap,
            &ir_feed,
            &bus,
            self.review_view.dock.mode,
            self.review_view.unseen_proposed_pulse,
            collapsed,
        );
        if let Some(project) = self.state.workspace_project() {
            tb_model.project = Some(build_titlebar_project_info(project, &snap));
        } else {
            tb_model = tb_model.on_entry();
        }
        tb_model.menu_open = self.app_menu.open;
        tb_model.dock_active = self.review_view.dock.active;
        tb_model.context_near_limit = self.review_view.context.near_limit();
        tb_model.terminal_waiting = self
            .review_view
            .terminal
            .attention()
            .is_some_and(|s| s.color() == crate::chat::palette::AMBER_TEXT);
        if let Some(ws) = self.workspace.as_ref() {
            tb_model.nav_can_back = ws.nav_history.can_go_back();
            tb_model.nav_can_forward = ws.nav_history.can_go_forward();
        }
        let mut tb_actions = Vec::new();
        let mut bar_rect = egui::Rect::NOTHING;
        egui::TopBottomPanel::top("top_bar")
            .exact_height(theme::TITLEBAR_H)
            .show_separator_line(false)
            .frame(Frame::NONE.fill(Color32::TRANSPARENT))
            .show(ctx, |ui| {
                bar_rect = ui.max_rect();
                let logo_tex = self.logo.texture(ctx);
                tb_actions = titlebar::show(ui, t, &tb_model, logo_tex, self.settings_modal.open);
            });
        for action in tb_actions {
            match action {
                TitlebarAction::ToggleAppMenu => {
                    if !app_blocked {
                        self.app_menu.toggle(ctx, &menu_rows, false);
                    }
                }
                TitlebarAction::ToggleSidebar => {
                    self.nav_collapsed = Some(!collapsed);
                }
                TitlebarAction::NavBack => self.nav_request = Some(nav_history::NavStep::Back),
                TitlebarAction::NavForward => {
                    self.nav_request = Some(nav_history::NavStep::Forward)
                }
                // A tab's button shows that tab, or collapses the dock when it already shows.
                TitlebarAction::ToggleDockTab(tab) => {
                    let dock = &self.review_view.dock;
                    if dock.is_open() && dock.active == tab {
                        self.review_view.collapse();
                    } else {
                        self.review_view.dock.open_tab(tab);
                        if tab == dock::DockTab::Review {
                            self.review_view.unseen_proposed_pulse = false;
                        }
                    }
                }
                TitlebarAction::OpenSettings => {
                    self.toggle_settings();
                    shortcuts::set_modal_open(ctx, self.settings_modal.open);
                }
                TitlebarAction::OpenConnectionSettings => {
                    self.settings_modal
                        .open_to(SettingsCategory::Connection, &self.settings.get());
                    shortcuts::set_modal_open(ctx, self.settings_modal.open);
                }
                TitlebarAction::CopyDiagnostics => {
                    let diag = settings_modal::build_diagnostics_json(
                        &snap,
                        &ir_feed,
                        &bus,
                        &self.settings.get(),
                    );
                    ctx.copy_text(
                        serde_json::to_string_pretty(&diag).unwrap_or_else(|_| diag.to_string()),
                    );
                }
            }
        }

        if self
            .chat_dirty
            .swap(false, std::sync::atomic::Ordering::AcqRel)
            && self
                .chat_refresh_inflight
                .compare_exchange(
                    false,
                    true,
                    std::sync::atomic::Ordering::AcqRel,
                    std::sync::atomic::Ordering::Acquire,
                )
                .is_ok()
        {
            let chat_slot = Arc::clone(&self.chat);
            let inflight = Arc::clone(&self.chat_refresh_inflight);
            let ctx_clone = ctx.clone();
            std::thread::Builder::new()
                .name("petard-chat-ws-refresh".into())
                .spawn(move || {
                    chat::refresh_chat(&chat_slot);
                    inflight.store(false, std::sync::atomic::Ordering::Release);
                    ctx_clone.request_repaint();
                })
                .ok();
        }

        if let Some(mut ws) = self.workspace.take() {
            // Back / forward: the titlebar buttons always step pages; the mouse side buttons
            // and Alt+arrows step pages unless the page (Memory's address history) took them.
            let button_step = self.nav_request.take();
            let input_step = if shortcuts::is_modal_open(ctx) {
                None
            } else {
                nav_history::requested_step(ctx)
            };
            let _ = nav_history::take_handled(ctx);
            if !shortcuts::is_modal_open(ctx) {
                if let Some(page) = handle_page_shortcut(ctx, ws.nav, self.page_tab.take()) {
                    ws.go_to(page);
                }
            }
            self.update_workspace(ctx, &mut ws, &snap, &bus, &chat, &ir_feed, &facts);
            let page_took_step = nav_history::take_handled(ctx);
            let step = button_step.or(input_step.filter(|_| !page_took_step));
            if let Some(target) = step.and_then(|s| ws.nav_history.step(s, ws.nav)) {
                ws.go_to(target);
                ctx.request_repaint();
            }
            ws.nav_history.observe(ws.nav);
            let still_current = self.workspace.is_none()
                && self
                    .state
                    .workspace_project()
                    .is_some_and(|p| p.id == ws.project.id);
            // A leave during the draw (the drift banner's Back to start) already cleared
            // `live_nav`; only a workspace that stays keeps its page for the next rebuild.
            if still_current {
                if let Some(line) = ws.take_page_change(self.live_nav.unwrap_or(ws.nav)) {
                    log::info!("{line}");
                }
                self.live_nav = Some(ws.nav);
                self.workspace = Some(ws);
            }
        } else {
            self.update_entry(ctx, &snap, &facts);
        }

        let trigger = titlebar::menu_trigger_rect(bar_rect);
        if let Some(action) = menu::show(
            ctx,
            t,
            &mut self.app_menu,
            trigger,
            &menu_rows,
            &menu_recents,
        ) {
            menu_action = Some(action);
        }
        if let Some(action) = menu_action {
            self.run_menu_action(ctx, action, &facts);
        }

        if !self.state.modal_overlay() {
            self.show_flow(ctx, &snap, &facts);
        }
        self.show_guard_dialog(ctx, &facts);

        let modal_effect = {
            let mut mctx = ModalContext {
                t: &self.tokens,
                snap: &snap,
                ir_feed: &ir_feed,
                bus: &bus,
                run_store: &self.run_store,
                store: &mut self.settings,
            };
            settings_modal::show_modal(ctx, &mut self.settings_modal, &mut mctx)
        };
        if let Some(sb) = modal_effect.sidebar_changed {
            self.nav_collapsed = sb;
        }
        if let Some(past) = modal_effect.show_past_processes_changed {
            if let Some(ws) = self.workspace.as_mut() {
                ws.ir_view.show_past_processes = past;
            }
        }
        if modal_effect.settings_changed {
            let prefs = self.settings.get();
            self.apply_settings(ctx, &prefs);
        }
        if let Some(msg) = modal_effect.toast {
            activity::post(
                ctx,
                activity::Activity::new(activity::ActivityKind::Info, msg),
            );
        }

        if let Some(id) = self.show_toast(ctx) {
            let surface = self.surface_key();
            let recent = self.recents.find_host(&id, &surface).cloned();
            self.entry_open_error = None;
            self.pending_open_origin = Some(OpenOrigin {
                project_id: Some(id.clone()),
                project_name: recent.as_ref().map(|r| r.name.clone()),
                recent_id: recent.as_ref().map(|r| r.id.clone()),
            });
            let ev = match recent.map(|r| r.name).filter(|n| !n.is_empty()) {
                Some(name) => Event::OpenProjectWithName { id, name },
                None => Event::OpenProject(id),
            };
            self.dispatch(ctx, ev, &facts);
        }
        shell::paint_window_rim(ctx, &self.tokens);
        window_frame::show_resize_handles(ctx);
        self.sync_settings_from_ui(ctx);
    }
}

/// Opens Memory on the write pending at the current gate pause.
fn inspect_pending_write(ws: &mut WorkspaceUi, store: &Arc<Mutex<RunControlStore>>) {
    ws.memory_view.queue_deep_link(pending_write_link(store));
    ws.go_to(NavId::Memory);
}

/// Marks a snapshot as polled once the poller has written anything into it.
const NOT_POLLED: &str = "not polled yet";

/// The host project to add to Recent Projects: one the poll shows for the first time since
/// it was opened (`last` tracks that) and that Recent Projects does not list yet. Removing
/// it from Recent Projects while it stays open does not bring it back.
fn host_project_to_remember(
    last: &mut Option<String>,
    host: HostView,
    known: impl Fn(&str) -> bool,
) -> Option<ProjectRef> {
    // A failed poll (timeout, host restart) says nothing about the open project: treating it
    // as "closed" would re-add an entry the user removed on the next good poll.
    if !host.polled || !host.reachable {
        return None;
    }
    let Some(project) = host.project else {
        *last = None;
        return None;
    };
    if last.as_deref() == Some(project.id.as_str()) {
        return None;
    }
    *last = Some(project.id.clone());
    (!known(&project.id)).then_some(project)
}

fn host_view(snap: &StatusSnapshot) -> HostView {
    let project = snap
        .host
        .as_ref()
        .and_then(|h| h.project.as_ref())
        .filter(|p| !p.id.is_empty())
        .map(|p| ProjectRef {
            id: p.id.clone(),
            name: p.name.clone(),
        });
    HostView {
        polled: snap.error.as_deref() != Some(NOT_POLLED),
        reachable: snap.error.is_none() && snap.host.is_some(),
        project,
    }
}

/// The page a newly built workspace opens on. A project switch that rebuilds the open
/// workspace in place (the sandbox moved to another project mid-turn, or Follow) keeps the
/// page the user is on; only a fresh entry goes to the start page (#305).
fn enter_nav(live: Option<NavId>, env: Option<&str>, start_page: StartPage) -> NavId {
    live.unwrap_or_else(|| resolve_start_nav(env, start_page))
}

/// Saves Recent projects; a failure is a bottom-bar error.
fn save_recents_to_feed(ctx: &egui::Context, recents: &entry::recents::Recents) {
    if let Err(e) = recents.save() {
        activity::error(ctx, format!("Could not save recent projects: {e}"));
    }
}

/// Smallest window, in UI points at any zoom, where the monitor has room for it.
const MIN_WINDOW_PT: [f32; 2] = [760.0, 600.0];
/// Room left around the minimum window on the monitor (taskbar, title bar), in points.
const MIN_WINDOW_MARGIN_PT: f32 = 80.0;

/// The window minimum for `zoom`, in UI points: 760x600 pt, so the title bar keeps its
/// zones at any zoom, but never more than the monitor minus a margin. Where even that is
/// too small, or the monitor is unknown, it falls back to the 760x600 logical px the window
/// always had, so zoom never asks for a window larger than the screen (#984).
fn min_window_target(zoom: f32, monitor_pt: Option<Vec2>) -> Vec2 {
    let zoom = zoom.max(0.1);
    let floor = Vec2::from(MIN_WINDOW_PT) / zoom;
    let want = Vec2::from(MIN_WINDOW_PT);
    let Some(monitor) = monitor_pt.filter(|m| m.x > 0.0 && m.y > 0.0) else {
        return floor;
    };
    let room = monitor - Vec2::splat(MIN_WINDOW_MARGIN_PT);
    Vec2::new(
        want.x.min(room.x.max(floor.x)),
        want.y.min(room.y.max(floor.y)),
    )
}

/// The min-size command to send when the target differs from the one last sent.
fn min_size_command(sent: Option<Vec2>, target: Vec2) -> Option<egui::ViewportCommand> {
    let same = sent.is_some_and(|s| (s - target).abs().max_elem() < 0.5);
    (!same).then_some(egui::ViewportCommand::MinInnerSize(target))
}

/// `PETARD_UI_NAV` (for testers) wins over the saved start page.
fn resolve_start_nav(env: Option<&str>, start_page: StartPage) -> NavId {
    match env.unwrap_or_default().trim().to_ascii_lowercase().as_str() {
        "console" => NavId::Console,
        "agents" => NavId::Agents,
        "memory" => NavId::Memory,
        "facts" => NavId::Facts,
        "ir" | "ir_graph" | "graph" => NavId::IrGraph,
        _ => match start_page {
            StartPage::IrGraph => NavId::IrGraph,
            StartPage::Memory => NavId::Memory,
            StartPage::Agents => NavId::Agents,
            StartPage::Facts => NavId::Facts,
            StartPage::Console => NavId::Console,
        },
    }
}

fn handle_sidebar_shortcut(
    ctx: &egui::Context,
    collapsed: bool,
    nav_collapsed: &mut Option<bool>,
) -> bool {
    if shortcuts::text_input_focused(ctx) {
        return false;
    }
    let toggled = ctx.input_mut(|i| {
        i.modifiers.command
            && !i.modifiers.alt
            && !i.modifiers.shift
            && i.consume_key(egui::Modifiers::COMMAND, egui::Key::B)
    });
    if toggled {
        *nav_collapsed = Some(!collapsed);
    }
    toggled
}

/// Ctrl+1..5 open the pages in sidebar order; Ctrl+Tab / Ctrl+Shift+Tab step to the next /
/// previous page, wrapping (#287). They work while typing: no text field uses these chords.
/// Removes Ctrl+Tab / Ctrl+Shift+Tab key events (presses and releases) and returns the
/// first press: `Some(true)` steps back.
fn take_page_tab(events: &mut Vec<egui::Event>) -> Option<bool> {
    let mut step = None;
    events.retain(|e| match e {
        egui::Event::Key {
            key: egui::Key::Tab,
            pressed,
            modifiers,
            ..
        } if modifiers.command && !modifiers.alt => {
            if *pressed {
                step.get_or_insert(modifiers.shift);
            }
            false
        }
        _ => true,
    });
    step
}

fn handle_page_shortcut(
    ctx: &egui::Context,
    current: NavId,
    tab_back: Option<bool>,
) -> Option<NavId> {
    const DIGITS: [egui::Key; 5] = [
        egui::Key::Num1,
        egui::Key::Num2,
        egui::Key::Num3,
        egui::Key::Num4,
        egui::Key::Num5,
    ];
    let pages: Vec<NavId> = icons::NAV.iter().map(|(id, _)| *id).collect();
    ctx.input_mut(|i| {
        if i.modifiers.alt {
            return None;
        }
        for (key, page) in DIGITS.iter().zip(&pages) {
            if !i.modifiers.shift && i.consume_key(egui::Modifiers::COMMAND, *key) {
                return Some(*page);
            }
        }
        None
    })
    .or_else(|| {
        let at = pages.iter().position(|p| *p == current).unwrap_or(0);
        let n = pages.len();
        tab_back.map(|back| pages[if back { (at + n - 1) % n } else { (at + 1) % n }])
    })
}

/// Ctrl+L jumps to the Agents composer from any page, including from another text field
/// (#275); the caller switches to Agents and focuses the composer.
fn handle_focus_composer_shortcut(ctx: &egui::Context) -> bool {
    ctx.input_mut(|i| {
        !i.modifiers.alt
            && !i.modifiers.shift
            && i.consume_key(egui::Modifiers::COMMAND, egui::Key::L)
    })
}

fn handle_review_toggle_shortcut(ctx: &egui::Context) -> bool {
    if shortcuts::text_input_focused(ctx) || shortcuts::is_modal_open(ctx) {
        return false;
    }
    ctx.input_mut(|i| {
        i.modifiers.command
            && i.modifiers.alt
            && !i.modifiers.shift
            && i.consume_key(
                egui::Modifiers::COMMAND | egui::Modifiers::ALT,
                egui::Key::B,
            )
    })
}

fn toggle_review_pane(review_view: &mut ReviewViewState) {
    if review_view.dock.mode == ReviewMode::Collapsed {
        review_view.reopen_from_collapsed();
    } else {
        review_view.collapse();
    }
}

/// The rail; returns the page clicked, for [`WorkspaceUi::go_to`] (#305).
/// How long the selected pill takes to slide to a newly chosen page, like the chat tabs.
const NAV_PILL_ANIM_S: f32 = 0.16;
const NAV_ITEM_H: f32 = 48.0;
const NAV_ITEM_GAP: f32 = 10.0;

/// Top of the selected pill: eases toward the selected item (snaps under reduced motion).
fn nav_pill_top(ctx: &egui::Context, id: egui::Id, target: f32, reduced: bool) -> f32 {
    let anim_t = if reduced { 0.0 } else { NAV_PILL_ANIM_S };
    ctx.animate_value_with_time(id, target, anim_t)
}

fn draw_nav(ui: &mut Ui, t: &Tokens, nav: NavId, collapsed: bool) -> Option<NavId> {
    let mut clicked = None;
    let item_w = ui.available_width();
    let item_h = NAV_ITEM_H;

    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = NAV_ITEM_GAP;
        // The selected pill slides between items, painted under them.
        let top0 = ui.cursor().top();
        let left = ui.cursor().left();
        if let Some(idx) = icons::NAV.iter().position(|&(id, _)| id == nav) {
            let target = top0 + idx as f32 * (item_h + NAV_ITEM_GAP);
            let pill_top = nav_pill_top(
                ui.ctx(),
                ui.id().with("nav_selected_pill"),
                target,
                motion::reduce_motion(),
            );
            let pill =
                egui::Rect::from_min_size(egui::pos2(left, pill_top), Vec2::new(item_w, item_h));
            paint_gradient_rounded_pill(
                ui.painter(),
                pill,
                10.0,
                1.15,
                NAV_ITEM_SELECTED_FILL_LEFT,
                NAV_ITEM_SELECTED_FILL_RIGHT,
                NAV_ITEM_SELECTED_BORDER_LEFT,
                NAV_ITEM_SELECTED_BORDER_RIGHT,
            );
        }
        for &(id, label) in icons::NAV {
            let selected = nav == id;
            let (rect, response) =
                ui.allocate_exact_size(Vec2::new(item_w, item_h), Sense::click());
            let hovered = response.hovered();
            if ui.is_rect_visible(rect) {
                if selected {
                    // The sliding pill above is the selection.
                } else if hovered {
                    ui.painter().rect(
                        rect,
                        CornerRadius::same(10),
                        NAV_ITEM_HOVER_FILL,
                        Stroke::new(1.0_f32, NAV_ITEM_HOVER_BORDER),
                        egui::StrokeKind::Inside,
                    );
                }
                let icon_color = if selected {
                    NAV_ITEM_SELECTED_ICON
                } else if hovered {
                    t.ink
                } else {
                    NAV_ITEM_IDLE_INK
                };
                if collapsed {
                    icons::paint_nav_icon(ui.painter(), rect.center(), id, icon_color);
                } else {
                    let icon_center = egui::pos2(rect.left() + 26.0, rect.center().y);
                    icons::paint_nav_icon(ui.painter(), icon_center, id, icon_color);
                    let text_color = if selected {
                        NAV_ITEM_SELECTED_TEXT
                    } else if hovered {
                        t.ink
                    } else {
                        NAV_ITEM_IDLE_INK
                    };
                    ui.painter().text(
                        egui::pos2(rect.left() + 52.0, rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        label,
                        egui::FontId::proportional(15.0),
                        text_color,
                    );
                }
            }
            let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
            if response.clicked() {
                clicked = Some(id);
            }
            if collapsed {
                response.on_hover_text(label);
            }
        }
    });
    clicked
}

fn lerp_rgb(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |u: u8, v: u8| -> u8 { (u as f32 + (v as f32 - u as f32) * t).round() as u8 };
    Color32::from_rgba_unmultiplied(
        mix(a.r(), b.r()),
        mix(a.g(), b.g()),
        mix(a.b(), b.b()),
        mix(a.a(), b.a()),
    )
}

fn rounded_rect_ring(rect: egui::Rect, radius: f32, corner_steps: usize) -> Vec<egui::Pos2> {
    let r = radius.clamp(0.0, (rect.width().min(rect.height())) * 0.5);
    let mut pts = Vec::with_capacity(corner_steps * 4);
    let corners = [
        (
            egui::pos2(rect.right() - r, rect.top() + r),
            -std::f32::consts::FRAC_PI_2,
            0.0_f32,
        ),
        (
            egui::pos2(rect.right() - r, rect.bottom() - r),
            0.0_f32,
            std::f32::consts::FRAC_PI_2,
        ),
        (
            egui::pos2(rect.left() + r, rect.bottom() - r),
            std::f32::consts::FRAC_PI_2,
            std::f32::consts::PI,
        ),
        (
            egui::pos2(rect.left() + r, rect.top() + r),
            std::f32::consts::PI,
            std::f32::consts::PI + std::f32::consts::FRAC_PI_2,
        ),
    ];
    for (center, start_a, end_a) in corners {
        for i in 0..corner_steps {
            let frac = i as f32 / (corner_steps - 1).max(1) as f32;
            let a = start_a + (end_a - start_a) * frac;
            pts.push(egui::pos2(center.x + r * a.cos(), center.y + r * a.sin()));
        }
    }
    pts
}

#[allow(clippy::too_many_arguments)]
fn build_gradient_rounded_pill_mesh(
    rect: egui::Rect,
    radius: f32,
    stroke_w: f32,
    fill_left: Color32,
    fill_right: Color32,
    border_left: Color32,
    border_right: Color32,
) -> egui::epaint::Mesh {
    use egui::epaint::{Mesh, Vertex, WHITE_UV};

    const CORNER_STEPS: usize = 12;
    const AA_FRINGE: f32 = 0.75;

    let mut mesh = Mesh::default();
    let w = rect.width().max(1.0);
    let t_of = |x: f32| ((x - rect.left()) / w).clamp(0.0, 1.0);
    let add_v = |mesh: &mut Mesh, pos: egui::Pos2, color: Color32| -> u32 {
        let idx = mesh.vertices.len() as u32;
        mesh.vertices.push(Vertex {
            pos,
            uv: WHITE_UV,
            color,
        });
        idx
    };

    let outer_pts = rounded_rect_ring(rect, radius, CORNER_STEPS);
    let inner_rect = rect.shrink(stroke_w);
    let inner_r = (radius - stroke_w).max(0.0);
    let inner_pts = rounded_rect_ring(inner_rect, inner_r, CORNER_STEPS);
    let aa_outer_pts = rounded_rect_ring(rect.expand(AA_FRINGE), radius + AA_FRINGE, CORNER_STEPS);
    let aa_inner_pts = rounded_rect_ring(
        inner_rect.shrink(AA_FRINGE * 0.7),
        (inner_r - AA_FRINGE * 0.7).max(0.0),
        CORNER_STEPS,
    );
    let n = outer_pts.len();

    // 1. Interior fill (exact horizontal linear gradient via center triangle fan).
    let center = rect.center();
    let c_idx = add_v(
        &mut mesh,
        center,
        lerp_rgb(fill_left, fill_right, t_of(center.x)),
    );
    let fill_ring_base = mesh.vertices.len() as u32;
    for &p in &inner_pts {
        add_v(&mut mesh, p, lerp_rgb(fill_left, fill_right, t_of(p.x)));
    }
    for i in 0..n {
        let next = (i + 1) % n;
        mesh.indices.extend_from_slice(&[
            c_idx,
            fill_ring_base + i as u32,
            fill_ring_base + next as u32,
        ]);
    }

    // Helper to append a closed quad strip between two rings of length `n`.
    let push_strip = |mesh: &mut Mesh, base_a: u32, base_b: u32| {
        for i in 0..n {
            let next = (i + 1) % n;
            let a0 = base_a + i as u32;
            let a1 = base_a + next as u32;
            let b0 = base_b + i as u32;
            let b1 = base_b + next as u32;
            mesh.indices.extend_from_slice(&[a0, b0, b1, a0, b1, a1]);
        }
    };

    // 2. Crisp rounded border ring with left-to-right horizontal gradient.
    let border_outer_base = mesh.vertices.len() as u32;
    for &p in &outer_pts {
        add_v(&mut mesh, p, lerp_rgb(border_left, border_right, t_of(p.x)));
    }
    let border_inner_base = mesh.vertices.len() as u32;
    for &p in &inner_pts {
        add_v(&mut mesh, p, lerp_rgb(border_left, border_right, t_of(p.x)));
    }
    push_strip(&mut mesh, border_outer_base, border_inner_base);

    // 3. Outer & inner anti-aliasing feather strips for smooth rounded corners.
    let aa_outer_base = mesh.vertices.len() as u32;
    for &p in &aa_outer_pts {
        let c = lerp_rgb(border_left, border_right, t_of(p.x));
        add_v(
            &mut mesh,
            p,
            Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), 0),
        );
    }
    push_strip(&mut mesh, aa_outer_base, border_outer_base);

    let aa_inner_base = mesh.vertices.len() as u32;
    for &p in &aa_inner_pts {
        let c = lerp_rgb(border_left, border_right, t_of(p.x));
        add_v(
            &mut mesh,
            p,
            Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), 0),
        );
    }
    push_strip(&mut mesh, border_inner_base, aa_inner_base);

    mesh
}

#[allow(clippy::too_many_arguments)]
fn paint_gradient_rounded_pill(
    painter: &egui::Painter,
    rect: egui::Rect,
    radius: f32,
    stroke_w: f32,
    fill_left: Color32,
    fill_right: Color32,
    border_left: Color32,
    border_right: Color32,
) {
    let mesh = build_gradient_rounded_pill_mesh(
        rect,
        radius,
        stroke_w,
        fill_left,
        fill_right,
        border_left,
        border_right,
    );
    painter.add(egui::Shape::mesh(mesh));
}

fn draw_nav_stub(ui: &mut Ui, t: &Tokens, nav: NavId) {
    let title = match nav {
        NavId::Memory => "MEMORY",
        NavId::Facts => "FACTS (stub)",
        NavId::IrGraph => "SEMANTIC IR GRAPH",
        NavId::Agents => "AGENT CHAT",
        NavId::Console => "DEBUGGER CONSOLE",
    };
    ui.label(RichText::new(title).strong().color(t.ink).size(13.0));
    ui.add_space(12.0);
    ui.centered_and_justified(|ui| {
        ui.label(
            RichText::new("Pane lands in a later release (R4).")
                .color(t.muted)
                .size(14.0),
        );
    });
}

/// Resolves the active project's local directory on disk from either the host's reported
/// `workspace_path` (directly or mapped from `/workspace/...` onto the local `./workspace` bind
/// mount) or `<workspace_mount>/projects/<project_id>`.
fn resolve_project_workspace_root(
    host_workspace_mount: Option<&std::path::Path>,
    host_project_path: Option<&str>,
    project_id: &str,
) -> Option<PathBuf> {
    if let Some(raw) = host_project_path.map(str::trim).filter(|s| !s.is_empty()) {
        let direct = PathBuf::from(raw);
        if direct.is_dir() {
            return Some(direct);
        }
        if let Some(mount) = host_workspace_mount {
            if raw == "/workspace" && mount.is_dir() {
                return Some(mount.to_path_buf());
            }
            if let Some(rel) = raw.strip_prefix("/workspace/") {
                let mapped = mount.join(rel);
                if mapped.is_dir() {
                    return Some(mapped);
                }
            }
        }
    }
    if let Some(mount) = host_workspace_mount {
        if !project_id.trim().is_empty() {
            let candidate = mount.join("projects").join(project_id.trim());
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
    }
    None
}

fn build_titlebar_project_info(
    project: &app_state::ProjectRef,
    snap: &StatusSnapshot,
) -> titlebar::ProjectInfo {
    let host_match = snap
        .host
        .as_ref()
        .and_then(|h| h.project.as_ref())
        .filter(|hp| hp.id == project.id);
    let name = if !project.name.is_empty() {
        project.name.clone()
    } else if let Some(hp) = host_match.filter(|hp| !hp.name.is_empty()) {
        hp.name.clone()
    } else {
        project.id.clone()
    };
    let workspace_path = host_match
        .map(|hp| hp.workspace_path.trim())
        .filter(|p| !p.is_empty())
        .map(str::to_string);
    let origin = host_match
        .map(|hp| hp.kind.trim())
        .filter(|k| !k.is_empty())
        .map(str::to_string);
    titlebar::ProjectInfo {
        name,
        id: project.id.clone(),
        workspace_path,
        origin,
    }
}

/// The loaded revision and every IR node it cites, in its evidence chips or its hunks.
fn review_ir_cites(
    p: &review::feed::ProjectionViewDto,
) -> (u32, std::collections::HashSet<String>) {
    let ids = p
        .provenance
        .ir_node_ids
        .iter()
        .map(|c| c.id.clone())
        .chain(
            p.files
                .iter()
                .flat_map(|f| f.hunks.iter().flat_map(|h| h.ir_node_ids.iter().cloned())),
        )
        .collect();
    (p.revision, ids)
}

fn extract_latest_snapshot(
    review_feed: &Arc<Mutex<ReviewFeedState>>,
) -> Option<LatestSnapshotInfo> {
    let guard = review_feed.lock().ok()?;
    let snap = guard
        .projection
        .as_ref()?
        .snapshots
        .iter()
        .max_by_key(|s| s.created_at_unix_ms)?;
    let display_name = if snap.note.trim().is_empty() {
        snap.id.clone()
    } else {
        snap.note.trim().to_string()
    };
    Some(LatestSnapshotInfo {
        id: snap.id.clone(),
        display_name,
    })
}

/// Memory deep link for the write pending at the current gate pause.
fn pending_write_link(store: &Arc<Mutex<RunControlStore>>) -> MemoryDeepLink {
    let (summary, detail, addr) = store
        .lock()
        .ok()
        .and_then(|g| match &g.view {
            transport::HostRunView::Live(r) => r.pause.as_ref().map(|p| {
                (
                    p.summary.clone(),
                    p.args_detail.clone(),
                    p.memory_preview.as_ref().map(|m| m.addr),
                )
            }),
            _ => None,
        })
        .unwrap_or_default();
    MemoryDeepLink::PendingWrite {
        summary,
        detail,
        addr,
    }
}

fn composer_controls(host: Option<&HostStatus>) -> chat::composer::ComposerControls {
    let Some(host) = host else {
        return chat::composer::ComposerControls::default();
    };
    let max_cw = host
        .context_window_max_tokens
        .max(host.context_window_tokens);
    // Only while the turn runs; afterwards the pill names the session model again.
    let running = matches!(host.status.as_str(), "starting" | "running");
    let route = running.then(|| host.route.label()).flatten();
    chat::composer::ComposerControls {
        provider: host.provider.clone(),
        provider_ready: host.provider_ready,
        reasoning_effort: host.reasoning_effort.clone(),
        fast_model: host.fast_model.clone(),
        context_used: host.context_used_tokens,
        context_window: host.context_window_tokens,
        context_window_max: max_cw,
        context_pack_chars: host.last_context_pack_chars,
        turn_model: host.turn_model.clone().unwrap_or_default(),
        fast_active: host.fast_active,
        route_label: route.as_ref().map(|r| r.0.clone()).unwrap_or_default(),
        route_note: route.map(|r| r.1).unwrap_or_default(),
    }
}

fn dispatch_model_patch(ctx: egui::Context, body: serde_json::Value) {
    std::thread::Builder::new()
        .name("petard-model-override".into())
        .spawn(move || {
            if let Err(e) = transport::post_model(&body) {
                eprintln!("[petard-ui] model override not applied: {e}");
            }
            ctx.request_repaint();
        })
        .ok();
}

/// Composer pill text: the host's model, else its provider, else a dash.
fn chat_model_label(host: Option<&HostStatus>, chat: &ChatState) -> String {
    if let Some(turn) = host
        .and_then(|h| h.turn_model.as_deref())
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return turn.to_string();
    }
    if let Some(fast) = host
        .filter(|h| h.fast_active)
        .map(|h| h.fast_model.trim())
        .filter(|id| !id.is_empty())
    {
        return fast.to_string();
    }
    let model = host.map(|h| h.model.trim()).unwrap_or("");
    if !model.is_empty() {
        return model.to_string();
    }
    if chat.provider.is_empty() {
        "model -".into()
    } else {
        chat.provider.clone()
    }
}

fn chat_model_tooltip(host: Option<&HostStatus>, chat: &ChatState) -> String {
    let provider = host
        .map(|h| h.provider.as_str())
        .filter(|p| !p.is_empty())
        .unwrap_or(chat.provider.as_str());
    let key = if chat.provider_ready {
        "key ready"
    } else {
        "key needed"
    };
    let reasoning = host
        .map(|h| h.reasoning_effort.trim())
        .filter(|effort| !effort.is_empty())
        .map(|effort| format!(", reasoning {effort}"))
        .unwrap_or_default();
    let base = format!("Provider {provider} ({key}{reasoning}). Choose a model here.");
    let Some(host) = host else {
        return base;
    };
    let Some(turn) = host
        .turn_model
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return base;
    };
    let session = host.model.trim();
    let session = if session.is_empty() {
        "the session model"
    } else {
        session
    };
    format!("Next turn uses {turn}. Session stays {session}. {base}")
}

/// `@` mention candidates: live targets, the selected target's regions, IR nodes, and the files
/// in the current Review projection.
fn build_chat_mentions(
    ir_feed: &IrFeedState,
    live: &memory::live::LiveFeed,
    chosen_target: Option<&str>,
    review_feed: &Arc<Mutex<ReviewFeedState>>,
) -> Vec<chat::popover::Mention> {
    let targets = extract_live_target_labels(ir_feed);
    let regions = live.with(|s| {
        chosen_target
            .and_then(|k| s.maps.get(k))
            .or_else(|| s.maps.values().next())
            .map(|m| m.regions.clone())
            .unwrap_or_default()
    });
    let nodes = ir_feed
        .graph
        .as_ref()
        .map(|g| g.nodes.as_slice())
        .unwrap_or(&[]);
    let files: Vec<String> = review_feed
        .lock()
        .ok()
        .and_then(|g| {
            g.projection
                .as_ref()
                .map(|p| p.files.iter().map(|f| f.path.clone()).collect())
        })
        .unwrap_or_default();
    chat::popover::build_mentions(&targets, &regions, nodes, &files)
}

fn extract_live_target_labels(ir_feed: &IrFeedState) -> Vec<String> {
    let Some(graph) = ir_feed.graph.as_ref() else {
        return Vec::new();
    };
    graph
        .nodes
        .iter()
        .filter(|n| {
            n.kind == "process"
                && n.props.get("live").and_then(|v| v.as_bool()) == Some(true)
                && !matches!(
                    n.props.get("state").and_then(|v| v.as_str()),
                    Some("reset" | "exited" | "dead" | "detached")
                )
        })
        .map(|n| {
            let pid = n
                .props
                .get("pid")
                .and_then(|v| v.as_i64())
                .map(|p| format!("pid {p}"))
                .unwrap_or_else(|| n.id.clone());
            let name = n
                .props
                .get("name")
                .or_else(|| n.props.get("program"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    n.props
                        .get("binary")
                        .and_then(|v| v.as_str())
                        .and_then(|b| b.rsplit('/').next())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or(n.label.as_str());
            if name.is_empty() || name == pid {
                pid
            } else {
                format!("{pid} {name}")
            }
        })
        .collect()
}

/// Spawns `petard-project-open` off the UI thread, updates dirty/wake flags on success,
/// writes the result into `slot`, and requests a repaint.
fn spawn_open_request_worker<F>(
    ctx: egui::Context,
    project_id: String,
    slot: OpenSlot,
    review_dirty: Arc<AtomicBool>,
    chat_dirty: Arc<AtomicBool>,
    status_wake: Arc<AtomicBool>,
    open_fn: F,
) where
    F: FnOnce(&str) -> Result<(), chat::client::OpenError> + Send + 'static,
{
    let worker_ctx = ctx.clone();
    let worker_id = project_id.clone();
    let worker_slot = Arc::clone(&slot);
    let spawned = std::thread::Builder::new()
        .name("petard-project-open".into())
        .spawn(move || {
            let res = open_fn(&worker_id);
            if res.is_ok() {
                review_dirty.store(true, std::sync::atomic::Ordering::Release);
                chat_dirty.store(true, std::sync::atomic::Ordering::Release);
                status_wake.store(true, std::sync::atomic::Ordering::Release);
            }
            if let Ok(mut g) = worker_slot.lock() {
                *g = Some((worker_id, res));
            }
            worker_ctx.request_repaint();
        });
    if spawned.is_err() {
        if let Ok(mut g) = slot.lock() {
            *g = Some((
                project_id,
                Err(chat::client::OpenError {
                    message: "Could not start the project open worker.".into(),
                    gone: false,
                }),
            ));
        }
        ctx.request_repaint();
    }
}

/// Spawns `petard-workspace-enter` off the UI thread to persist recents and build `WorkspaceUi`.
#[allow(clippy::too_many_arguments)]
fn spawn_enter_workspace_worker(
    ctx: egui::Context,
    project: ProjectRef,
    nav: NavId,
    prefs: UiSettings,
    recents_snapshot: Option<entry::recents::RecentsSnapshot>,
    seq: u64,
    from_flow: bool,
    recent_id: Option<String>,
    slot: EnterSlot,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("petard-workspace-enter".into())
        .spawn(move || {
            // A newer snapshot written meanwhile (pin, remove, ...) wins; this one is skipped.
            let save_error = recents_snapshot
                .and_then(|snap| snap.write().err())
                .map(|e| e.to_string());
            let ws = WorkspaceUi::production(&ctx, project, nav, &prefs);
            if let Ok(mut g) = slot.lock() {
                *g = Some(EnterWorkspaceResult {
                    seq,
                    workspace: ws,
                    from_flow,
                    save_error,
                    recent_id,
                });
            }
            ctx.request_repaint();
        })
}

/// Sleeps up to `pause`, waking early when `status_wake` is flagged or endpoints change.
fn sleep_poller_or_wake(pause: Duration, seen_gen: u64, status_wake: &AtomicBool) -> bool {
    let deadline = Instant::now() + pause;
    loop {
        if status_wake.swap(false, std::sync::atomic::Ordering::AcqRel)
            || endpoints::should_reconnect(seen_gen, endpoints::generation())
        {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_status_poller(
    slot: Arc<Mutex<StatusSnapshot>>,
    chat: Arc<Mutex<ChatState>>,
    host_up: Arc<Mutex<bool>>,
    run_store: Arc<Mutex<RunControlStore>>,
    index_status: Arc<Mutex<Option<transport::IndexStatus>>>,
    settings: Arc<Mutex<UiSettings>>,
    provider_keys: Arc<Mutex<settings::PopupKeys>>,
    status_wake: Arc<AtomicBool>,
    egui_ctx: Option<egui::Context>,
) {
    std::thread::Builder::new()
        .name("petard-status-ping".into())
        .spawn(move || {
            let mut default_mode_attempt: Option<(String, transport::StepMode)> = None;
            let mut fix_loop_policy_attempt: Option<(String, bool)> = None;
            let mut model_session: Option<String> = None;
            loop {
                let generation = endpoints::generation();
                let eps = endpoints::current();
                let (next, raw) = ping_host_with(&eps, &http_fetch_json);
                let up = next.error.is_none() && next.host.is_some();
                if let Ok(mut g) = host_up.lock() {
                    *g = up;
                }
                if let Ok(mut g) = run_store.lock() {
                    if let Some(value) = raw.as_ref() {
                        g.apply_status_value(value);
                    } else {
                        g.mark_offline(
                            next.error
                                .clone()
                                .unwrap_or_else(|| eps.unreachable_label()),
                        );
                    }
                }
                if let Some(value) = raw.as_ref() {
                    sync_default_mode(value, &settings, &run_store, &mut default_mode_attempt);
                    sync_fix_loop_policy(
                        value,
                        &settings,
                        &run_store,
                        &mut fix_loop_policy_attempt,
                    );
                    sync_saved_model(value, &settings, &provider_keys, &mut model_session);
                }
                if let Ok(mut g) = slot.lock() {
                    *g = next;
                }
                if let Ok(mut g) = chat.lock() {
                    if let Some(value) = raw {
                        chat::apply_status_json(&mut g, value);
                    } else {
                        chat::mark_unreachable(&mut g);
                    }
                }
                let index_now = transport::fetch_index_status();
                let indexing = index_now
                    .as_ref()
                    .is_some_and(|s| s.phase == transport::IndexPhase::Indexing);
                if let Ok(mut g) = index_status.lock() {
                    *g = index_now;
                }
                if let Some(ctx) = egui_ctx.as_ref() {
                    ctx.request_repaint();
                }
                // Pull full transcript; status payload may omit older turns.
                chat::refresh_chat(&chat);
                let pause = if indexing {
                    Duration::from_millis(400)
                } else {
                    Duration::from_secs(2)
                };
                sleep_poller_or_wake(pause, generation, &status_wake);
            }
        })
        .ok();
}

/// The action button a toast carries, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ToastOffer {
    None,
    Undo,
    Reopen(String),
}

impl ToastOffer {
    fn label(&self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Undo => Some("Undo"),
            Self::Reopen(_) => Some("Reopen"),
        }
    }
}

/// Undo applies to the recents-removal toast, Reopen to the `Closed <name>.` toast; a newer toast
/// with another message offers neither.
fn toast_offer(
    msg: &str,
    undo_toast: Option<&str>,
    can_undo: bool,
    reopen_toast: Option<&(String, String)>,
) -> ToastOffer {
    if undo_toast == Some(msg) && can_undo {
        return ToastOffer::Undo;
    }
    match reopen_toast {
        Some((m, id)) if m == msg => ToastOffer::Reopen(id.clone()),
        _ => ToastOffer::None,
    }
}

/// Re-applies the saved default step mode when the host's in-memory default differs (it resets
/// to Semantic Step whenever the host restarts).
fn sync_default_mode(
    status: &serde_json::Value,
    settings: &Arc<Mutex<UiSettings>>,
    run_store: &Arc<Mutex<RunControlStore>>,
    last_attempt: &mut Option<(String, transport::StepMode)>,
) {
    let Ok(desired) = settings.lock().map(|s| s.run.default_step_mode) else {
        return;
    };
    let Some(epoch) = transport::default_mode_resync(status, desired, last_attempt.as_ref()) else {
        return;
    };
    *last_attempt = Some((epoch, desired));
    if let Err(e) = transport::apply_default_mode_blocking(run_store, desired) {
        if let Ok(mut g) = run_store.lock() {
            g.set_notice(format!("Default step mode not applied: {e}"), true);
        }
    }
}

/// Re-posts saved model prefs once per host session. Skipped until the user has Applied,
/// except a chat-rounds change, which is posted on its own. A fresh install leaves the
/// env config alone. The body has no API key.
/// Send the key held in this window for `provider`, if any. A failure is only logged:
/// the composer then shows the provider as not ready, never another provider's key.
fn resend_held_key(provider: &str, provider_keys: &Arc<Mutex<settings::PopupKeys>>) {
    let Some(key) = provider_keys.lock().ok().and_then(|k| k.key(provider)) else {
        return;
    };
    match transport::post_model_key(key) {
        Ok((code, _)) if (200..300).contains(&code) => {
            if let Ok(mut k) = provider_keys.lock() {
                k.note_posted(provider);
            }
        }
        Ok((code, _)) => eprintln!("[petard-ui] provider key not re-sent: HTTP {code}"),
        Err(e) => eprintln!("[petard-ui] provider key not re-sent: {e}"),
    }
}

/// On a new host session (first connect, or the host restarted): re-apply the saved
/// provider and model, then re-send the key this window holds for that provider. A
/// restarted host starts from `.env`, which may name another provider.
fn sync_saved_model(
    status: &serde_json::Value,
    settings: &Arc<Mutex<UiSettings>>,
    provider_keys: &Arc<Mutex<settings::PopupKeys>>,
    last_session: &mut Option<String>,
) {
    let session = status
        .get("session_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if session.is_empty() || last_session.as_deref() == Some(session.as_str()) {
        return;
    }
    let prefs = match settings.lock() {
        Ok(g) => g.model.clone(),
        Err(_) => return,
    };
    let mut body = if prefs.applied {
        prefs.post_body()
    } else if prefs.rounds_set {
        ModelSettings::chat_rounds_body(prefs.max_rounds)
    } else {
        serde_json::json!({})
    };
    // The fast-lane toggle follows the host across restarts.
    if prefs.fast_lane_set {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("fast_lane".into(), serde_json::json!(prefs.fast_lane));
        }
    }
    // Auto-summarize changed in the Context tab follows the host across restarts too.
    if prefs.auto_set {
        if let (Some(obj), Some(auto)) = (
            body.as_object_mut(),
            prefs.auto_summarize_body().as_object().cloned(),
        ) {
            obj.extend(auto);
        }
    }
    if body.as_object().is_some_and(|o| o.is_empty()) {
        *last_session = Some(session);
        return;
    }
    match transport::post_model(&body) {
        Ok((code, _)) if (200..300).contains(&code) => {
            *last_session = Some(session);
            if prefs.applied {
                resend_held_key(&prefs.provider, provider_keys);
            }
        }
        Ok((code, val)) => {
            let err = val
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("request rejected");
            eprintln!("[petard-ui] model settings not applied: HTTP {code}: {err}");
            *last_session = Some(session);
        }
        Err(e) => {
            eprintln!("[petard-ui] model settings not applied: {e}");
            *last_session = Some(session);
        }
    }
}

/// Re-applies the saved fix-loop hard-break policy when the host's in-memory value differs
/// (it resets to off whenever the host restarts).
fn sync_fix_loop_policy(
    status: &serde_json::Value,
    settings: &Arc<Mutex<UiSettings>>,
    run_store: &Arc<Mutex<RunControlStore>>,
    last_attempt: &mut Option<(String, bool)>,
) {
    let Ok(desired) = settings.lock().map(|s| s.run.hard_break_on_fix_loop_close) else {
        return;
    };
    let Some(epoch) = transport::fix_loop_policy_resync(status, desired, last_attempt.as_ref())
    else {
        return;
    };
    *last_attempt = Some((epoch, desired));
    if let Err(e) = transport::apply_fix_loop_policy_blocking(run_store, desired) {
        if let Ok(mut g) = run_store.lock() {
            g.set_notice(format!("Fix-loop policy not applied: {e}"), true);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FetchError {
    /// Nothing answered; try the next candidate.
    Unreachable(String),
    /// Something answered with a body that is not JSON.
    BadJson(String),
}

type FetchJson<'a> = dyn Fn(&str, Duration) -> Result<serde_json::Value, FetchError> + 'a;

fn http_fetch_json(url: &str, timeout: Duration) -> Result<serde_json::Value, FetchError> {
    let resp = ureq::get(url)
        .timeout(timeout)
        .call()
        .map_err(|e| FetchError::Unreachable(e.to_string()))?;
    resp.into_json::<serde_json::Value>()
        .map_err(|e| FetchError::BadJson(e.to_string()))
}

/// Polls control `/health`, then host status via the surface and, only when the direct-host
/// fallback is enabled, the host itself.
fn ping_host_with(
    eps: &Endpoints,
    fetch: &FetchJson<'_>,
) -> (StatusSnapshot, Option<serde_json::Value>) {
    let started = Instant::now();
    let (health, surface_latency_ms) =
        match fetch(&eps.surface("/health"), Duration::from_millis(600)) {
            Ok(v) => (parse_health(&v), Some(started.elapsed().as_millis() as u64)),
            Err(_) => (SurfaceHealth::default(), None),
        };
    let snapshot =
        |source: String, host: Option<HostStatus>, error: Option<String>| StatusSnapshot {
            source,
            host,
            error,
            health_host_guard: health.host_guard.clone(),
            surface_latency_ms,
            health_version: health.version.clone(),
            health_sandbox_backend: health.sandbox_backend.clone(),
            health_human_key: health.human_key.clone(),
        };
    for (source, url) in eps.candidates("/api/host/status", "/status") {
        match fetch(&url, Duration::from_millis(800)) {
            Ok(value) => {
                return match serde_json::from_value::<HostStatus>(value.clone()) {
                    Ok(host) => (snapshot(source, Some(host), None), Some(value)),
                    Err(e) => (
                        snapshot(source, None, Some(format!("bad json: {e}"))),
                        Some(value),
                    ),
                };
            }
            Err(FetchError::BadJson(e)) => {
                return (snapshot(source, None, Some(format!("bad json: {e}"))), None);
            }
            Err(FetchError::Unreachable(_)) => continue,
        }
    }
    (
        snapshot(String::new(), None, Some(eps.unreachable_label())),
        None,
    )
}

/// Copies legacy eframe storage (`%APPDATA%\Petard IDE`) into the renamed `Petard` storage dir
/// if `new_dir` does not yet have persisted state. Non-destructive: never overwrites existing
/// files in `new_dir` and leaves `old_dir` intact.
fn migrate_storage_dir(old_dir: &Path, new_dir: &Path) -> std::io::Result<bool> {
    if !old_dir.is_dir() {
        return Ok(false);
    }
    if new_dir.join("app.ron").is_file() {
        return Ok(false);
    }
    copy_dir_non_destructive(old_dir, new_dir)?;
    Ok(true)
}

fn copy_dir_non_destructive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_non_destructive(&src_path, &dst_path)?;
        } else if !dst_path.exists() {
            std::fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

/// Resolves the platform eframe storage directory for `app_id`, matching `eframe::storage_dir`:
/// - Windows: `%APPDATA%\<app_id>\data`
/// - macOS:   `~/Library/Application Support/<app_id-with-dashes>`
/// - Linux:   `$XDG_DATA_HOME/<appid>` or `~/.local/share/<appid>`
fn app_storage_dir(app_id: &str) -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA").map(|p| PathBuf::from(p).join(app_id).join("data"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|p| {
            PathBuf::from(p)
                .join("Library")
                .join("Application Support")
                .join(app_id.replace(|c: char| c.is_ascii_whitespace(), "-"))
        })
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share"))
            })?;
        Some(
            base.join(
                app_id
                    .to_lowercase()
                    .replace(|c: char| c.is_ascii_whitespace(), ""),
            ),
        )
    }
}

fn migrate_legacy_storage() {
    if let (Some(old_dir), Some(new_dir)) =
        (app_storage_dir(LEGACY_APP_NAME), app_storage_dir(APP_NAME))
    {
        let _ = migrate_storage_dir(&old_dir, &new_dir);
    }
}

/// `%APPDATA%\Petard\settings.json` on Windows (a sibling of eframe's `data\`); elsewhere it
/// sits inside the eframe storage directory.
fn settings_path() -> Option<PathBuf> {
    let dir = app_storage_dir(APP_NAME)?;
    let base = if dir.file_name().is_some_and(|n| n == "data") {
        dir.parent()?.to_path_buf()
    } else {
        dir
    };
    Some(base.join(settings::FILE_NAME))
}

/// `%APPDATA%\Petard\logs` on Windows, next to `settings.json`.
fn log_dir() -> Option<PathBuf> {
    Some(settings_path()?.parent()?.join("logs"))
}

/// What to do when wgpu cannot hand out the next frame. A lost surface is rebuilt instead of
/// skipped forever, which is how a dead swap chain would otherwise look like a frozen window.
fn surface_error_action(err: wgpu::SurfaceError) -> egui_wgpu::SurfaceErrorAction {
    match err {
        // Normal while minimized; the surface is reconfigured on the next resize.
        wgpu::SurfaceError::Outdated => egui_wgpu::SurfaceErrorAction::SkipFrame,
        wgpu::SurfaceError::Lost => {
            log::warn!("wgpu surface lost; recreating it");
            egui_wgpu::SurfaceErrorAction::RecreateSurface
        }
        other => {
            log::warn!("dropped frame: {other}");
            egui_wgpu::SurfaceErrorAction::SkipFrame
        }
    }
}

/// Native backend per platform: DX12 on Windows presents through DXGI (no WGL, no Vulkan ICD
/// interop), elsewhere wgpu's own primary set.
fn default_wgpu_backends() -> wgpu::Backends {
    if cfg!(target_os = "windows") {
        wgpu::Backends::DX12
    } else {
        wgpu::Backends::PRIMARY
    }
}

/// wgpu renderer options. Prefers the integrated GPU (it drives the laptop panel, and the shell
/// does not need the discrete one); `WGPU_BACKEND` and `WGPU_POWER_PREF` still override.
fn wgpu_options() -> egui_wgpu::WgpuConfiguration {
    let mut create_new = egui_wgpu::WgpuSetupCreateNew {
        power_preference: wgpu::PowerPreference::from_env()
            .unwrap_or(wgpu::PowerPreference::LowPower),
        ..Default::default()
    };
    create_new.instance_descriptor.backends =
        wgpu::Backends::from_env().unwrap_or_else(default_wgpu_backends);
    egui_wgpu::WgpuConfiguration {
        wgpu_setup: egui_wgpu::WgpuSetup::CreateNew(create_new),
        on_surface_error: Arc::new(surface_error_action),
        ..Default::default()
    }
}

/// Runs the desktop app; `main.rs` only calls this, so the e2e target can build the same app.
pub fn run() -> eframe::Result<()> {
    logging::init(log_dir());
    migrate_legacy_storage();
    // Next to settings.json, on this machine only: never in a workspace or mounted folder.
    human_key::init(settings_path().as_deref().and_then(Path::parent));
    let (settings, settings_notice) = SettingsStore::open(settings_path());
    let prefs = settings.get();
    endpoints::configure(prefs.connection.endpoints());
    let fresh_window =
        settings::fresh_window_requested(std::env::var("PETARD_UI_FRESH_WINDOW").ok().as_deref());
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size(MIN_WINDOW_PT)
            .with_title(APP_NAME)
            .with_decorations(false)
            .with_icon(brand::window_icon()),
        persist_window: prefs.layout.restore_window_geometry && !fresh_window,
        centered: fresh_window,
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: wgpu_options(),
        ..Default::default()
    };
    eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |cc| {
            Ok(Box::new(PetardApp::new(
                cc,
                settings,
                settings_notice,
                cli::from_env(),
            )))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_composer_names_the_fast_lane_only_while_a_turn_runs() {
        let status = |state: &str, lane: &str| -> HostStatus {
            serde_json::from_value(serde_json::json!({
                "status": state,
                "route": {
                    "lane": lane,
                    "fast_rounds": 2,
                    "handoff_reason": if lane == "handed_off" { Some("more than 2 rounds") } else { None },
                    "model": if lane == "fast" { "fast-m" } else { "primary-m" },
                },
            }))
            .unwrap()
        };
        let c = composer_controls(Some(&status("running", "fast")));
        assert_eq!(c.route_label, "Fast lane");
        assert!(c.route_note.contains("fast-m"));
        let c = composer_controls(Some(&status("running", "handed_off")));
        assert_eq!(c.route_label, "Switched to primary-m");
        assert!(
            c.route_note.contains("more than 2 rounds"),
            "{}",
            c.route_note
        );
        assert_eq!(
            composer_controls(Some(&status("idle", "handed_off"))).route_label,
            ""
        );
        assert_eq!(
            composer_controls(Some(&status("running", "primary"))).route_label,
            ""
        );
    }

    #[test]
    fn host_opened_projects_are_remembered_once() {
        let project = |id: &str| {
            Some(ProjectRef {
                id: id.into(),
                name: format!("{id}-name"),
            })
        };
        let p = |id: &str| HostView {
            polled: true,
            reachable: true,
            project: project(id),
        };
        let closed = HostView {
            polled: true,
            reachable: true,
            project: None,
        };
        let offline = HostView {
            polled: true,
            reachable: false,
            project: None,
        };
        let mut last = None;
        let unknown = |_: &str| false;
        // An agent's clone job opens p1: recorded once, not on every poll.
        assert_eq!(
            host_project_to_remember(&mut last, p("p1"), unknown),
            project("p1")
        );
        assert_eq!(host_project_to_remember(&mut last, p("p1"), unknown), None);
        // A failed poll is not a close: the user removed p1 meanwhile, it stays removed.
        assert_eq!(host_project_to_remember(&mut last, offline, unknown), None);
        assert_eq!(host_project_to_remember(&mut last, p("p1"), unknown), None);
        // Already listed (opened from the desktop flow): nothing to add.
        assert_eq!(host_project_to_remember(&mut last, p("p2"), |_| true), None);
        // Closed, then opened again: seen afresh.
        assert_eq!(host_project_to_remember(&mut last, closed, unknown), None);
        assert_eq!(
            host_project_to_remember(&mut last, p("p1"), unknown),
            project("p1")
        );
    }

    #[test]
    fn lost_wgpu_surface_is_recreated_not_skipped_forever() {
        assert!(matches!(
            surface_error_action(wgpu::SurfaceError::Lost),
            egui_wgpu::SurfaceErrorAction::RecreateSurface
        ));
        assert!(matches!(
            surface_error_action(wgpu::SurfaceError::Outdated),
            egui_wgpu::SurfaceErrorAction::SkipFrame
        ));
    }

    #[test]
    fn closed_toast_offers_reopen_and_removal_toast_offers_undo() {
        let closed = ("Closed demo.".to_string(), "p1".to_string());
        assert_eq!(
            toast_offer("Closed demo.", None, false, Some(&closed)),
            ToastOffer::Reopen("p1".into())
        );
        assert_eq!(ToastOffer::Reopen("p1".into()).label(), Some("Reopen"));
        assert_eq!(
            toast_offer("Saved.", None, false, Some(&closed)),
            ToastOffer::None,
            "a newer toast does not inherit the Reopen button"
        );
        let removed = "Removed demo from Recent projects.";
        assert_eq!(
            toast_offer(removed, Some(removed), true, Some(&closed)),
            ToastOffer::Undo
        );
        assert_eq!(
            toast_offer(removed, Some(removed), false, None),
            ToastOffer::None
        );
    }

    #[test]
    fn nav_auto_collapses_below_threshold() {
        assert!(!is_nav_collapsed(None, 1280.0));
        assert!(!is_nav_collapsed(None, NAV_AUTO_COLLAPSE_WIDTH));
        assert!(is_nav_collapsed(None, NAV_AUTO_COLLAPSE_WIDTH - 1.0));
    }

    #[test]
    fn nav_manual_preference_overrides_auto() {
        assert!(is_nav_collapsed(Some(true), 1600.0));
        assert!(!is_nav_collapsed(Some(false), 960.0));
    }

    #[test]
    fn nav_items_match_expected_labels() {
        let labels: Vec<&str> = icons::NAV.iter().map(|&(_, label)| label).collect();
        assert_eq!(
            labels,
            vec!["Agents", "Memory", "IR Graph", "Facts", "Console"]
        );
    }

    #[test]
    fn sidebar_renders_expanded_and_collapsed_without_settings_in_rail() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        theme::apply(&ctx, &t);

        for (collapsed, w) in [(false, NAV_WIDTH_EXPANDED), (true, NAV_WIDTH_COLLAPSED)] {
            let mut nav = NavId::IrGraph;
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(1280.0, 800.0),
                )),
                ..Default::default()
            };
            let out = ctx.run(raw, |ctx| {
                egui::SidePanel::left("nav_test")
                    .exact_width(w)
                    .resizable(false)
                    .show_separator_line(false)
                    .frame(
                        Frame::NONE
                            .fill(Color32::TRANSPARENT)
                            .inner_margin(egui::Margin::symmetric(10, 12)),
                    )
                    .show(ctx, |ui| {
                        if let Some(page) = draw_nav(ui, &t, nav, collapsed) {
                            nav = page;
                        }
                    });
            });
            assert!(!out.shapes.is_empty());
        }
    }

    #[test]
    fn ctrl_digits_and_ctrl_tab_switch_pages() {
        let ctx = egui::Context::default();
        let press = |key: egui::Key, modifiers: egui::Modifiers| egui::RawInput {
            modifiers,
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        };
        let run = |mut input: egui::RawInput, current: NavId| {
            // As in the app: Ctrl+Tab leaves the raw input before the pass.
            let tab = take_page_tab(&mut input.events);
            let mut out = None;
            let mut focus_moved = false;
            let _ = ctx.run(input, |ctx| {
                out = handle_page_shortcut(ctx, current, tab);
                focus_moved = ctx.input(|i| {
                    i.events.iter().any(|e| {
                        matches!(
                            e,
                            egui::Event::Key {
                                key: egui::Key::Tab,
                                ..
                            }
                        )
                    })
                });
            });
            assert!(!focus_moved, "Ctrl+Tab must not reach egui's focus pass");
            out
        };
        let ctrl = egui::Modifiers::COMMAND;
        let ctrl_shift = egui::Modifiers::COMMAND | egui::Modifiers::SHIFT;
        // Ctrl+N follows the sidebar order.
        for (n, (page, _)) in icons::NAV.iter().enumerate() {
            let key = egui::Key::from_name(&(n + 1).to_string()).unwrap();
            assert_eq!(run(press(key, ctrl), NavId::Agents), Some(*page));
        }
        // Ctrl+Tab wraps from the last page to the first; Ctrl+Shift+Tab goes back.
        let first = icons::NAV[0].0;
        let last = icons::NAV[icons::NAV.len() - 1].0;
        assert_eq!(run(press(egui::Key::Tab, ctrl), last), Some(first));
        assert_eq!(run(press(egui::Key::Tab, ctrl_shift), first), Some(last));
        // Plain digits and Alt chords are not page keys.
        let none = egui::Modifiers::NONE;
        assert_eq!(run(press(egui::Key::Num1, none), NavId::Agents), None);
        let ctrl_alt = egui::Modifiers::COMMAND | egui::Modifiers::ALT;
        assert_eq!(run(press(egui::Key::Num1, ctrl_alt), NavId::Agents), None);
    }

    #[test]
    fn ctrl_l_focuses_the_composer_even_while_typing() {
        let ctx = egui::Context::default();
        let press = |modifiers: egui::Modifiers| egui::RawInput {
            modifiers,
            events: vec![egui::Event::Key {
                key: egui::Key::L,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        };
        let mut fired = false;
        let _ = ctx.run(press(egui::Modifiers::COMMAND), |ctx| {
            fired = handle_focus_composer_shortcut(ctx);
        });
        assert!(fired);
        // Another text field holds focus: still jumps.
        let mut draft = String::new();
        let mut fired = false;
        let _ = ctx.run(press(egui::Modifiers::COMMAND), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.text_edit_singleline(&mut draft).request_focus();
            });
            fired = handle_focus_composer_shortcut(ctx);
        });
        assert!(fired);
        // Plain L (the IR Graph lock key) and Ctrl+Shift+L do not.
        for m in [
            egui::Modifiers::NONE,
            egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
        ] {
            let mut fired = false;
            let _ = ctx.run(press(m), |ctx| fired = handle_focus_composer_shortcut(ctx));
            assert!(!fired, "{m:?}");
        }
    }

    #[test]
    fn ctrl_b_toggles_sidebar_and_is_suppressed_while_typing() {
        let ctx = egui::Context::default();
        let mut pref: Option<bool> = None;

        let ctrl_b_input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(1280.0, 800.0),
            )),
            modifiers: egui::Modifiers::COMMAND,
            events: vec![egui::Event::Key {
                key: egui::Key::B,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            }],
            ..Default::default()
        };

        // Outside any text input: Ctrl+B collapses the expanded sidebar.
        let mut fired = false;
        let _ = ctx.run(ctrl_b_input(), |ctx| {
            fired = handle_sidebar_shortcut(ctx, false, &mut pref);
        });
        assert!(fired);
        assert_eq!(pref, Some(true));

        // While a TextEdit has keyboard focus: Ctrl+B must be suppressed.
        let mut draft = String::new();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(1280.0, 800.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let resp = ui.text_edit_singleline(&mut draft);
                    resp.request_focus();
                });
            },
        );
        let mut fired_while_typing = true;
        let _ = ctx.run(ctrl_b_input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = ui.text_edit_singleline(&mut draft);
            });
            fired_while_typing = handle_sidebar_shortcut(ctx, true, &mut pref);
        });
        assert!(!fired_while_typing);
        assert_eq!(pref, Some(true));
    }

    #[test]
    fn selected_nav_pill_mesh_interpolates_left_to_right_gradient() {
        let rect = egui::Rect::from_min_size(egui::pos2(10.0, 12.0), Vec2::new(160.0, 48.0));
        let mesh = build_gradient_rounded_pill_mesh(
            rect,
            10.0,
            1.15,
            NAV_ITEM_SELECTED_FILL_LEFT,
            NAV_ITEM_SELECTED_FILL_RIGHT,
            NAV_ITEM_SELECTED_BORDER_LEFT,
            NAV_ITEM_SELECTED_BORDER_RIGHT,
        );
        assert!(!mesh.vertices.is_empty());
        assert!(!mesh.indices.is_empty());
        assert_eq!(mesh.indices.len() % 3, 0);

        // Opaque border vertices on the far left must be brighter purple than far right.
        let left_border = mesh
            .vertices
            .iter()
            .filter(|v| v.color.a() == 255 && (v.pos.x - rect.left()).abs() < 0.2)
            .map(|v| v.color)
            .next()
            .expect("left border vertex");
        let right_border = mesh
            .vertices
            .iter()
            .filter(|v| v.color.a() == 255 && (v.pos.x - rect.right()).abs() < 0.2)
            .map(|v| v.color)
            .next()
            .expect("right border vertex");
        assert_eq!(left_border, NAV_ITEM_SELECTED_BORDER_LEFT);
        assert_eq!(right_border, NAV_ITEM_SELECTED_BORDER_RIGHT);
        assert!(left_border.b() > right_border.b());
    }

    #[test]
    fn review_toggle_collapses_and_reopens_and_ctrl_alt_b_fires() {
        let mut rv = ReviewViewState::default();
        assert_ne!(rv.dock.mode, ReviewMode::Collapsed);
        toggle_review_pane(&mut rv);
        assert_eq!(rv.dock.mode, ReviewMode::Collapsed);
        toggle_review_pane(&mut rv);
        assert_ne!(rv.dock.mode, ReviewMode::Collapsed);

        let ctx = egui::Context::default();
        let mods = egui::Modifiers::COMMAND | egui::Modifiers::ALT;
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(1280.0, 800.0),
            )),
            modifiers: mods,
            events: vec![egui::Event::Key {
                key: egui::Key::B,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: mods,
            }],
            ..Default::default()
        };
        let mut fired = false;
        let _ = ctx.run(raw, |ctx| {
            fired = handle_review_toggle_shortcut(ctx);
        });
        assert!(fired);
    }

    #[test]
    fn app_name_is_petard_not_petard_ide() {
        assert_eq!(APP_NAME, "Petard");
        assert!(!APP_NAME.contains("IDE"));
        assert_eq!(LEGACY_APP_NAME, "Petard IDE");
    }

    #[test]
    fn windows_subsystem_attribute_hides_console_outside_tests() {
        let src = include_str!("main.rs");
        assert!(
            src.contains(
                r#"#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]"#
            ),
            "main.rs must suppress the Windows console window in non-test builds"
        );
    }

    #[test]
    fn extract_live_target_labels_skips_reset_and_exited_processes() {
        let graph: ir_graph::feed::IrGraphDto = serde_json::from_value(serde_json::json!({
            "version": 1,
            "nodes": [
                {
                    "id": "process:60",
                    "kind": "process",
                    "label": "process:60",
                    "props": { "pid": 60, "binary": "/usr/local/bin/hello", "state": "reset", "live": false }
                },
                {
                    "id": "process:63",
                    "kind": "process",
                    "label": "process:63",
                    "props": { "pid": 63, "binary": "/usr/local/bin/hello", "state": "exited", "live": true }
                },
                {
                    "id": "process:70",
                    "kind": "process",
                    "label": "process:70",
                    "props": { "pid": 70, "binary": "/usr/local/bin/hello", "state": "stopped", "live": true }
                }
            ],
            "edges": []
        }))
        .expect("parse graph");
        let feed = IrFeedState {
            graph: Some(graph),
            ..Default::default()
        };
        assert_eq!(extract_live_target_labels(&feed), vec!["pid 70 hello"]);
    }

    #[test]
    fn legacy_storage_migration_copies_once_and_never_overwrites_existing() {
        let base = std::env::temp_dir().join(format!(
            "petard-storage-migration-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let old_dir = base.join("Petard IDE");
        let new_dir = base.join("Petard");

        // Missing old dir is a clean no-op.
        assert!(!migrate_storage_dir(&old_dir, &new_dir).expect("noop"));
        assert!(!new_dir.exists());

        // Populate legacy storage and migrate.
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::write(old_dir.join("app.ron"), "mode: expanded").unwrap();
        assert!(migrate_storage_dir(&old_dir, &new_dir).expect("migrate"));
        assert_eq!(
            std::fs::read_to_string(new_dir.join("app.ron")).unwrap(),
            "mode: expanded"
        );

        // Once new storage exists, later runs never overwrite user's updated settings.
        std::fs::write(new_dir.join("app.ron"), "mode: docked").unwrap();
        assert!(!migrate_storage_dir(&old_dir, &new_dir).expect("skip existing"));
        assert_eq!(
            std::fs::read_to_string(new_dir.join("app.ron")).unwrap(),
            "mode: docked"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    fn recording_fetcher<'a>(
        calls: &'a Mutex<Vec<String>>,
        answer: impl Fn(&str) -> Result<serde_json::Value, FetchError> + 'a,
    ) -> impl Fn(&str, Duration) -> Result<serde_json::Value, FetchError> + 'a {
        move |url, _| {
            calls.lock().unwrap().push(url.to_string());
            answer(url)
        }
    }

    #[test]
    fn fallback_off_means_ping_host_never_calls_7420() {
        let calls = Mutex::new(Vec::new());
        let down = recording_fetcher(&calls, |_| Err(FetchError::Unreachable("refused".into())));
        let (snap, raw) = ping_host_with(&Endpoints::default(), &down);
        assert!(raw.is_none());
        assert_eq!(snap.error.as_deref(), Some("unreachable (127.0.0.1:7410)"));
        let seen = calls.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![
                "http://127.0.0.1:7410/health".to_string(),
                "http://127.0.0.1:7410/api/host/status".to_string(),
            ]
        );

        calls.lock().unwrap().clear();
        let with_host = Endpoints::new(endpoints::DEFAULT_SURFACE, Some(endpoints::DEFAULT_HOST));
        let host_only = recording_fetcher(&calls, |url| {
            if url.contains(":7420") {
                Ok(serde_json::json!({ "status": "idle", "session_id": "host-1" }))
            } else {
                Err(FetchError::Unreachable("refused".into()))
            }
        });
        let (snap, raw) = ping_host_with(&with_host, &host_only);
        assert!(raw.is_some());
        assert_eq!(snap.source, "host 127.0.0.1:7420");
        assert!(calls
            .lock()
            .unwrap()
            .iter()
            .any(|u| u == "http://127.0.0.1:7420/status"));
    }

    #[test]
    fn health_and_status_versions_parse_into_the_snapshot() {
        let calls = Mutex::new(Vec::new());
        let live = recording_fetcher(&calls, |url| {
            Ok(if url.ends_with("/health") {
                serde_json::json!({
                    "ok": true, "host_guard": "on",
                    "version": "0.1.0", "sandbox_backend": "strong-docker"
                })
            } else {
                serde_json::json!({ "status": "idle", "version": "0.1.0", "run": {} })
            })
        });
        let (snap, _) = ping_host_with(&Endpoints::default(), &live);
        assert!(snap.error.is_none());
        assert_eq!(snap.source, "surface 127.0.0.1:7410");
        assert_eq!(snap.health_host_guard.as_deref(), Some("on"));
        assert_eq!(snap.health_version.as_deref(), Some("0.1.0"));
        assert_eq!(
            snap.health_sandbox_backend.as_deref(),
            Some("strong-docker")
        );
        assert!(snap.surface_latency_ms.is_some());
        assert_eq!(snap.host.expect("host").version, "0.1.0");

        let old_stack = parse_health(&serde_json::json!({ "ok": true, "host_guard": "off" }));
        assert_eq!(
            old_stack,
            SurfaceHealth {
                host_guard: Some("off".into()),
                version: None,
                sandbox_backend: None,
                human_key: None,
            }
        );
        assert_eq!(
            parse_health(&serde_json::json!({ "version": " " })).version,
            None
        );
    }

    #[test]
    fn a_project_switch_in_place_keeps_the_page() {
        assert_eq!(
            enter_nav(Some(NavId::Agents), None, StartPage::IrGraph),
            NavId::Agents,
            "the sandbox switching projects mid-turn does not leave Agents"
        );
        assert_eq!(
            enter_nav(Some(NavId::Memory), Some("console"), StartPage::IrGraph),
            NavId::Memory
        );
        assert_eq!(enter_nav(None, None, StartPage::IrGraph), NavId::IrGraph);
        assert_eq!(
            enter_nav(None, Some("agents"), StartPage::IrGraph),
            NavId::Agents
        );
    }

    #[test]
    fn env_nav_overrides_saved_start_page() {
        assert_eq!(resolve_start_nav(None, StartPage::Console), NavId::Console);
        assert_eq!(resolve_start_nav(None, StartPage::IrGraph), NavId::IrGraph);
        assert_eq!(
            resolve_start_nav(Some("agents"), StartPage::Console),
            NavId::Agents
        );
        assert_eq!(
            resolve_start_nav(Some(" Console "), StartPage::IrGraph),
            NavId::Console
        );
        assert_eq!(
            resolve_start_nav(Some("bogus"), StartPage::Agents),
            NavId::Agents
        );
        assert_eq!(
            resolve_start_nav(Some("ir"), StartPage::Agents),
            NavId::IrGraph
        );
    }

    #[test]
    fn settings_file_lives_beside_eframe_storage() {
        if let Some(path) = settings_path() {
            assert_eq!(path.file_name().unwrap(), settings::FILE_NAME);
            if cfg!(windows) {
                assert!(path.parent().unwrap().ends_with(APP_NAME));
            }
        }
    }

    #[test]
    fn resolve_project_workspace_root_maps_sandbox_paths_onto_host_mount() {
        let base = std::env::temp_dir().join(format!("petard_ws_root_{}", std::process::id()));
        let proj = base.join("projects").join("p-demo");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&proj).unwrap();

        assert_eq!(
            resolve_project_workspace_root(
                Some(&base),
                Some("/workspace/projects/p-demo"),
                "p-demo"
            ),
            Some(proj.clone())
        );
        assert_eq!(
            resolve_project_workspace_root(Some(&base), None, "p-demo"),
            Some(proj.clone())
        );
        assert_eq!(
            resolve_project_workspace_root(None, Some(proj.to_str().unwrap()), "p-demo"),
            Some(proj)
        );
        assert_eq!(
            resolve_project_workspace_root(
                Some(&base),
                Some("/workspace/projects/missing"),
                "missing"
            ),
            None
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn spawn_open_request_worker_never_blocks_ui_thread_and_wakes_status_poller() {
        use std::sync::mpsc;

        let ctx = egui::Context::default();
        let slot: OpenSlot = Arc::new(Mutex::new(None));
        let review_dirty = Arc::new(AtomicBool::new(false));
        let chat_dirty = Arc::new(AtomicBool::new(false));
        let status_wake = Arc::new(AtomicBool::new(false));

        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let t0 = Instant::now();
        spawn_open_request_worker(
            ctx.clone(),
            "p-slow".into(),
            Arc::clone(&slot),
            Arc::clone(&review_dirty),
            Arc::clone(&chat_dirty),
            Arc::clone(&status_wake),
            move |_id| {
                let _ = started_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
                Ok(())
            },
        );
        // Must return immediately while the worker is still blocked on the simulated HTTP call.
        assert!(
            t0.elapsed() < Duration::from_millis(100),
            "spawn_open_request_worker blocked caller for {:?}",
            t0.elapsed()
        );
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker started");
        assert!(slot.lock().unwrap().is_none(), "still inflight");

        // UI frames can still run smoothly while the open worker is in flight.
        let frame_out = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.label("responsive");
            });
        });
        assert!(!frame_out.shapes.is_empty());

        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while slot.lock().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let result = slot.lock().unwrap().take().expect("worker result");
        assert_eq!(result.0, "p-slow");
        assert!(result.1.is_ok());
        assert!(review_dirty.load(std::sync::atomic::Ordering::Acquire));
        assert!(chat_dirty.load(std::sync::atomic::Ordering::Acquire));
        assert!(status_wake.load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn spawn_enter_workspace_worker_persists_recents_and_builds_workspace_off_thread() {
        let base = std::env::temp_dir().join(format!("petard_enter_ws_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let recents_path = base.join("recents.json");
        let body = "{\"version\":1,\"recent_projects\":[]}\n".to_string();

        let ctx = egui::Context::default();
        let slot: EnterSlot = Arc::new(Mutex::new(None));
        let project = ProjectRef {
            id: "p-enter".into(),
            name: "enter-demo".into(),
        };
        let handle = spawn_enter_workspace_worker(
            ctx,
            project.clone(),
            NavId::Agents,
            UiSettings::default(),
            Some(entry::recents::RecentsSnapshot {
                path: recents_path.clone(),
                body: body.clone(),
                generation: u64::MAX - 1,
            }),
            7,
            true,
            Some("r-enter".into()),
            Arc::clone(&slot),
        )
        .expect("spawn enter worker");
        handle.join().expect("enter worker finished");

        let res = slot.lock().unwrap().take().expect("enter result");
        assert_eq!(res.seq, 7);
        assert!(res.from_flow);
        assert!(res.save_error.is_none());
        assert_eq!(res.workspace.project, project);
        // The draft is applied on the UI thread when the result is accepted, not in the worker.
        assert!(res.workspace.chat_draft.is_empty());
        assert_eq!(res.recent_id.as_deref(), Some("r-enter"));
        assert_eq!(std::fs::read_to_string(&recents_path).unwrap(), body);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sleep_poller_or_wake_returns_promptly_when_woken() {
        let wake = Arc::new(AtomicBool::new(false));
        let wake_t = Arc::clone(&wake);
        let gen = endpoints::generation();
        let t0 = Instant::now();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            wake_t.store(true, std::sync::atomic::Ordering::Release);
        });
        assert!(sleep_poller_or_wake(Duration::from_secs(2), gen, &wake));
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "poller wake took {:?}",
            t0.elapsed()
        );
    }
    #[test]
    fn the_toast_only_carries_undo_and_reopen() {
        // #984: errors and notices go to the bottom-bar activity feed; the floating toast is
        // kept only for the two messages that carry a button.
        // The app is in lib.rs since #989 (main.rs is the entry stub).
        let code = include_str!("lib.rs").split("#[cfg(test)]").next().unwrap();
        assert!(
            code.contains("fn save_recents_to_feed"),
            "scanned the app source"
        );
        let lines: Vec<&str> = code.lines().collect();
        for (i, l) in lines.iter().enumerate() {
            if l.contains("self.toast = Some(") || l.contains("toast: (") {
                let near = lines[i.saturating_sub(2)..i].join("\n");
                assert!(
                    near.contains("undo_toast = Some") || near.contains("reopen_toast = Some"),
                    "lib.rs:{}: a toast without Undo or Reopen: {}",
                    i + 1,
                    l.trim()
                );
            }
        }
    }
    #[test]
    fn facts_start_page_opens_facts() {
        assert_eq!(resolve_start_nav(None, StartPage::Facts), NavId::Facts);
        assert_eq!(
            resolve_start_nav(Some("console"), StartPage::Facts),
            NavId::Console
        );
    }

    #[test]
    fn a_failed_recents_save_posts_a_bottom_bar_error() {
        let dir = std::env::temp_dir().join(format!("petard-recents-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(entry::recents::FILE_NAME);
        let (recents, _) = entry::recents::Recents::load(Some(path.clone()));
        // A folder where the file goes: the final rename fails.
        std::fs::create_dir_all(&path).unwrap();
        let ctx = egui::Context::default();
        save_recents_to_feed(&ctx, &recents);
        let errors: Vec<_> = activity::recent(&ctx)
            .into_iter()
            .filter(|a| a.kind == activity::ActivityKind::Error)
            .collect();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].text.starts_with("Could not save recent projects"));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn min_window_size_is_resent_when_zoom_changes() {
        let big = Some(Vec2::new(2560.0, 1440.0));
        let at_1 = min_window_target(1.0, big);
        assert!(matches!(
            min_size_command(None, at_1),
            Some(egui::ViewportCommand::MinInnerSize(s)) if s == Vec2::new(760.0, 600.0)
        ));
        assert!(min_size_command(Some(at_1), at_1).is_none());
        // A zoom change on a large monitor keeps 760x600 pt (more logical px): unchanged
        // in points, so nothing new to send; a smaller monitor changes the target.
        assert_eq!(
            min_window_target(1.5, big.map(|m| m / 1.5)),
            Vec2::new(760.0, 600.0)
        );
        let small = min_window_target(1.5, Some(Vec2::new(1280.0, 720.0) / 1.5));
        assert!(min_size_command(Some(at_1), small).is_some());
    }

    /// #984 review: 1.5x on a 1080p laptop at 150 % OS scale (about 1280x720 logical px)
    /// must not ask for a window taller than the screen.
    #[test]
    fn min_window_is_clamped_to_the_monitor() {
        for zoom in [1.0_f32, 1.25, 1.5] {
            for monitor_px in [
                Vec2::new(1280.0, 720.0),
                Vec2::new(1366.0, 768.0),
                Vec2::new(800.0, 600.0),
                Vec2::new(1920.0, 1080.0),
            ] {
                let monitor_pt = monitor_px / zoom;
                let target = min_window_target(zoom, Some(monitor_pt));
                let px = target * zoom;
                let pre_pr = Vec2::new(760.0, 600.0);
                // Fits the monitor with the margin, unless the pre-PR minimum itself
                // does not; never above the pre-PR minimum then.
                for (got, room, old) in [
                    (px.x, monitor_px.x - MIN_WINDOW_MARGIN_PT * zoom, pre_pr.x),
                    (px.y, monitor_px.y - MIN_WINDOW_MARGIN_PT * zoom, pre_pr.y),
                ] {
                    assert!(
                        got <= room.max(old) + 0.5,
                        "zoom {zoom} monitor {monitor_px:?}: {px:?}"
                    );
                    assert!(
                        got >= old.min(760.0 * zoom) - 0.5,
                        "{zoom} {monitor_px:?}: {px:?}"
                    );
                }
                assert!(target.x <= 760.0 + 0.01 && target.y <= 600.0 + 0.01);
            }
        }
        // 1.5x on 1280x720 px: height can't fit 600 pt, so it stays at 600 logical px.
        let t = min_window_target(1.5, Some(Vec2::new(1280.0, 720.0) / 1.5));
        assert!((t.y * 1.5 - 600.0).abs() < 0.5, "{t:?}");
        // Unknown monitor: the pre-PR 760x600 logical px.
        assert_eq!(
            min_window_target(1.25, None) * 1.25,
            Vec2::new(760.0, 600.0)
        );
    }
}
