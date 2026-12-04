// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! App-level screen and overlay state machine.
//!
//! Pure: events plus `GuardFacts` in, `Effect`s out. No egui painting and no HTTP, so every
//! transition is unit-tested. `main.rs` keeps a `WorkspaceUi` alive exactly while the screen is
//! `Workspace`, building it on `Effect::EnterWorkspace` and dropping it on `LeaveWorkspace`.

use crate::close_guard::{self, CloseRequest, GuardChoice, GuardFacts, GuardKind};
use crate::transport::StopTargetOption;
use std::time::{Duration, Instant};

/// Longest wait for the first host status poll before showing Entry.
pub const BOOT_TIMEOUT: Duration = Duration::from_millis(1500);
/// Longest wait for a requested project to show up in host status.
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(30);
/// Limit for the local "Preparing workspace" step once the host already has the project.
pub const ENTER_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest wait for a guard Stop before offering "anyway".
pub const STOP_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchIntent {
    pub force_entry: bool,
    pub project: Option<String>,
    pub open: Option<String>,
    /// Problems with the command line, shown once as a toast.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRef {
    pub id: String,
    pub name: String,
}

impl ProjectRef {
    pub fn display_name(&self) -> &str {
        if self.name.is_empty() {
            &self.id
        } else {
            &self.name
        }
    }
}

