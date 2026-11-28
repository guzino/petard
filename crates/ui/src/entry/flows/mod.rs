// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Project flows shown in the shared `FlowSheet`. Each flow owns its form and `Job`, and
//! returns `FlowAction`s; `main.rs` runs the requests on worker threads.

pub mod local;
pub mod new_project;
pub mod open_project;

use crate::app_state::ProjectSpec;
use crate::entry::sheet::{self, Job};
use crate::theme::Tokens;
use eframe::egui;
use std::path::{Path, PathBuf};

pub use new_project::NewProjectFlow;
pub use open_project::{OpenProjectFlow, OpenTab};

/// Toolchain profiles the host accepts; `auto` only for folders it can inspect.
pub const TOOLCHAINS: &[(&str, &str)] = &[
    ("none", "None"),
    ("c-gnu", "C (GNU)"),
    ("python3", "Python 3"),
    ("node22", "Node 22"),
    ("rust-stable", "Rust"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlowAction {
    Close,
    Submit(ProjectSpec),
    OpenSandbox(String),
    Browse,
    Classify(PathBuf),
    RefreshSandbox,
    CancelImport,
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
}

pub enum Flow {
    New(NewProjectFlow),
    Open(OpenProjectFlow),
}

impl Flow {
    pub fn job(&self) -> &Job {
        match self {
            Self::New(f) => &f.job,
            Self::Open(f) => &f.job,
        }
    }

    pub fn job_mut(&mut self) -> &mut Job {
        match self {
            Self::New(f) => &mut f.job,
            Self::Open(f) => &mut f.job,
        }
    }

    fn title(&self) -> &'static str {
        match self {
            Self::New(_) => "New Project",
            Self::Open(_) => "Open Project",
        }
    }

    /// `true` when Esc should close the sheet; a running request keeps it open.
    pub fn on_escape(&self) -> bool {
        !self.job().busy()
    }

    pub fn show(&mut self, ctx: &egui::Context, t: &Tokens, env: &FlowEnv<'_>) -> Vec<FlowAction> {
        let busy = self.job().busy();
        let title = self.title();
        let out = sheet::show(ctx, t, title, title, busy, |ui| match self {
            Self::New(f) => f.show(ui, t, env),
            Self::Open(f) => f.show(ui, t, env),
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
            ui.add(egui::Spinner::new().size(12.0).color(t.purple));
            ui.label(egui::RichText::new(busy_text).size(12.0).color(t.muted));
        });
    } else if let Some(e) = job.error() {
        ui.add(egui::Label::new(egui::RichText::new(e).size(12.0).color(t.danger)).wrap());
    }
}
