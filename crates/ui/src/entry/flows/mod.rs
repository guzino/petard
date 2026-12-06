// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Project flows shown in the shared `FlowSheet`. Each flow owns its form and `Job`, and
//! returns `FlowAction`s; `main.rs` runs the requests on worker threads.

pub mod clone;
pub mod github;
pub mod local;
pub mod new_project;
pub mod open_project;
pub mod ssh;

use crate::app_state::{OpenProgress, ProjectSpec};
use crate::entry::sheet::{self, Job};
use crate::ssh_tunnel::SshProfile;
use crate::theme::Tokens;
use eframe::egui;
use std::path::{Path, PathBuf};

pub use clone::{CloneFlow, JobProgress};
pub use github::GithubFlow;
pub use new_project::NewProjectFlow;
pub use open_project::{OpenProjectFlow, OpenTab};
pub use ssh::SshFlow;

/// Toolchain profiles the host accepts; `auto` only for folders it can inspect.
pub const TOOLCHAINS: &[(&str, &str)] = &[
    ("none", "None"),
    ("c-gnu", "C (GNU)"),
    ("python3", "Python 3"),
    ("node22", "Node 22"),
    ("rust-stable", "Rust"),
    ("go-stable", "Go"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlowAction {
    Close,
    Submit(ProjectSpec),
    OpenSandbox(String),
    Browse,
    Classify(PathBuf),
    RefreshSandbox,
    /// `POST /api/project/rename`, then refresh the sandbox list (#291).
    RenameSandbox {
        id: String,
        name: String,
    },
    /// `DELETE /api/projects/<id>`, then refresh the sandbox list (#291).
    DeleteSandbox(String),
    /// Reveal a sandbox project's folder through the local bind mount.
    ShowInExplorer(std::path::PathBuf),
    /// Cancel the running import or clone job.
    CancelJob,
    /// Open the sandbox project list (after an SSH connect).
    OpenSandboxList,
    SshTest(SshProfile),
    SshTrust {
        profile: SshProfile,
        raw_key_line: String,
        connect: bool,
    },
    SshConnect(SshProfile),
    SshDisconnect,
    SshRemoveProfile(String),
    PickKeyFile,
    GhStatus,
    GhList {
        owner: Option<String>,
        limit: usize,
    },
    /// Post `gh auth token`, or the masked one-shot PAT, to the host session.
    ConnectSession,
    /// `DELETE /api/github/session`.
    DisconnectSession,
    /// Open the Clone sheet prefilled; any credential is taken from the GitHub flow.
    OpenClone {
        url: String,
        branch: Option<String>,
    },
}

/// What the flows need to know about the app this frame.
pub struct FlowEnv<'a> {
    /// The sandbox is reachable and no other project action is running.
    pub can_submit: bool,
    pub blocked_reason: &'a str,
    pub workspace_root: Option<&'a Path>,
    pub now_unix: u64,
    /// Files are being dragged over the window.
    pub hovering_files: bool,
    /// Latest state of the running clone job, if any.
    pub job_progress: Option<&'a JobProgress>,
    /// Active open/create/enter progress when `Overlay::Opening` is running.
    pub open_progress: Option<&'a OpenProgress>,
    /// A project is open, so the sandbox must not change underneath it.
    pub in_workspace: bool,
}

#[cfg(test)]
impl FlowEnv<'static> {
    pub fn test() -> Self {
        Self {
            can_submit: true,
            blocked_reason: "",
            workspace_root: None,
            now_unix: 0,
            hovering_files: false,
            job_progress: None,
            open_progress: None,
            in_workspace: false,
        }
    }
}

pub enum Flow {
    New(NewProjectFlow),
    Open(OpenProjectFlow),
    Clone(CloneFlow),
    Ssh(SshFlow),
    Github(GithubFlow),
}

impl Flow {
    pub fn job(&self) -> &Job {
        match self {
            Self::New(f) => &f.job,
            Self::Open(f) => &f.job,
            Self::Clone(f) => &f.job,
            Self::Ssh(f) => &f.job,
            Self::Github(f) => &f.job,
        }
    }

    pub fn job_mut(&mut self) -> &mut Job {
        match self {
            Self::New(f) => &mut f.job,
            Self::Open(f) => &mut f.job,
            Self::Clone(f) => &mut f.job,
            Self::Ssh(f) => &mut f.job,
            Self::Github(f) => &mut f.job,
        }
    }

    fn title(&self) -> &'static str {
        match self {
            Self::New(_) => "New Project",
            Self::Open(_) => "Open Project",
            Self::Clone(_) => "Clone Repo",
            Self::Ssh(_) => "Connect via SSH",
            Self::Github(_) => "Connect GitHub",
        }
    }

    /// The job follows a project request through the app state machine (create, import, open,
    /// clone). SSH and GitHub jobs run their own workers instead.
    pub fn tracks_project_request(&self) -> bool {
        matches!(self, Self::New(_) | Self::Open(_) | Self::Clone(_))
    }

    /// `true` when Esc should close the sheet; a running request keeps it open.
    pub fn on_escape(&self) -> bool {
        !self.job().busy()
    }

    /// Esc on an inline row edit (rename, delete confirm) cancels that edit instead of
    /// closing the sheet (#291). Returns whether there was one.
    pub fn cancel_row_edit(&mut self) -> bool {
        match self {
            Self::Open(f) => f.row_edit.take().is_some(),
            _ => false,
        }
    }

    pub fn show(&mut self, ctx: &egui::Context, t: &Tokens, env: &FlowEnv<'_>) -> Vec<FlowAction> {
        let busy =
            self.job().busy() || (self.tracks_project_request() && env.open_progress.is_some());
        let title = self.title();
        let out = sheet::show(ctx, t, title, title, busy, |ui| match self {
            Self::New(f) => f.show(ui, t, env),
            Self::Open(f) => f.show(ui, t, env),
            Self::Clone(f) => f.show(ui, t, env),
            Self::Ssh(f) => f.show(ui, t, env),
            Self::Github(f) => f.show(ui, t, env),
        });
        let mut actions = out.inner;
        if out.dismiss {
            actions.push(FlowAction::Close);
        }
        actions
    }
}

/// Status line under a form: busy text, or the job error.
pub(crate) fn status_line(ui: &mut egui::Ui, t: &Tokens, job: &Job, busy_text: &str) {
    if job.busy() {
        ui.horizontal(|ui| {
            crate::entry::loading::paint_accent_spinner(ui, 12.0, crate::motion::reduce_motion());
            ui.label(egui::RichText::new(busy_text).size(12.0).color(t.muted));
        });
    } else if let Some(e) = job.error() {
        ui.add(egui::Label::new(egui::RichText::new(e).size(12.0).color(t.danger)).wrap());
    }
}