/// What the latest status poll says about the host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostView {
    pub polled: bool,
    pub reachable: bool,
    pub project: Option<ProjectRef>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Screen {
    Booting { since: Instant },
    Entry,
    Workspace { project: ProjectRef },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardPhase {
    Asking,
    Stopping { since: Instant },
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardSession {
    pub kind: GuardKind,
    pub facts: GuardFacts,
    pub choice: GuardChoice,
    pub phase: GuardPhase,
    /// Move keyboard focus to `Cancel` on the next painted frame.
    pub focus_cancel: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenPhase {
    /// HTTP open/create request is in flight on a worker thread.
    RequestingOpen,
    /// Host accepted the request; waiting for host status poll to report the active project.
    WaitingForHost,
    /// Host has the project active; preparing local workspace UI and persisting recents off-thread.
    EnteringWorkspace,
}

impl OpenPhase {
    pub fn label(self) -> &'static str {
        match self {
            Self::RequestingOpen => "Connecting to sandbox",
            Self::WaitingForHost => "Opening project",
            Self::EnteringWorkspace => "Preparing workspace",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenProgress {
    pub phase: OpenPhase,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
}

impl OpenProgress {
    pub fn new(phase: OpenPhase, project_id: Option<String>, project_name: Option<String>) -> Self {
        Self {
            phase,
            project_id: project_id.filter(|s| !s.is_empty()),
            project_name: project_name.filter(|s| !s.is_empty()),
        }
    }

    pub fn entering(project: &ProjectRef) -> Self {
        Self::new(
            OpenPhase::EnteringWorkspace,
            Some(project.id.clone()),
            Some(project.display_name().to_string()),
        )
    }

    pub fn display_name(&self) -> Option<&str> {
        self.project_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(self.project_id.as_deref().filter(|s| !s.is_empty()))
    }

    pub fn phase_label(&self) -> &'static str {
        self.phase.label()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    None,
    /// Waiting for a requested project to appear and finish entering workspace; `previous` is
    /// the host project id at request. With a `target` only that project ends the wait (Open
    /// Recent); without one any new project does (New Project).
    ///
    /// Esc policy: while `Opening` is active, plain Esc does not cancel an in-flight open or
    /// workspace handoff because the sandbox request cannot be safely rolled back mid-flight.
    Opening {
        since: Instant,
        previous: Option<String>,
        target: Option<String>,
        progress: OpenProgress,
    },
    Closing(GuardSession),
    Exiting(GuardSession),
}

/// Derived, non-modal notices; never change the screen on their own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Banner {
    /// Entry while the sandbox already has a project open.
    HostHasProject(ProjectRef),
    /// Workspace whose project is no longer open on the host.
    ProjectVanished(ProjectRef),
    /// Workspace while another client switched the host to a different project.
    ProjectSwitched(ProjectRef),
}

/// What a create request builds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectSpec {
    /// Empty sandbox project (`kind: "chat"`).
    Chat { name: String, toolchain: String },
    /// Folder under `./workspace/`, opened in place (`kind: "local"`, workspace-relative).
    Local {
        name: String,
        source: String,
        toolchain: String,
    },
    /// Folder outside `./workspace/`, packed and sent to `POST /api/project/upload`.
    Import {
        name: String,
        path: std::path::PathBuf,
        toolchain: String,
    },
    /// HTTPS repository cloned by an async host job (`kind: "clone"` or `"github"`). Never
    /// carries credentials; those travel beside the spec and are wiped after one request.
    Clone {
        kind: String,
        name: String,
        source: String,
        branch: Option<String>,
        depth: u32,
        toolchain: String,
    },
}

impl ProjectSpec {
    pub fn name(&self) -> &str {
        match self {
            Self::Chat { name, .. }
            | Self::Local { name, .. }
            | Self::Import { name, .. }
            | Self::Clone { name, .. } => name,
        }
    }

    #[cfg(test)]
    pub fn sandbox() -> Self {
        Self::Chat {
            name: "sandbox".into(),
            toolchain: "none".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Poll {
        host: HostView,
        self_initiated: bool,
    },
    Tick,
    /// Enter the project the host already has open (Entry banner `Open it`, Workspace `Follow`).
    OpenActive,
    /// Create a project (New Project and Open Project sheets). From Workspace the project is
    /// closed through the guard first, and the create request waits for the close to finish.
    NewProject(ProjectSpec),
    /// Open a sandbox project by id (Recent Projects, `Open Recent`). From Workspace the current
    /// project is closed through the guard first.
    OpenProject(String),
    /// Same as `OpenProject`, carrying a known display name for immediate loading feedback.
    OpenProjectWithName {
        id: String,
        name: String,
    },
    /// `POST /api/project/open` succeeded on the worker; waiting for host status to confirm.
    OpenAccepted(String),
    /// `POST /api/project` or upload succeeded on the worker; waiting for host status to confirm.
    CreateAccepted,
    /// Deferred/off-thread workspace construction finished; switch screen to `Workspace`.
    WorkspaceReady(ProjectRef),
    OpenFailed(String),
    BackToStart,
    /// Titlebar menu and `Ctrl+Shift+W`.
    CloseProject,
    /// Result of `Effect::CloseRequest`.
    CloseFinished(Result<(), String>),
    WindowCloseRequested,
    GuardChoose(GuardChoice),
    GuardConfirm,
    GuardCancel,
    StopFinished(Result<(), String>),
    ForceProceed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Build a fresh `WorkspaceUi` for this project (dropping any previous one).
    EnterWorkspace(ProjectRef),
    /// Drop the `WorkspaceUi` and all per-project state.
    LeaveWorkspace,
    /// `POST /api/project` or the zip upload; failures come back as `Event::OpenFailed`.
    CreateProject(ProjectSpec),
    /// `POST /api/project/open`; failures come back as `Event::OpenFailed`.
    OpenProject(String),
    /// `POST /api/project/close`; the caller reports back with `Event::CloseFinished`.
    CloseRequest(CloseRequest),
    /// `ViewportCommand::CancelClose` for this frame's close request.
    CancelClose,
    /// `ViewportCommand::Close`; the next close request passes the guard.
    SendClose,
    Stop(StopTargetOption),
    Toast(String),
    /// The `Closed <name>.` toast, offering to reopen `project_id`.
    ClosedToast {
        message: String,
        project_id: String,
    },
}

#[derive(Debug, Clone)]
pub struct AppState {
    pub screen: Screen,
    pub overlay: Overlay,
    pub host: HostView,
    intent: LaunchIntent,
    exit_confirmed: bool,
    /// Project whose close request is in flight.
    close_inflight: Option<ProjectRef>,
    /// Hides the Entry `Open it` banner for a just-closed project until a poll stops showing it.
    closed_id: Option<String>,
    /// Project action from Workspace, waiting for its close to finish.
    after_close: Option<AfterClose>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AfterClose {
    NewProject(ProjectSpec),
    Open { id: String, name: Option<String> },
}

impl AppState {
    pub fn new(intent: LaunchIntent, now: Instant) -> Self {
        Self {
            screen: Screen::Booting { since: now },
            overlay: Overlay::None,
            host: HostView::default(),
            intent,
            exit_confirmed: false,
            close_inflight: None,
            closed_id: None,
            after_close: None,
        }
    }

    /// A close request is in flight; project actions wait for it.
    pub fn closing(&self) -> bool {
        self.close_inflight.is_some()
    }

    pub fn intent(&self) -> &LaunchIntent {
        &self.intent
    }

    pub fn is_workspace(&self) -> bool {
        matches!(self.screen, Screen::Workspace { .. })
    }

    pub fn is_opening(&self) -> bool {
        matches!(self.overlay, Overlay::Opening { .. })
    }

    pub fn open_progress(&self) -> Option<&OpenProgress> {
        match &self.overlay {
            Overlay::Opening { progress, .. } => Some(progress),
            _ => None,
        }
    }

    pub fn workspace_project(&self) -> Option<&ProjectRef> {
        match &self.screen {
            Screen::Workspace { project } => Some(project),
            _ => None,
        }
    }

    /// A modal overlay (guard dialog) owns the keyboard this frame.
    pub fn modal_overlay(&self) -> bool {
        matches!(self.overlay, Overlay::Closing(_) | Overlay::Exiting(_))
    }

    pub fn guard_session(&self) -> Option<&GuardSession> {
        match &self.overlay {
            Overlay::Closing(s) | Overlay::Exiting(s) => Some(s),
            _ => None,
        }
    }

    pub fn guard_session_mut(&mut self) -> Option<&mut GuardSession> {
        match &mut self.overlay {
            Overlay::Closing(s) | Overlay::Exiting(s) => Some(s),
            _ => None,
        }
    }

    pub fn banner(&self) -> Option<Banner> {
        if !self.host.polled || !self.host.reachable {
            return None;
        }
        match &self.screen {
            Screen::Booting { .. } => None,
            Screen::Entry => {
                if matches!(self.overlay, Overlay::Opening { .. }) {
                    return None;
                }
                self.host
                    .project
                    .clone()
                    .filter(|p| self.closed_id.as_deref() != Some(p.id.as_str()))
                    .map(Banner::HostHasProject)
            }
            Screen::Workspace { project } => match &self.host.project {
                None => Some(Banner::ProjectVanished(project.clone())),
                Some(p) if p.id != project.id => Some(Banner::ProjectSwitched(p.clone())),
                Some(_) => None,
            },
        }
    }

    pub fn handle(&mut self, event: Event, now: Instant, facts: &GuardFacts) -> Vec<Effect> {
        match event {
            Event::Poll {
                host,
                self_initiated,
            } => self.on_poll(host, self_initiated, now),
            Event::Tick => self.on_tick(now),
            Event::OpenActive => self.on_open_active(now),
            Event::NewProject(spec) => self.on_new_project(spec, now, facts),
            Event::OpenProject(id) => self.on_open_project(id, None, now, facts),
            Event::OpenProjectWithName { id, name } => {
                self.on_open_project(id, Some(name), now, facts)
            }
            Event::OpenAccepted(id) => self.on_open_accepted(&id, now),
            Event::CreateAccepted => self.on_create_accepted(now),
            Event::WorkspaceReady(project) => self.on_workspace_ready(project),
            Event::OpenFailed(err) => {
                // Once the host reports the project, a late open error is stale: keep preparing.
                let entering = matches!(
                    &self.overlay,
                    Overlay::Opening { progress, .. } if progress.phase == OpenPhase::EnteringWorkspace
                );
                if entering {
                    Vec::new()
                } else if matches!(self.overlay, Overlay::Opening { .. }) {
                    self.overlay = Overlay::None;
                    vec![Effect::Toast(err)]
                } else {
                    Vec::new()
                }
            }
            Event::BackToStart => {
                if self.is_workspace() && self.overlay == Overlay::None {
                    self.screen = Screen::Entry;
                    vec![Effect::LeaveWorkspace]
                } else {
                    Vec::new()
                }
            }
            Event::CloseProject => self.on_close_project(facts),
            Event::CloseFinished(result) => self.on_close_finished(result, now),
            Event::WindowCloseRequested => self.on_window_close(facts),
            Event::GuardChoose(choice) => {
                if let Some(s) = self.guard_session_mut() {
                    if s.phase == GuardPhase::Asking
                        && close_guard::options(s.kind, &s.facts).contains(&choice)
                    {
                        s.choice = choice;
                    }
                }
                Vec::new()
            }
            Event::GuardConfirm => self.on_guard_confirm(now, facts),
            Event::GuardCancel => {
                if self.guard_session().is_some() {
                    self.overlay = Overlay::None;
                    self.after_close = None;
                }
                Vec::new()
            }
            Event::StopFinished(result) => self.on_stop_finished(result),
            Event::ForceProceed => match self.guard_session() {
                Some(s) if matches!(s.phase, GuardPhase::Failed(_)) => {
                    let kind = s.kind;
                    self.proceed(kind)
                }
                _ => Vec::new(),
            },
        }
    }

    fn on_poll(&mut self, host: HostView, self_initiated: bool, now: Instant) -> Vec<Effect> {
        self.host = host;
        if self.host.polled
            && self.host.project.as_ref().map(|p| p.id.as_str()) != self.closed_id.as_deref()
        {
            self.closed_id = None;
        }
        match &self.screen {
            Screen::Booting { .. } if self.host.polled && self.overlay == Overlay::None => {
                self.route_boot(now)
            }
            Screen::Booting { .. } | Screen::Entry => self.check_opening(now),
            Screen::Workspace { project } => {
                let switched = self
                    .host
                    .project
                    .as_ref()
                    .filter(|p| p.id != project.id)
                    .cloned();
                match switched {
                    Some(p) if self_initiated && self.overlay == Overlay::None => {
                        self.begin_enter_workspace(p, now)
                    }
                    _ => Vec::new(),
                }
            }
        }
    }

    fn on_tick(&mut self, now: Instant) -> Vec<Effect> {
        if let Screen::Booting { since } = self.screen {
            if self.overlay == Overlay::None {
                if now.duration_since(since) >= BOOT_TIMEOUT {
                    self.screen = Screen::Entry;
                }
                return Vec::new();
            }
        }
        match &mut self.overlay {
            // The host already has the project: only the local workspace build is pending, so
            // the sandbox timeout and its message do not apply. A late `WorkspaceReady` for the
            // host's project still enters it (see `on_workspace_ready`).
            Overlay::Opening {
                since, progress, ..
            } if progress.phase == OpenPhase::EnteringWorkspace => {
                if now.duration_since(*since) < ENTER_TIMEOUT {
                    return Vec::new();
                }
                self.overlay = Overlay::None;
                if matches!(self.screen, Screen::Booting { .. }) {
                    self.screen = Screen::Entry;
                }
                vec![Effect::Toast(
                    "Preparing the workspace took too long. Try opening the project again.".into(),
                )]
            }
            Overlay::Opening { since, .. } if now.duration_since(*since) >= OPEN_TIMEOUT => {
                self.overlay = Overlay::None;
                if matches!(self.screen, Screen::Booting { .. }) {
                    self.screen = Screen::Entry;
                }
                vec![Effect::Toast(
                    "No project appeared in the sandbox within 30 s.".into(),
                )]
            }
            Overlay::Closing(s) | Overlay::Exiting(s) => {
                if let GuardPhase::Stopping { since } = s.phase {
                    if now.duration_since(since) >= STOP_TIMEOUT {
                        s.phase = GuardPhase::Failed(
                            "The sandbox did not confirm Stop within 3 s.".into(),
                        );
                    }
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// First poll (or timeout) decides the opening screen; later polls never auto-route.
    fn route_boot(&mut self, now: Instant) -> Vec<Effect> {
        let active = self.host.project.clone();
        if self.intent.force_entry || self.intent.open.is_some() {
            self.screen = Screen::Entry;
            return Vec::new();
        }
        if let Some(wanted) = self.intent.project.clone() {
            return match active {
                Some(p) if p.id == wanted => self.begin_enter_workspace(p, now),
                _ => {
                    self.screen = Screen::Entry;
                    vec![Effect::Toast(format!(
                        "Project {wanted} is not open in the sandbox."
                    ))]
                }
            };
        }
        match active {
            Some(p) => self.begin_enter_workspace(p, now),
            None => {
                self.screen = Screen::Entry;
                Vec::new()
            }
        }
    }

    fn check_opening(&mut self, now: Instant) -> Vec<Effect> {
        let Overlay::Opening {
            previous,
            target,
            progress,
            ..
        } = &self.overlay
        else {
            return Vec::new();
        };
        if progress.phase == OpenPhase::EnteringWorkspace {
            return Vec::new();
        }
        match self.host.project.clone() {
            Some(p)
                if match target {
                    Some(t) => *t == p.id,
                    None => previous.as_deref() != Some(p.id.as_str()),
                } =>
            {
                self.begin_enter_workspace(p, now)
            }
            _ => Vec::new(),
        }
    }

    fn on_open_accepted(&mut self, id: &str, now: Instant) -> Vec<Effect> {
        if let Overlay::Opening {
            target, progress, ..
        } = &mut self.overlay
        {
            if target.as_deref() == Some(id) && progress.phase == OpenPhase::RequestingOpen {
                progress.phase = OpenPhase::WaitingForHost;
                return self.check_opening(now);
            }
        }
        Vec::new()
    }

    fn on_create_accepted(&mut self, now: Instant) -> Vec<Effect> {
        if let Overlay::Opening {
            target: None,
            progress,
            ..
        } = &mut self.overlay
        {
            if progress.phase == OpenPhase::RequestingOpen {
                progress.phase = OpenPhase::WaitingForHost;
                return self.check_opening(now);
            }
        }
        Vec::new()
    }

    fn on_workspace_ready(&mut self, project: ProjectRef) -> Vec<Effect> {
        let expected = matches!(
            &self.overlay,
            Overlay::Opening {
                target: Some(t),
                progress: OpenProgress {
                    phase: OpenPhase::EnteringWorkspace,
                    ..
                },
                ..
            } if *t == project.id
        );
        // After the enter timeout gave up, a late result for the project the host still has
        // active enters it rather than leaving the user on Entry.
        let late = self.overlay == Overlay::None
            && self
                .host
                .project
                .as_ref()
                .is_some_and(|p| p.id == project.id)
            && !matches!(&self.screen, Screen::Workspace { project: cur } if cur.id == project.id);
        if !expected && !late {
            return Vec::new();
        }
        self.overlay = Overlay::None;
        self.screen = Screen::Workspace { project };
        Vec::new()
    }

    fn on_open_active(&mut self, now: Instant) -> Vec<Effect> {
        // From a workspace this is the drift banner's Follow: say why it cannot go (#302).
        let following = self.is_workspace();
        let Some(p) = self.host.project.clone() else {
            log::info!("Follow / Open it ignored: the host reports no project");
            return if following {
                vec![Effect::Toast(
                    "Nothing to follow: the sandbox has no project open now.".into(),
                )]
            } else {
                Vec::new()
            };
        };
        if self.overlay != Overlay::None {
            let busy = match self.overlay {
                Overlay::Opening { .. } => "a project is still opening",
                Overlay::Closing(_) => "the project is closing",
                Overlay::Exiting(_) => "Petard is exiting",
                Overlay::None => unreachable!(),
            };
            log::info!("Follow / Open it for {} ignored: {busy}", p.id);
            return if following {
                vec![Effect::Toast(format!("Cannot follow yet: {busy}."))]
            } else {
                Vec::new()
            };
        }
        match &self.screen {
            Screen::Entry => self.begin_enter_workspace(p, now),
            Screen::Workspace { project } if project.id != p.id => {
                self.begin_enter_workspace(p, now)
            }
            _ => Vec::new(),
        }
    }

    fn on_new_project(
        &mut self,
        spec: ProjectSpec,
        now: Instant,
        facts: &GuardFacts,
    ) -> Vec<Effect> {
        if self.overlay != Overlay::None {
            return Vec::new();
        }
        match self.screen {
            Screen::Booting { .. } => Vec::new(),
            Screen::Workspace { .. } => {
                self.after_close = Some(AfterClose::NewProject(spec));
                self.on_close_project(facts)
            }
            Screen::Entry if self.close_inflight.is_some() => {
                self.after_close = Some(AfterClose::NewProject(spec));
                Vec::new()
            }
            Screen::Entry => self.start_new_project(spec, now),
        }
    }

    /// A create request is still packing or uploading: restart the `Opening` timeout.
    pub fn keep_opening(&mut self, now: Instant) {
        if let Overlay::Opening { since, .. } = &mut self.overlay {
            *since = now;
        }
    }

    fn start_new_project(&mut self, spec: ProjectSpec, now: Instant) -> Vec<Effect> {
        let name = Some(spec.name().to_string());
        self.overlay = Overlay::Opening {
            since: now,
            previous: self.host.project.as_ref().map(|p| p.id.clone()),
            target: None,
            progress: OpenProgress::new(OpenPhase::RequestingOpen, None, name),
        };
        vec![Effect::CreateProject(spec)]
    }

    /// A create or open this client asked for is still on its way (guard dialog, close in
    /// flight, or waiting for the project to appear).
    pub fn project_action_pending(&self) -> bool {
        !matches!(self.overlay, Overlay::None)
            || self.close_inflight.is_some()
            || self.after_close.is_some()
    }

    fn on_open_project(
        &mut self,
        id: String,
        name: Option<String>,
        now: Instant,
        facts: &GuardFacts,
    ) -> Vec<Effect> {
        if self.overlay != Overlay::None || id.is_empty() {
            return Vec::new();
        }
        match &self.screen {
            Screen::Booting { .. } => Vec::new(),
            Screen::Workspace { project } if project.id == id => Vec::new(),
            Screen::Workspace { .. } => {
                self.after_close = Some(AfterClose::Open { id, name });
                self.on_close_project(facts)
            }
            Screen::Entry if self.close_inflight.is_some() => {
                self.after_close = Some(AfterClose::Open { id, name });
                Vec::new()
            }
            Screen::Entry => self.start_open(id, name, now),
        }
    }

    fn start_open(&mut self, id: String, name: Option<String>, now: Instant) -> Vec<Effect> {
        let active = self.host.project.clone();
        if let Some(p) = active.filter(|p| p.id == id && self.closed_id.as_deref() != Some(&id)) {
            return self.begin_enter_workspace(p, now);
        }
        if self.closed_id.as_deref() == Some(&id) {
            self.closed_id = None;
        }
        self.overlay = Overlay::Opening {
            since: now,
            previous: self.host.project.as_ref().map(|p| p.id.clone()),
            target: Some(id.clone()),
            progress: OpenProgress::new(OpenPhase::RequestingOpen, Some(id.clone()), name),
        };
        vec![Effect::OpenProject(id)]
    }

    fn begin_enter_workspace(&mut self, project: ProjectRef, now: Instant) -> Vec<Effect> {
        self.overlay = Overlay::Opening {
            since: now,
            previous: self.host.project.as_ref().map(|p| p.id.clone()),
            target: Some(project.id.clone()),
            progress: OpenProgress::entering(&project),
        };
        vec![Effect::EnterWorkspace(project)]
    }

    fn start_guard(&self, kind: GuardKind, facts: &GuardFacts) -> GuardSession {
        GuardSession {
            kind,
            facts: facts.clone(),
            choice: close_guard::default_choice(kind, facts),
            phase: GuardPhase::Asking,
            focus_cancel: true,
        }
    }

    fn on_close_project(&mut self, facts: &GuardFacts) -> Vec<Effect> {
        if !self.is_workspace() || self.overlay != Overlay::None {
            return Vec::new();
        }
        if facts.needs_dialog(GuardKind::CloseProject) {
            self.overlay = Overlay::Closing(self.start_guard(GuardKind::CloseProject, facts));
            return Vec::new();
        }
        self.proceed(GuardKind::CloseProject)
    }

    fn on_window_close(&mut self, facts: &GuardFacts) -> Vec<Effect> {
        if self.exit_confirmed {
            return Vec::new();
        }
        if let Overlay::Exiting(s) = &self.overlay {
            if matches!(s.phase, GuardPhase::Failed(_)) {
                self.exit_confirmed = true;
                return Vec::new();
            }
            return vec![Effect::CancelClose];
        }
        if facts.needs_dialog(GuardKind::Exit) {
            self.overlay = Overlay::Exiting(self.start_guard(GuardKind::Exit, facts));
            return vec![Effect::CancelClose];
        }
        Vec::new()
    }

    fn on_guard_confirm(&mut self, now: Instant, facts: &GuardFacts) -> Vec<Effect> {
        let Some(s) = self.guard_session_mut() else {
            return Vec::new();
        };
        if s.phase != GuardPhase::Asking && !matches!(s.phase, GuardPhase::Failed(_)) {
            return Vec::new();
        }
        let kind = s.kind;
        // The turn may have ended while the dialog was open; recheck before stopping.
        match s.choice.stop_target() {
            Some(target) if facts.stoppable() => {
                s.phase = GuardPhase::Stopping { since: now };
                vec![Effect::Stop(target)]
            }
            _ => self.proceed(kind),
        }
    }

    fn on_stop_finished(&mut self, result: Result<(), String>) -> Vec<Effect> {
        let Some(s) = self.guard_session_mut() else {
            return Vec::new();
        };
        if !matches!(s.phase, GuardPhase::Stopping { .. }) {
            return Vec::new();
        }
        match result {
            Ok(()) => {
                let kind = s.kind;
                self.proceed(kind)
            }
            Err(e) => {
                s.phase = GuardPhase::Failed(format!("Stop failed: {e}"));
                Vec::new()
            }
        }
    }

    fn proceed(&mut self, kind: GuardKind) -> Vec<Effect> {
        let choice = self.guard_session().map(|s| s.choice);
        self.overlay = Overlay::None;
        match kind {
            GuardKind::Exit => {
                self.exit_confirmed = true;
                vec![Effect::SendClose]
            }
            GuardKind::CloseProject => {
                let Some(project) = self.workspace_project().cloned() else {
                    return Vec::new();
                };
                self.screen = Screen::Entry;
                self.closed_id = Some(project.id.clone());
                self.close_inflight = Some(project);
                vec![
                    Effect::LeaveWorkspace,
                    Effect::CloseRequest(close_guard::close_request(choice)),
                ]
            }
        }
    }

    fn on_close_finished(&mut self, result: Result<(), String>, now: Instant) -> Vec<Effect> {
        let Some(project) = self.close_inflight.take() else {
            return Vec::new();
        };
        let after = self.after_close.take();
        let free = self.screen == Screen::Entry && self.overlay == Overlay::None;
        match (result, after) {
            (Ok(()), Some(AfterClose::NewProject(spec))) if free => {
                self.start_new_project(spec, now)
            }
            (Ok(()), Some(AfterClose::Open { id, name })) if free => self.start_open(id, name, now),
            (Ok(()), _) => vec![Effect::ClosedToast {
                message: format!("Closed {}.", project.display_name()),
                project_id: project.id,
            }],
            (Err(e), _) => {
                self.closed_id = None;
                vec![Effect::Toast(format!(
                    "Could not close {} in the sandbox: {e}. It is still loaded there.",
                    project.display_name()
                ))]
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::StopBehavior;

    fn proj(id: &str) -> ProjectRef {
        ProjectRef {
            id: id.into(),
            name: format!("{id}-name"),
        }
    }

    fn host(project: Option<&str>) -> HostView {
        HostView {
            polled: true,
            reachable: true,
            project: project.map(proj),
        }
    }

    fn offline() -> HostView {
        HostView {
            polled: true,
            reachable: false,
            project: None,
        }
    }

    fn idle() -> GuardFacts {
        GuardFacts::default()
    }

    fn busy() -> GuardFacts {
        GuardFacts {
            turn_busy: true,
            turn_label: "running".into(),
            ..GuardFacts::default()
        }
    }

    fn targets() -> GuardFacts {
        GuardFacts {
            live_targets: 1,
            live_target_labels: vec!["pid 7 hello".into()],
            stop_behavior: StopBehavior::Ask,
            ..GuardFacts::default()
        }
    }

    fn poll(s: &mut AppState, h: HostView, now: Instant) -> Vec<Effect> {
        s.handle(
            Event::Poll {
                host: h,
                self_initiated: false,
            },
            now,
            &idle(),
        )
    }

    fn booted(intent: LaunchIntent, h: HostView) -> (AppState, Instant, Vec<Effect>) {
        let t0 = Instant::now();
        let mut s = AppState::new(intent, t0);
        let fx = poll(&mut s, h, t0 + Duration::from_millis(200));
        (s, t0, fx)
    }

    fn finish_enter(s: &mut AppState, fx: &[Effect], now: Instant) {
        if let Some(Effect::EnterWorkspace(p)) = fx
            .iter()
            .find(|e| matches!(e, Effect::EnterWorkspace(_)))
            .cloned()
        {
            assert!(s.handle(Event::WorkspaceReady(p), now, &idle()).is_empty());
        }
    }

    fn in_workspace() -> (AppState, Instant) {
        let (mut s, t0, fx) = booted(LaunchIntent::default(), host(Some("p1")));
        finish_enter(&mut s, &fx, t0 + Duration::from_millis(250));
        assert!(s.is_workspace());
        assert_eq!(s.overlay, Overlay::None);
        (s, t0)
    }

    #[test]
    fn s1_first_poll_without_project_routes_to_entry() {
        let (s, _, fx) = booted(LaunchIntent::default(), host(None));
        assert_eq!(s.screen, Screen::Entry);
        assert!(fx.is_empty());
        assert_eq!(s.banner(), None);
    }

    #[test]
    fn s2_first_poll_with_active_project_routes_to_workspace() {
        let (mut s, t0, fx) = booted(LaunchIntent::default(), host(Some("p1")));
        assert_eq!(fx, vec![Effect::EnterWorkspace(proj("p1"))]);
        assert_eq!(
            s.open_progress(),
            Some(&OpenProgress::entering(&proj("p1")))
        );
        finish_enter(&mut s, &fx, t0 + Duration::from_millis(250));
        assert_eq!(
            s.screen,
            Screen::Workspace {
                project: proj("p1")
            }
        );
        assert_eq!(s.overlay, Overlay::None);
    }

    #[test]
    fn s3_boot_timeout_without_any_poll_shows_entry() {
        let t0 = Instant::now();
        let mut s = AppState::new(LaunchIntent::default(), t0);
        s.handle(Event::Tick, t0 + Duration::from_millis(1499), &idle());
        assert!(matches!(s.screen, Screen::Booting { .. }));
        s.handle(Event::Tick, t0 + BOOT_TIMEOUT, &idle());
        assert_eq!(s.screen, Screen::Entry);
        let (s, _, _) = booted(LaunchIntent::default(), offline());
        assert_eq!(
            s.screen,
            Screen::Entry,
            "an offline first poll is still a poll"
        );
    }

    #[test]
    fn s4_entry_flag_beats_active_project_and_shows_banner() {
        let intent = LaunchIntent {
            force_entry: true,
            ..LaunchIntent::default()
        };
        let (s, _, fx) = booted(intent, host(Some("p1")));
        assert_eq!(s.screen, Screen::Entry);
        assert!(fx.is_empty());
        assert_eq!(s.banner(), Some(Banner::HostHasProject(proj("p1"))));
        let open = LaunchIntent {
            open: Some("C:/src/demo".into()),
            ..LaunchIntent::default()
        };
        assert_eq!(booted(open, host(Some("p1"))).0.screen, Screen::Entry);
    }

    #[test]
    fn project_flag_enters_matching_project_or_explains_on_entry() {
        let want = |id: &str| LaunchIntent {
            project: Some(id.into()),
            ..LaunchIntent::default()
        };
        let (mut s, t0, fx) = booted(want("p1"), host(Some("p1")));
        assert_eq!(fx, vec![Effect::EnterWorkspace(proj("p1"))]);
        finish_enter(&mut s, &fx, t0 + Duration::from_millis(250));
        assert!(s.is_workspace());
        let (s, _, fx) = booted(want("p9"), host(Some("p1")));
        assert_eq!(s.screen, Screen::Entry);
        assert_eq!(
            fx,
            vec![Effect::Toast(
                "Project p9 is not open in the sandbox.".into()
            )]
        );
    }

    #[test]
    fn s5_late_poll_after_timeout_never_yanks_entry() {
        let t0 = Instant::now();
        let mut s = AppState::new(LaunchIntent::default(), t0);
        s.handle(Event::Tick, t0 + BOOT_TIMEOUT, &idle());
        let fx = poll(&mut s, host(Some("p1")), t0 + Duration::from_secs(3));
        assert_eq!(s.screen, Screen::Entry);
        assert!(fx.is_empty());
        assert_eq!(s.banner(), Some(Banner::HostHasProject(proj("p1"))));
        let fx = s.handle(Event::OpenActive, t0 + Duration::from_secs(4), &idle());
        assert_eq!(fx, vec![Effect::EnterWorkspace(proj("p1"))]);
    }

    #[test]
    fn s6_idle_close_project_returns_to_entry_and_drops_workspace() {
        let (mut s, t0) = in_workspace();
        let fx = s.handle(Event::CloseProject, t0, &idle());
        assert_eq!(s.screen, Screen::Entry);
        assert_eq!(
            fx,
            vec![
                Effect::LeaveWorkspace,
                Effect::CloseRequest(close_guard::close_request(None)),
            ]
        );
        assert!(s.closing());
        assert_eq!(
            s.banner(),
            None,
            "no Open-it banner for the project being closed"
        );
        let fx = s.handle(Event::CloseFinished(Ok(())), t0, &idle());
        assert_eq!(fx, vec![closed_p1()]);
        poll(&mut s, host(None), t0);
        poll(&mut s, host(Some("p1")), t0);
        assert_eq!(
            s.banner(),
            Some(Banner::HostHasProject(proj("p1"))),
            "a later reopen elsewhere is shown again"
        );
    }

    #[test]
    fn close_failure_toasts_and_shows_the_project_is_still_loaded() {
        let (mut s, t0) = in_workspace();
        s.handle(Event::CloseProject, t0, &idle());
        let fx = s.handle(
            Event::CloseFinished(Err("live targets are still running (1)".into())),
            t0,
            &idle(),
        );
        assert!(matches!(fx.as_slice(), [Effect::Toast(m)] if m.contains("still loaded")));
        assert!(!s.closing());
        assert_eq!(s.banner(), Some(Banner::HostHasProject(proj("p1"))));
    }

    #[test]
    fn new_project_from_workspace_closes_first_then_creates() {
        let (mut s, t0) = in_workspace();
        let fx = s.handle(Event::NewProject(ProjectSpec::sandbox()), t0, &idle());
        assert_eq!(
            fx,
            vec![
                Effect::LeaveWorkspace,
                Effect::CloseRequest(close_guard::close_request(None)),
            ],
            "the create waits for the close"
        );
        assert!(s
            .handle(Event::NewProject(ProjectSpec::sandbox()), t0, &idle())
            .is_empty());
        let fx = s.handle(Event::CloseFinished(Ok(())), t0, &idle());
        assert_eq!(fx, vec![Effect::CreateProject(ProjectSpec::sandbox())]);
        assert!(
            matches!(&s.overlay, Overlay::Opening { previous: Some(p), .. } if p == "p1"),
            "a stale poll still showing the closed project never counts as the new one"
        );
        assert!(poll(&mut s, host(Some("p1")), t0).is_empty());
        let fx = poll(&mut s, host(Some("p2")), t0);
        assert_eq!(fx, vec![Effect::EnterWorkspace(proj("p2"))]);

        let (mut s, t0) = in_workspace();
        s.handle(Event::NewProject(ProjectSpec::sandbox()), t0, &busy());
        assert!(s.modal_overlay(), "a busy workspace asks first");
        s.handle(Event::GuardCancel, t0, &busy());
        s.handle(Event::CloseProject, t0, &idle());
        let fx = s.handle(Event::CloseFinished(Ok(())), t0, &idle());
        assert_eq!(
            fx,
            vec![closed_p1()],
            "Cancel drops the pending New Project"
        );
    }

    #[test]
    fn s7_busy_close_project_opens_dialog_without_requests() {
        let (mut s, t0) = in_workspace();
        let fx = s.handle(Event::CloseProject, t0, &busy());
        assert!(fx.is_empty());
        let g = s.guard_session().expect("closing dialog");
        assert_eq!(g.kind, GuardKind::CloseProject);
        assert_eq!(g.choice, GuardChoice::StopKeep);
        assert!(g.focus_cancel);
        assert!(s.modal_overlay());
        assert!(s.is_workspace());
    }

    #[test]
    fn s8_confirm_kill_stops_then_closes_after_stop_finished() {
        let (mut s, t0) = in_workspace();
        let f = GuardFacts {
            turn_busy: true,
            ..targets()
        };
        s.handle(Event::CloseProject, t0, &f);
        assert_eq!(s.guard_session().unwrap().choice, GuardChoice::StopKill);
        let fx = s.handle(Event::GuardConfirm, t0, &f);
        assert_eq!(fx, vec![Effect::Stop(StopTargetOption::Kill)]);
        assert!(s.is_workspace(), "stays until the stop is confirmed");
        let fx = s.handle(Event::StopFinished(Ok(())), t0, &idle());
        assert_eq!(
            fx,
            vec![
                Effect::LeaveWorkspace,
                Effect::CloseRequest(CloseRequest {
                    target_action: close_guard::CloseTargetAction::Kill,
                    force_stop_turn: true,
                }),
            ]
        );
        assert_eq!(s.screen, Screen::Entry);
        assert_eq!(s.overlay, Overlay::None);
    }

    #[test]
    fn s9_cancel_keeps_workspace_untouched() {
        let (mut s, t0) = in_workspace();
        s.handle(Event::CloseProject, t0, &busy());
        let fx = s.handle(Event::GuardCancel, t0, &busy());
        assert!(fx.is_empty());
        assert_eq!(s.overlay, Overlay::None);
        assert_eq!(
            s.screen,
            Screen::Workspace {
                project: proj("p1")
            }
        );
    }

    #[test]
    fn s10_close_project_on_entry_is_ignored() {
        let (mut s, t0, _) = booted(LaunchIntent::default(), host(None));
        assert!(s.handle(Event::CloseProject, t0, &busy()).is_empty());
        assert_eq!(s.overlay, Overlay::None);
    }

    #[test]
    fn s11_idle_window_close_is_allowed_immediately() {
        let (mut s, t0) = in_workspace();
        assert!(s
            .handle(Event::WindowCloseRequested, t0, &idle())
            .is_empty());
        assert_eq!(s.overlay, Overlay::None);
    }

    #[test]
    fn s12_window_close_with_live_targets_cancels_and_asks() {
        let (mut s, t0) = in_workspace();
        let fx = s.handle(Event::WindowCloseRequested, t0, &targets());
        assert_eq!(fx, vec![Effect::CancelClose]);
        let g = s.guard_session().unwrap();
        assert_eq!(g.kind, GuardKind::Exit);
        assert_eq!(g.choice, GuardChoice::StopKill, "Ask preselects kill");
        let (mut e, t0, _) = booted(LaunchIntent::default(), host(None));
        assert_eq!(
            e.handle(Event::WindowCloseRequested, t0, &busy()),
            vec![Effect::CancelClose],
            "Entry guards a host turn too"
        );
    }

    #[test]
    fn s13_exit_and_leave_running_sends_close_without_stop() {
        let (mut s, t0) = in_workspace();
        s.handle(Event::WindowCloseRequested, t0, &busy());
        s.handle(Event::GuardChoose(GuardChoice::Leave), t0, &busy());
        let fx = s.handle(Event::GuardConfirm, t0, &busy());
        assert_eq!(fx, vec![Effect::SendClose]);
        assert!(
            s.handle(Event::WindowCloseRequested, t0, &busy())
                .is_empty(),
            "the confirmed close passes the guard"
        );
    }

    #[test]
    fn s14_repeat_close_request_while_asking_is_cancelled_until_stop_fails() {
        let (mut s, t0) = in_workspace();
        s.handle(Event::WindowCloseRequested, t0, &busy());
        assert_eq!(
            s.handle(Event::WindowCloseRequested, t0, &busy()),
            vec![Effect::CancelClose]
        );
        assert!(matches!(s.overlay, Overlay::Exiting(_)));
        s.handle(Event::GuardConfirm, t0, &busy());
        s.handle(Event::Tick, t0 + STOP_TIMEOUT, &busy());
        assert!(matches!(
            s.guard_session().unwrap().phase,
            GuardPhase::Failed(_)
        ));
        assert!(
            s.handle(Event::WindowCloseRequested, t0, &busy())
                .is_empty(),
            "after a failed stop a second close request exits anyway"
        );
    }

    #[test]
    fn s15_new_project_failure_returns_to_idle_entry() {
        let (mut s, t0, _) = booted(LaunchIntent::default(), host(None));
        assert_eq!(
            s.handle(Event::NewProject(ProjectSpec::sandbox()), t0, &idle()),
            vec![Effect::CreateProject(ProjectSpec::sandbox())]
        );
        assert!(matches!(s.overlay, Overlay::Opening { .. }));
        let fx = s.handle(
            Event::OpenFailed("project failed: HTTP 409".into()),
            t0,
            &idle(),
        );
        assert_eq!(fx, vec![Effect::Toast("project failed: HTTP 409".into())]);
        assert_eq!(s.overlay, Overlay::None);
        assert_eq!(s.screen, Screen::Entry);
    }

    #[test]
    fn new_project_enters_workspace_when_a_new_id_appears_or_times_out() {
        let entry = LaunchIntent {
            force_entry: true,
            ..LaunchIntent::default()
        };
        let (mut s, t0, _) = booted(entry, host(Some("old")));
        assert_eq!(s.screen, Screen::Entry);
        s.handle(Event::NewProject(ProjectSpec::sandbox()), t0, &idle());
        assert_eq!(s.banner(), None, "no Open-it banner while opening");
        assert!(poll(&mut s, host(Some("old")), t0).is_empty());
        let fx = poll(&mut s, host(Some("new")), t0);
        assert_eq!(fx, vec![Effect::EnterWorkspace(proj("new"))]);

        let (mut s, t0, _) = booted(LaunchIntent::default(), host(None));
        s.handle(Event::NewProject(ProjectSpec::sandbox()), t0, &idle());
        let fx = s.handle(Event::Tick, t0 + OPEN_TIMEOUT, &idle());
        assert_eq!(s.overlay, Overlay::None);
        assert!(matches!(fx.as_slice(), [Effect::Toast(_)]));
    }

    #[test]
    fn s16_host_drift_shows_banner_and_never_auto_switches() {
        let (mut s, t0) = in_workspace();
        assert!(poll(&mut s, host(None), t0).is_empty());
        assert!(s.is_workspace());
        assert_eq!(s.banner(), Some(Banner::ProjectVanished(proj("p1"))));
        assert!(poll(&mut s, host(Some("p2")), t0).is_empty());
        assert_eq!(s.banner(), Some(Banner::ProjectSwitched(proj("p2"))));
        assert!(poll(&mut s, offline(), t0).is_empty());
        assert_eq!(s.banner(), None, "offline is the titlebar's job");
        poll(&mut s, host(Some("p2")), t0);
        let fx = s.handle(Event::OpenActive, t0, &idle());
        assert_eq!(
            fx,
            vec![Effect::EnterWorkspace(proj("p2"))],
            "Follow rebuilds the workspace for the new project"
        );
        finish_enter(&mut s, &fx, t0);
        assert_eq!(
            s.handle(Event::BackToStart, t0, &idle()),
            vec![Effect::LeaveWorkspace]
        );
        assert_eq!(s.screen, Screen::Entry);

        // Follow never does nothing silently (#302).
        let (mut s, t0) = in_workspace();
        poll(&mut s, host(Some("p2")), t0);
        poll(&mut s, host(None), t0);
        let fx = s.handle(Event::OpenActive, t0, &idle());
        assert!(
            matches!(fx.as_slice(), [Effect::Toast(m)] if m.contains("no project open")),
            "{fx:?}"
        );
        poll(&mut s, host(Some("p2")), t0);
        let fx = s.handle(Event::OpenActive, t0, &idle());
        assert_eq!(fx, vec![Effect::EnterWorkspace(proj("p2"))]);
        let fx = s.handle(Event::OpenActive, t0, &idle());
        assert!(
            matches!(fx.as_slice(), [Effect::Toast(m)] if m.contains("still opening")),
            "a second click while it enters: {fx:?}"
        );
    }

    #[test]
    fn self_initiated_switch_rebuilds_workspace_silently() {
        let (mut s, t0) = in_workspace();
        let fx = s.handle(
            Event::Poll {
                host: host(Some("p2")),
                self_initiated: true,
            },
            t0,
            &idle(),
        );
        assert_eq!(fx, vec![Effect::EnterWorkspace(proj("p2"))]);
        finish_enter(&mut s, &fx, t0);
        assert_eq!(s.banner(), None);
    }

    #[test]
    fn stop_error_offers_force_proceed_and_confirm_rechecks_facts() {
        let (mut s, t0) = in_workspace();
        s.handle(Event::CloseProject, t0, &busy());
        s.handle(Event::GuardConfirm, t0, &busy());
        s.handle(Event::StopFinished(Err("HTTP 500".into())), t0, &busy());
        assert_eq!(
            s.guard_session().unwrap().phase,
            GuardPhase::Failed("Stop failed: HTTP 500".into())
        );
        let fx = s.handle(Event::ForceProceed, t0, &busy());
        assert_eq!(fx[0], Effect::LeaveWorkspace);

        let (mut s, t0) = in_workspace();
        s.handle(Event::CloseProject, t0, &busy());
        let fx = s.handle(Event::GuardConfirm, t0, &idle());
        assert_eq!(
            fx[0],
            Effect::LeaveWorkspace,
            "turn ended meanwhile: no stop sent"
        );
    }

    #[test]
    fn window_close_during_close_dialog_switches_to_exit_guard() {
        let (mut s, t0) = in_workspace();
        s.handle(Event::CloseProject, t0, &busy());
        let fx = s.handle(Event::WindowCloseRequested, t0, &busy());
        assert_eq!(fx, vec![Effect::CancelClose]);
        assert_eq!(s.guard_session().unwrap().kind, GuardKind::Exit);
        s.handle(Event::GuardCancel, t0, &busy());
        assert!(
            s.is_workspace(),
            "Cancel returns to the screen it came from"
        );
    }

    #[test]
    fn open_recent_from_entry_waits_for_that_project_only() {
        let (mut s, t0, _) = booted(LaunchIntent::default(), host(None));
        let fx = s.handle(Event::OpenProject("p7".into()), t0, &idle());
        assert_eq!(fx, vec![Effect::OpenProject("p7".into())]);
        assert!(
            poll(&mut s, host(Some("p3")), t0).is_empty(),
            "other project ignored"
        );
        let fx = poll(&mut s, host(Some("p7")), t0);
        assert_eq!(fx, vec![Effect::EnterWorkspace(proj("p7"))]);

        let (mut s, t0, _) = booted(
            LaunchIntent {
                force_entry: true,
                ..LaunchIntent::default()
            },
            host(Some("p1")),
        );
        let fx = s.handle(Event::OpenProject("p1".into()), t0, &idle());
        assert_eq!(
            fx,
            vec![Effect::EnterWorkspace(proj("p1"))],
            "already open on the host"
        );

        let (mut s, t0, _) = booted(LaunchIntent::default(), host(None));
        s.handle(Event::OpenProject("gone".into()), t0, &idle());
        let fx = s.handle(Event::OpenFailed("missing".into()), t0, &idle());
        assert_eq!(fx, vec![Effect::Toast("missing".into())]);
        assert_eq!(s.overlay, Overlay::None);
    }

    #[test]
    fn open_recent_from_workspace_closes_first_then_opens() {
        let (mut s, t0) = in_workspace();
        assert!(s
            .handle(Event::OpenProject("p1".into()), t0, &idle())
            .is_empty());
        let fx = s.handle(Event::OpenProject("p2".into()), t0, &idle());
        assert_eq!(fx[0], Effect::LeaveWorkspace);
        assert!(matches!(fx[1], Effect::CloseRequest(_)));
        let fx = s.handle(Event::CloseFinished(Ok(())), t0, &idle());
        assert_eq!(fx, vec![Effect::OpenProject("p2".into())]);
        let fx = poll(&mut s, host(Some("p2")), t0);
        assert_eq!(fx, vec![Effect::EnterWorkspace(proj("p2"))]);

        let (mut s, t0) = in_workspace();
        s.handle(Event::OpenProject("p2".into()), t0, &busy());
        s.handle(Event::GuardCancel, t0, &busy());
        assert!(s.is_workspace());
        s.handle(Event::CloseProject, t0, &idle());
        let fx = s.handle(Event::CloseFinished(Ok(())), t0, &idle());
        assert_eq!(fx, vec![closed_p1()], "cancel dropped the open");
    }

    fn closed_p1() -> Effect {
        Effect::ClosedToast {
            message: "Closed p1-name.".into(),
            project_id: "p1".into(),
        }
    }

    #[test]
    fn idle_close_toast_offers_reopen_of_that_project() {
        let (mut s, t0) = in_workspace();
        s.handle(Event::CloseProject, t0, &idle());
        let fx = s.handle(Event::CloseFinished(Ok(())), t0, &idle());
        let Some(Effect::ClosedToast { project_id, .. }) = fx.first() else {
            panic!("expected the closed toast, got {fx:?}");
        };
        let fx = s.handle(Event::OpenProject(project_id.clone()), t0, &idle());
        assert_eq!(fx, vec![Effect::OpenProject("p1".into())]);
    }

    #[test]
    fn open_progress_advances_through_request_wait_enter_and_ready() {
        let (mut s, t0, _) = booted(LaunchIntent::default(), host(None));
        let fx = s.handle(
            Event::OpenProjectWithName {
                id: "p7".into(),
                name: "kernel-lab".into(),
            },
            t0,
            &idle(),
        );
        assert_eq!(fx, vec![Effect::OpenProject("p7".into())]);
        let p = s.open_progress().expect("opening progress");
        assert_eq!(p.phase, OpenPhase::RequestingOpen);
        assert_eq!(p.phase_label(), "Connecting to sandbox");
        assert_eq!(p.display_name(), Some("kernel-lab"));

        // Duplicate open requests are ignored while opening.
        assert!(s
            .handle(Event::OpenProject("p8".into()), t0, &idle())
            .is_empty());
        assert!(s.handle(Event::OpenActive, t0, &idle()).is_empty());

        // Worker HTTP Ok advances to WaitingForHost.
        assert!(s
            .handle(Event::OpenAccepted("p7".into()), t0, &idle())
            .is_empty());
        let p = s.open_progress().expect("waiting progress");
        assert_eq!(p.phase, OpenPhase::WaitingForHost);
        assert_eq!(p.phase_label(), "Opening project");
        assert_eq!(p.display_name(), Some("kernel-lab"));

        // Host poll matching target advances to EnteringWorkspace and emits EnterWorkspace once.
        let fx = poll(&mut s, host(Some("p7")), t0);
        assert_eq!(fx, vec![Effect::EnterWorkspace(proj("p7"))]);
        let p = s.open_progress().expect("entering progress");
        assert_eq!(p.phase, OpenPhase::EnteringWorkspace);
        assert_eq!(p.phase_label(), "Preparing workspace");
        assert_eq!(p.display_name(), Some("p7-name"));

        // A second poll while EnteringWorkspace must not emit a duplicate EnterWorkspace.
        assert!(poll(&mut s, host(Some("p7")), t0).is_empty());

        // WorkspaceReady finishes the transition and clears Overlay::Opening.
        assert!(s
            .handle(Event::WorkspaceReady(proj("p7")), t0, &idle())
            .is_empty());
        assert_eq!(s.overlay, Overlay::None);
        assert_eq!(
            s.screen,
            Screen::Workspace {
                project: proj("p7")
            }
        );
    }

    #[test]
    fn open_active_and_create_accepted_populate_open_progress() {
        let entry = LaunchIntent {
            force_entry: true,
            ..LaunchIntent::default()
        };
        let (mut s, t0, _) = booted(entry, host(Some("p1")));
        let fx = s.handle(Event::OpenActive, t0, &idle());
        assert_eq!(fx, vec![Effect::EnterWorkspace(proj("p1"))]);
        let p = s.open_progress().expect("entering progress on Open it");
        assert_eq!(p.phase, OpenPhase::EnteringWorkspace);
        assert_eq!(p.display_name(), Some("p1-name"));
        finish_enter(&mut s, &fx, t0);
        assert!(s.is_workspace());

        let (mut s, t0, _) = booted(LaunchIntent::default(), host(None));
        let fx = s.handle(Event::NewProject(ProjectSpec::sandbox()), t0, &idle());
        assert_eq!(fx, vec![Effect::CreateProject(ProjectSpec::sandbox())]);
        let p = s.open_progress().expect("creating progress");
        assert_eq!(p.phase, OpenPhase::RequestingOpen);
        assert_eq!(p.display_name(), Some("sandbox"));
        assert!(s.handle(Event::CreateAccepted, t0, &idle()).is_empty());
        assert_eq!(s.open_progress().unwrap().phase, OpenPhase::WaitingForHost);
    }

    #[test]
    fn preparing_workspace_outlives_the_sandbox_timeout_and_late_ready_still_enters() {
        let (mut s, t0, _) = booted(LaunchIntent::default(), host(None));
        s.handle(Event::OpenProject("p7".into()), t0, &idle());
        let fx = poll(&mut s, host(Some("p7")), t0);
        assert_eq!(fx, vec![Effect::EnterWorkspace(proj("p7"))]);
        // Past the 30 s sandbox timeout: still preparing, no misleading toast.
        assert!(s
            .handle(
                Event::Tick,
                t0 + OPEN_TIMEOUT + Duration::from_secs(1),
                &idle()
            )
            .is_empty());
        assert!(s.is_opening());
        // A stale open error cannot abandon the preparation either.
        assert!(s
            .handle(Event::OpenFailed("late".into()), t0, &idle())
            .is_empty());
        assert!(s.is_opening());
        // Past the enter limit: give up with an accurate message.
        let fx = s.handle(
            Event::Tick,
            t0 + ENTER_TIMEOUT + Duration::from_secs(1),
            &idle(),
        );
        assert_eq!(fx.len(), 1);
        assert!(matches!(&fx[0], Effect::Toast(m) if m.starts_with("Preparing the workspace")));
        assert!(!s.is_opening());
        // The worker finishes late: the host still has p7, so it enters.
        assert!(s
            .handle(Event::WorkspaceReady(proj("p7")), t0, &idle())
            .is_empty());
        assert!(s.is_workspace());
    }

    #[test]
    fn late_ready_for_a_project_the_host_no_longer_has_is_ignored() {
        let (mut s, t0, _) = booted(LaunchIntent::default(), host(Some("p1")));
        let _ = s.handle(
            Event::Tick,
            t0 + ENTER_TIMEOUT + Duration::from_secs(1),
            &idle(),
        );
        poll(&mut s, host(Some("p2")), t0);
        assert!(s
            .handle(Event::WorkspaceReady(proj("p1")), t0, &idle())
            .is_empty());
        assert!(!s.is_workspace());
    }
}
