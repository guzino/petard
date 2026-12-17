// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Open Project (`Ctrl+O`): a folder on this machine (mapped in place or imported as a zip),
//! or a project already in the sandbox.

use super::local::{self, LocalClass};
use super::{FlowAction, FlowEnv, TOOLCHAINS};
use crate::app_state::{OpenPhase, OpenProgress, ProjectSpec};
use crate::entry::loading::{self, ErrorBannerAction};
use crate::entry::recents::{rel_time, ProjectList, SandboxProject};
use crate::entry::sheet::{self, Job, JobEvent, JobPhase};
use crate::entry::{fit_text, Elide, HOVER_FILL};
use crate::shell::{self, TextInputOptions};
use crate::theme::Tokens;
use eframe::egui::{self, Align2, CornerRadius, FontId, Key, Pos2, RichText, Sense, Ui, Vec2};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenTab {
    Local,
    Sandbox,
}

pub const TAB_LOCAL: &str = "On this machine";
pub const TAB_SANDBOX: &str = "In the sandbox";
pub const OPEN_NOW: &str = "Open now";
const SANDBOX_ROW_H: f32 = 40.0;

#[derive(Debug, Clone, Default)]
pub struct SandboxListState {
    pub loading: bool,
    pub error: Option<String>,
    pub list: Option<ProjectList>,
}

/// A sandbox row being renamed, or waiting for its delete to be confirmed (#291).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowEdit {
    Rename { id: String, draft: String },
    ConfirmDelete { id: String },
}

/// What a sandbox row's right-click menu asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RowPick {
    Open,
    CopyId,
    Reveal(PathBuf),
    Rename,
    Delete,
}

/// Preserved context for a failed sandbox open so the sheet can offer inline Retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedSandboxOpen {
    pub id: String,
    pub name: String,
    pub gone: bool,
}

pub struct OpenProjectFlow {
    pub tab: OpenTab,
    pub job: Job,
    pub path_text: String,
    /// Path the current classification belongs to.
    classified: String,
    pub class: Option<LocalClass>,
    pub name: String,
    name_touched: bool,
    pub toolchain: &'static str,
    pub picking: bool,
    pub sandbox: SandboxListState,
    /// Sandbox project this flow asked to open.
    pub opening_id: Option<String>,
    /// Last sandbox row whose open failed, kept for inline error + Retry.
    pub failed_sandbox: Option<FailedSandboxOpen>,
    /// The row being renamed or deleted from its menu.
    pub row_edit: Option<RowEdit>,
}

const AUTO: &str = "auto";

impl OpenProjectFlow {
    pub fn new(tab: OpenTab) -> Self {
        Self {
            tab,
            job: Job::default(),
            path_text: String::new(),
            classified: String::new(),
            class: None,
            name: String::new(),
            name_touched: false,
            toolchain: AUTO,
            picking: false,
            sandbox: SandboxListState::default(),
            opening_id: None,
            failed_sandbox: None,
            row_edit: None,
        }
    }

    pub fn sandbox_display_name(&self, id: &str) -> Option<String> {
        self.sandbox
            .list
            .as_ref()?
            .projects
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.display_name().to_string())
    }

    /// Clears in-flight sandbox open state atomically and records inline error/Retry context.
    pub fn on_open_failed(&mut self, error: String, gone: bool) {
        if let Some(id) = self.opening_id.take() {
            let mut name = id.clone();
            if let Some(list) = self.sandbox.list.as_mut() {
                if let Some(p) = list.projects.iter_mut().find(|p| p.id == id) {
                    name = p.display_name().to_string();
                    if gone {
                        p.exists_on_disk = false;
                    }
                }
            }
            self.failed_sandbox = Some(FailedSandboxOpen { id, name, gone });
        }
        self.job.apply(JobEvent::Fail(error));
    }

    /// Clears `opening_id` when a pending request vanishes without a result (e.g. guard cancel).
    pub fn clear_opening(&mut self) {
        self.opening_id = None;
    }

    fn active_progress(&self, env: &FlowEnv<'_>) -> Option<OpenProgress> {
        if let Some(progress) = env.open_progress {
            return Some(progress.clone());
        }
        if !self.job.busy() {
            return None;
        }
        let phase = match self.job.phase {
            JobPhase::Running => OpenPhase::WaitingForHost,
            _ => OpenPhase::RequestingOpen,
        };
        match self.tab {
            OpenTab::Sandbox => {
                let id = self.opening_id.clone();
                let name = id.as_deref().and_then(|id| self.sandbox_display_name(id));
                Some(OpenProgress::new(phase, id, name))
            }
            OpenTab::Local => Some(OpenProgress::new(
                phase,
                None,
                (!self.name.trim().is_empty()).then(|| self.name.trim().to_string()),
            )),
        }
    }

    /// A folder was picked, dropped or typed: show it and ask for its classification.
    pub fn choose_path(&mut self, path: PathBuf) -> Option<FlowAction> {
        if self.job.busy() {
            return None;
        }
        self.tab = OpenTab::Local;
        self.path_text = path.display().to_string();
        self.request_classify()
    }

    fn request_classify(&mut self) -> Option<FlowAction> {
        let text = self.path_text.trim().to_string();
        if text.is_empty() || text == self.classified {
            return None;
        }
        self.job.apply(JobEvent::Edit);
        self.job.apply(JobEvent::Validate);
        self.classified = text.clone();
        self.class = None;
        Some(FlowAction::Classify(PathBuf::from(text)))
    }

    /// Worker result for `FlowAction::Classify`; stale results (an older path) are dropped.
    pub fn set_class(&mut self, path: &str, class: LocalClass) {
        if path != self.classified {
            return;
        }
        match &class {
            LocalClass::Invalid(m) => {
                self.job.apply(JobEvent::Invalid(m.clone()));
            }
            LocalClass::Mapped { rel } => {
                self.job.apply(JobEvent::Valid);
                if !self.name_touched {
                    self.name = local::default_name(std::path::Path::new(rel));
                }
            }
            LocalClass::Import { path, .. } => {
                self.job.apply(JobEvent::Valid);
                if !self.name_touched {
                    self.name = local::default_name(path);
                }
            }
        }
        self.class = Some(class);
    }

    /// The spec for the classified folder, moving the job to `Submitting`.
    pub fn submit_local(&mut self) -> Option<ProjectSpec> {
        let name = super::new_project::validate_name(&self.name);
        let spec = match (&self.class, name) {
            (_, Err(e)) => {
                self.job.apply(JobEvent::Validate);
                self.job.apply(JobEvent::Invalid(e));
                return None;
            }
            (Some(LocalClass::Mapped { rel }), Ok(name)) => ProjectSpec::Local {
                name,
                source: rel.clone(),
                toolchain: self.toolchain.into(),
            },
            (Some(LocalClass::Import { path, .. }), Ok(name)) => ProjectSpec::Import {
                name,
                path: path.clone(),
                toolchain: self.toolchain.into(),
            },
            _ => return None,
        };
        if self.job.error().is_some() {
            self.job.apply(JobEvent::Edit);
        }
        self.job.apply(JobEvent::Submit).then_some(spec)
    }

    /// Opens a sandbox project, unless it is missing on disk or a request is running.
    pub fn open_sandbox(&mut self, id: &str) -> Option<FlowAction> {
        let p = self
            .sandbox
            .list
            .as_ref()?
            .projects
            .iter()
            .find(|p| p.id == id)?;
        if !p.exists_on_disk || self.job.busy() {
            return None;
        }
        if self.job.error().is_some() || self.job.phase == sheet::JobPhase::Validating {
            self.job = Job::default();
        }
        if !self.job.apply(JobEvent::Submit) {
            return None;
        }
        self.failed_sandbox = None;
        self.opening_id = Some(id.to_string());
        Some(FlowAction::OpenSandbox(id.to_string()))
    }

    pub fn show(&mut self, ui: &mut Ui, t: &Tokens, env: &FlowEnv<'_>) -> Vec<FlowAction> {
        let mut out = Vec::new();
        let busy = self.job.busy() || env.open_progress.is_some();
        let before = self.tab;
        sheet::segmented(
            ui,
            t,
            &mut self.tab,
            &[(OpenTab::Local, TAB_LOCAL), (OpenTab::Sandbox, TAB_SANDBOX)],
            !busy,
        );
        if self.tab != before {
            self.failed_sandbox = None;
            if self.job.error().is_some() {
                self.job.apply(JobEvent::Edit);
            }
            if self.tab == OpenTab::Sandbox && self.sandbox.list.is_none() && !self.sandbox.loading
            {
                out.push(FlowAction::RefreshSandbox);
            }
        }
        ui.add_space(10.0);
        match self.tab {
            OpenTab::Local => self.show_local(ui, t, env, &mut out),
            OpenTab::Sandbox => self.show_sandbox(ui, t, env, &mut out),
        }
        out
    }

    fn show_local(
        &mut self,
        ui: &mut Ui,
        t: &Tokens,
        env: &FlowEnv<'_>,
        out: &mut Vec<FlowAction>,
    ) {
        let busy = self.job.busy() || env.open_progress.is_some();
        ui.spacing_mut().item_spacing.y = 6.0;
        sheet::field_label(ui, t, "FOLDER");
        let browse_w = if local::PICKER_AVAILABLE { 84.0 } else { 0.0 };
        let mut commit = false;
        ui.horizontal(|ui| {
            let w = (ui.available_width() - browse_w).max(80.0);
            let resp = sheet::text_field(
                ui,
                t,
                "open_project_path",
                &mut self.path_text,
                TextInputOptions::new("Paste a folder path, or drop a folder here", w),
                !busy,
            );
            commit = resp.lost_focus();
            if local::PICKER_AVAILABLE
                && shell::themed_secondary_button(ui, t, "Browse...", !busy && !self.picking)
                    .clicked()
            {
                out.push(FlowAction::Browse);
            }
        });
        if env.hovering_files {
            ui.label(
                RichText::new("Drop to choose this folder")
                    .size(12.0)
                    .color(t.cyan),
            );
        }
        if commit || ui.input(|i| i.key_pressed(Key::Enter)) && !self.path_text.trim().is_empty() {
            if let Some(a) = self.request_classify() {
                out.push(a);
            }
        }

        let ws_note = match env.workspace_root {
            Some(ws) => format!("Folders under {} open in place.", ws.display()),
            None => format!(
                "No workspace/ folder found, so folders are imported as a copy. Set {} to open them in place.",
                local::WORKSPACE_ENV
            ),
        };
        ui.add(egui::Label::new(RichText::new(ws_note).size(11.5).color(t.muted)).wrap());

        if self.job.phase == sheet::JobPhase::Validating {
            ui.horizontal(|ui| {
                loading::paint_accent_spinner(ui, 12.0, crate::motion::reduce_motion());
                ui.label(
                    RichText::new("Checking the folder...")
                        .size(12.0)
                        .color(t.muted),
                );
            });
        }
        let (primary, detail) = match &self.class {
            Some(LocalClass::Mapped { rel }) => (
                Some("Open"),
                Some((
                    format!("Opens workspace/{rel} in place. No files are copied."),
                    t.cyan,
                )),
            ),
            Some(LocalClass::Import { files, raw_bytes, .. }) => (
                Some("Import and open"),
                Some((
                    format!(
                        "Outside workspace/: Petard packs {files} files ({}) into a zip of up to {} MiB and uploads a copy. Changes stay in the sandbox.",
                        local::mib(*raw_bytes),
                        local::MAX_IMPORT_ZIP_BYTES / (1024 * 1024)
                    ),
                    t.amber,
                )),
            ),
            _ => (None, None),
        };
        if let Some((text, color)) = detail {
            ui.add(egui::Label::new(RichText::new(text).size(12.0).color(color)).wrap());
            ui.add_space(4.0);
            sheet::field_label(ui, t, "NAME");
            let w = ui.available_width();
            let resp = sheet::text_field(
                ui,
                t,
                "open_project_name",
                &mut self.name,
                TextInputOptions::new("", w),
                !busy,
            );
            if resp.changed() {
                sheet::clamp_chars(&mut self.name, super::new_project::NAME_MAX);
                self.name_touched = true;
                self.job.apply(JobEvent::Edit);
            }
            sheet::field_label(ui, t, "TOOLCHAIN");
            let mut options = vec![(AUTO, "Detect")];
            options.extend_from_slice(TOOLCHAINS);
            sheet::segmented(ui, t, &mut self.toolchain, &options, !busy);
        }
        if let Some(progress) = self.active_progress(env) {
            let detail = match self.class {
                Some(LocalClass::Import { .. })
                    if self.job.phase == sheet::JobPhase::Submitting =>
                {
                    Some("Packing and uploading the folder...")
                }
                _ => None,
            };
            ui.add_space(4.0);
            loading::show_loading_card(ui, t, &progress, detail);
        } else if let Some(err) = self.job.error().map(str::to_string) {
            if self.class.is_some() {
                ui.add_space(4.0);
                let title = if self.name.trim().is_empty() {
                    "Could not open project".to_string()
                } else {
                    format!("Could not open {}", self.name.trim())
                };
                match loading::show_error_banner(ui, t, &title, &err, true, env.can_submit && !busy)
                {
                    ErrorBannerAction::Retry => {
                        if let Some(spec) = self.submit_local() {
                            out.push(FlowAction::Submit(spec));
                        }
                    }
                    ErrorBannerAction::Dismiss => {
                        self.job.apply(JobEvent::Edit);
                    }
                    ErrorBannerAction::None => {}
                }
            } else {
                ui.add(egui::Label::new(RichText::new(err).size(12.0).color(t.danger)).wrap());
            }
        }
        if !env.can_submit && !busy && primary.is_some() {
            ui.label(RichText::new(env.blocked_reason).size(12.0).color(t.amber));
        }
        let importing = busy && matches!(self.class, Some(LocalClass::Import { .. }));
        let secondary = if importing { "Stop import" } else { "Cancel" };
        let can_primary = primary.is_some()
            && env.can_submit
            && !busy
            && self.job.phase != sheet::JobPhase::Validating;
        let (go, back) = sheet::footer_buttons(
            ui,
            t,
            primary.unwrap_or("Open"),
            can_primary,
            secondary,
            !busy || (importing && self.job.phase == sheet::JobPhase::Submitting),
        );
        if go {
            if let Some(spec) = self.submit_local() {
                out.push(FlowAction::Submit(spec));
            }
        }
        if back {
            out.push(if importing {
                FlowAction::CancelJob
            } else {
                FlowAction::Close
            });
        }
    }

    fn show_sandbox(
        &mut self,
        ui: &mut Ui,
        t: &Tokens,
        env: &FlowEnv<'_>,
        out: &mut Vec<FlowAction>,
    ) {
        let busy = self.job.busy() || env.open_progress.is_some();
        ui.horizontal(|ui| {
            sheet::field_label(ui, t, "PROJECTS IN THE SANDBOX");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if shell::themed_ghost_button(ui, t, "Refresh", !self.sandbox.loading && !busy)
                    .clicked()
                {
                    out.push(FlowAction::RefreshSandbox);
                }
            });
        });
        if self.sandbox.loading {
            ui.label(RichText::new("Loading...").size(12.0).color(t.muted));
        }
        if let Some(e) = &self.sandbox.error {
            ui.add(egui::Label::new(RichText::new(e).size(12.0).color(t.danger)).wrap());
        }
        let rows: Vec<SandboxProject> = self
            .sandbox
            .list
            .as_ref()
            .map(|l| l.projects.clone())
            .unwrap_or_default();
        let active = self
            .sandbox
            .list
            .as_ref()
            .and_then(|l| l.active_project_id.clone());
        if self.sandbox.list.is_some() && rows.is_empty() {
            ui.label(
                RichText::new("No projects in the sandbox yet.")
                    .size(12.0)
                    .color(t.muted),
            );
        }
        let mut clicked = None;
        let editing = self.sandbox.loading || busy;
        for p in &rows {
            let is_active = active.as_deref() == Some(p.id.as_str());
            match self.row_edit.as_mut() {
                Some(RowEdit::Rename { id, draft }) if *id == p.id => {
                    match rename_row(ui, t, draft, !editing) {
                        Some(true) => {
                            out.push(FlowAction::RenameSandbox {
                                id: p.id.clone(),
                                name: draft.trim().to_string(),
                            });
                            self.row_edit = None;
                        }
                        Some(false) => self.row_edit = None,
                        None => {}
                    }
                    continue;
                }
                Some(RowEdit::ConfirmDelete { id }) if *id == p.id => {
                    match delete_row(ui, t, p, !editing) {
                        Some(true) => {
                            out.push(FlowAction::DeleteSandbox(p.id.clone()));
                            self.row_edit = None;
                        }
                        Some(false) => self.row_edit = None,
                        None => {}
                    }
                    continue;
                }
                _ => {}
            }
            let (open, pick) = sandbox_row(ui, t, p, is_active, env, busy, !editing);
            let open = open || pick == Some(RowPick::Open);
            if open {
                clicked = Some(p.id.clone());
            }
            match pick {
                Some(RowPick::CopyId) => ui.ctx().copy_text(p.id.clone()),
                Some(RowPick::Reveal(dir)) => out.push(FlowAction::ShowInExplorer(dir)),
                Some(RowPick::Rename) => {
                    self.row_edit = Some(RowEdit::Rename {
                        id: p.id.clone(),
                        draft: p.display_name().to_string(),
                    })
                }
                Some(RowPick::Delete) => {
                    self.row_edit = Some(RowEdit::ConfirmDelete { id: p.id.clone() })
                }
                Some(RowPick::Open) | None => {}
            }
        }
        if let Some(id) = clicked {
            if let Some(a) = self.open_sandbox(&id) {
                out.push(a);
            }
        }
        if let Some(progress) = self.active_progress(env) {
            ui.add_space(6.0);
            loading::show_loading_card(ui, t, &progress, None);
        } else if let Some(err) = self.job.error().map(str::to_string) {
            ui.add_space(6.0);
            let title = match &self.failed_sandbox {
                Some(f) if !f.name.is_empty() => format!("Could not open {}", f.name),
                _ => "Could not open project".into(),
            };
            let retry_id = self
                .failed_sandbox
                .as_ref()
                .filter(|f| !f.gone)
                .map(|f| f.id.clone());
            match loading::show_error_banner(
                ui,
                t,
                &title,
                &err,
                retry_id.is_some(),
                env.can_submit && !busy,
            ) {
                ErrorBannerAction::Retry => {
                    if let Some(id) = retry_id {
                        if let Some(a) = self.open_sandbox(&id) {
                            out.push(a);
                        }
                    }
                }
                ErrorBannerAction::Dismiss => {
                    self.failed_sandbox = None;
                    self.job.apply(JobEvent::Edit);
                }
                ErrorBannerAction::None => {}
            }
        }
        if !env.can_submit && !busy && !rows.is_empty() {
            ui.label(RichText::new(env.blocked_reason).size(12.0).color(t.amber));
        }
        let (_, back) = sheet::footer_buttons(ui, t, "", false, "Cancel", !busy);
        if back {
            out.push(FlowAction::Close);
        }
    }
}

/// Inline rename of a sandbox row: `Some(true)` saves (Enter or Save), `Some(false)` cancels
/// (Esc or Cancel).
fn rename_row(ui: &mut Ui, t: &Tokens, draft: &mut String, enabled: bool) -> Option<bool> {
    let mut result = None;
    ui.horizontal(|ui| {
        ui.set_min_height(SANDBOX_ROW_H);
        let w = (ui.available_width() - 150.0).max(120.0);
        let input = shell::themed_text_input(
            ui,
            t,
            "sandbox_rename",
            draft,
            TextInputOptions::new("Project name", w),
        );
        let field = &input.text_response;
        if !field.has_focus() && !field.lost_focus() && ui.memory(|m| m.focused().is_none()) {
            field.request_focus();
        }
        // The host takes 1 to 80 characters (`POST /project/rename`).
        let valid = (1..=80).contains(&draft.trim().chars().count());
        let enter = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        let escape = ui.input(|i| i.key_pressed(Key::Escape));
        if shell::themed_ghost_button(ui, t, "Cancel", true).clicked() || escape {
            result = Some(false);
        } else if (shell::themed_primary_button(ui, t, "Save", enabled && valid).clicked() || enter)
            && enabled
            && valid
        {
            result = Some(true);
        }
    });
    result
}

/// Inline confirmation before a sandbox project is deleted: `Some(true)` deletes,
/// `Some(false)` cancels.
fn delete_row(ui: &mut Ui, t: &Tokens, p: &SandboxProject, enabled: bool) -> Option<bool> {
    let mut result = None;
    ui.horizontal(|ui| {
        ui.set_min_height(SANDBOX_ROW_H);
        ui.add(
            egui::Label::new(
                RichText::new(format!(
                    "Delete {} and its files from the sandbox? This cannot be undone.",
                    p.display_name()
                ))
                .size(12.5)
                .color(t.danger),
            )
            .wrap(),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if shell::themed_danger_button(ui, t, "Delete", enabled).clicked() {
                result = Some(true);
            }
            if shell::themed_ghost_button(ui, t, "Cancel", true).clicked()
                || ui.input(|i| i.key_pressed(Key::Escape))
            {
                result = Some(false);
            }
        });
    });
    result
}

/// One flat sandbox row: `(clicked and openable, menu pick)`. Right-click opens its menu
/// (#291); `can_edit` allows Rename and Delete.
fn sandbox_row(
    ui: &mut Ui,
    t: &Tokens,
    p: &SandboxProject,
    active: bool,
    env: &FlowEnv<'_>,
    busy: bool,
    can_edit: bool,
) -> (bool, Option<RowPick>) {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, SANDBOX_ROW_H), Sense::click());
    let openable = p.exists_on_disk && env.can_submit && !busy;
    let painter = ui.painter();
    if resp.hovered() && openable {
        painter.rect_filled(
            rect,
            CornerRadius::same(crate::entry::ROW_RADIUS),
            HOVER_FILL,
        );
    }
    let y = rect.center().y;
    let mut right = rect.max.x - 8.0;
    let small = FontId::proportional(11.0);
    if p.last_opened_at_ms > 0 {
        let r = painter.text(
            Pos2::new(right, y),
            Align2::RIGHT_CENTER,
            rel_time(env.now_unix, p.last_opened_at_ms / 1000),
            small.clone(),
            t.muted,
        );
        right = r.min.x - 10.0;
    }
    if active {
        let r = painter.text(
            Pos2::new(right, y),
            Align2::RIGHT_CENTER,
            OPEN_NOW,
            small.clone(),
            t.cyan,
        );
        right = r.min.x - 10.0;
    }
    if !p.exists_on_disk {
        let r = painter.text(
            Pos2::new(right, y),
            Align2::RIGHT_CENTER,
            "missing",
            small.clone(),
            t.danger,
        );
        right = r.min.x - 10.0;
    }
    let kind = p.kind.to_ascii_uppercase();
    if !kind.is_empty() && kind != "CHAT" {
        let r = painter.text(
            Pos2::new(right, y),
            Align2::RIGHT_CENTER,
            kind,
            FontId::proportional(10.0),
            t.muted,
        );
        right = r.min.x - 10.0;
    }
    let font = FontId::proportional(13.0);
    let x = rect.min.x + 10.0;
    let name = fit_text(
        ui.ctx(),
        p.display_name(),
        &font,
        (right - x).max(0.0),
        Elide::End,
    );
    painter.text(
        Pos2::new(x, y),
        Align2::LEFT_CENTER,
        name,
        font,
        if p.exists_on_disk { t.ink } else { t.muted },
    );
    let resp = if p.exists_on_disk {
        resp.on_hover_text(format!(
            "{}\n{}",
            p.id,
            p.source_display.as_deref().unwrap_or("")
        ))
    } else {
        resp.on_hover_text("This project's files are missing in the sandbox.")
    };
    let local_dir = crate::resolve_project_workspace_root(
        env.workspace_root,
        Some(p.workspace_path.as_str()),
        &p.id,
    );
    let mut pick = None;
    shell::themed_context_menu(&resp, |ui| {
        let item = |ui: &mut Ui, label, enabled| {
            shell::themed_menu_item(ui, t, shell::MenuItem::new(label).enabled(enabled))
        };
        if item(ui, "Open", openable && !active) {
            pick = Some(RowPick::Open);
        }
        if item(ui, "Copy project id", true) {
            pick = Some(RowPick::CopyId);
        }
        if let Some(dir) = local_dir.as_ref() {
            if item(ui, "Show in Explorer", true) {
                pick = Some(RowPick::Reveal(dir.clone()));
            }
        }
        shell::themed_menu_separator(ui);
        if item(ui, "Rename...", can_edit) {
            pick = Some(RowPick::Rename);
        }
        // The open project cannot be deleted: close it first.
        let delete = shell::MenuItem::new("Delete...")
            .icon(shell::KitIcon::Trash)
            .enabled(can_edit && !active);
        if shell::themed_menu_item(ui, t, delete) {
            pick = Some(RowPick::Delete);
        }
    });
    (resp.clicked() && openable, pick)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::sheet::JobPhase;

    #[test]
    fn open_project_local_tab_renders_borderless_at_every_width() {
        use crate::widgets::overlay_test as ot;
        let t = Tokens::default();
        let env = FlowEnv::test();
        for width in ot::TIERS {
            let ctx = ot::context();
            let mut flow = super::super::Flow::Open(OpenProjectFlow::new(OpenTab::Local));
            let mut out = None;
            for _ in 0..2 {
                out = Some(ctx.run(ot::input(width, 760.0), |ctx| {
                    flow.show(ctx, &t, &env);
                }));
            }
            let out = out.unwrap();
            ot::assert_fits(&out, width, "Open Project");
            assert!(
                ot::assert_borderless(&out, "Open Project") >= 1,
                "sheet shell at {width}"
            );
            let texts = ot::texts(&out);
            assert!(texts.iter().any(|s| s == TAB_LOCAL), "{width}: {texts:?}");
        }
    }

    fn list() -> ProjectList {
        ProjectList {
            active_project_id: Some("p-a".into()),
            projects: vec![
                SandboxProject {
                    id: "p-a".into(),
                    name: "alpha".into(),
                    kind: "chat".into(),
                    exists_on_disk: true,
                    last_opened_at_ms: 1_795_852_800_000,
                    ..Default::default()
                },
                SandboxProject {
                    id: "p-b".into(),
                    name: "beta".into(),
                    kind: "clone".into(),
                    exists_on_disk: true,
                    ..Default::default()
                },
                SandboxProject {
                    id: "p-gone".into(),
                    name: "gone".into(),
                    kind: "upload".into(),
                    exists_on_disk: false,
                    ..Default::default()
                },
            ],
        }
    }

    #[test]
    fn local_mapped_and_import_classes_submit_the_right_spec() {
        let mut f = OpenProjectFlow::new(OpenTab::Local);
        let a = f
            .choose_path(PathBuf::from("C:\\repo\\workspace\\demo"))
            .unwrap();
        assert_eq!(
            a,
            FlowAction::Classify(PathBuf::from("C:\\repo\\workspace\\demo"))
        );
        assert_eq!(f.job.phase, JobPhase::Validating);
        assert!(
            f.choose_path(PathBuf::from("C:\\repo\\workspace\\demo"))
                .is_none(),
            "same path"
        );
        f.set_class("C:\\older", LocalClass::Invalid("stale".into()));
        assert_eq!(
            f.job.phase,
            JobPhase::Validating,
            "stale results are dropped"
        );
        f.set_class(
            "C:\\repo\\workspace\\demo",
            LocalClass::Mapped { rel: "demo".into() },
        );
        assert_eq!(f.name, "demo");
        assert_eq!(
            f.submit_local(),
            Some(ProjectSpec::Local {
                name: "demo".into(),
                source: "demo".into(),
                toolchain: "auto".into()
            })
        );
        assert!(f.job.busy());

        let mut f = OpenProjectFlow::new(OpenTab::Sandbox);
        // A dropped folder, as this OS spells it.
        #[cfg(windows)]
        const APP: &str = "D:\\desk\\app";
        #[cfg(not(windows))]
        const APP: &str = "/desk/app";
        f.choose_path(PathBuf::from(APP));
        assert_eq!(f.tab, OpenTab::Local, "a dropped folder switches tabs");
        f.set_class(
            APP,
            LocalClass::Import {
                path: PathBuf::from(APP),
                files: 3,
                raw_bytes: 10,
            },
        );
        f.toolchain = "python3";
        assert_eq!(
            f.submit_local(),
            Some(ProjectSpec::Import {
                name: "app".into(),
                path: PathBuf::from(APP),
                toolchain: "python3".into()
            })
        );

        let mut f = OpenProjectFlow::new(OpenTab::Local);
        f.choose_path(PathBuf::from("C:\\nope"));
        f.set_class("C:\\nope", LocalClass::Invalid("Folder not found.".into()));
        assert_eq!(f.job.error(), Some("Folder not found."));
        assert_eq!(f.submit_local(), None);
    }

    #[test]
    fn sandbox_open_skips_missing_projects_and_tracks_the_request() {
        let mut f = OpenProjectFlow::new(OpenTab::Sandbox);
        assert_eq!(f.open_sandbox("p-a"), None, "no list yet");
        f.sandbox.list = Some(list());
        assert_eq!(f.open_sandbox("p-gone"), None);
        assert_eq!(
            f.open_sandbox("p-b"),
            Some(FlowAction::OpenSandbox("p-b".into()))
        );
        assert_eq!(f.opening_id.as_deref(), Some("p-b"));
        assert_eq!(f.open_sandbox("p-a"), None, "one request at a time");
    }

    #[test]
    fn sandbox_tab_tags_the_active_project_open_now() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut f = OpenProjectFlow::new(OpenTab::Sandbox);
        f.sandbox.list = Some(list());
        let env = FlowEnv {
            now_unix: 1_795_852_800 + 120,
            ..FlowEnv::test()
        };
        let mut texts = Vec::new();
        for _ in 0..2 {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        Pos2::ZERO,
                        Vec2::new(900.0, 700.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    let mut flow = super::super::Flow::Open(std::mem::replace(
                        &mut f,
                        OpenProjectFlow::new(OpenTab::Sandbox),
                    ));
                    flow.show(ctx, &t, &env);
                    if let super::super::Flow::Open(back) = flow {
                        f = back;
                    }
                },
            );
            texts = out
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::epaint::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                    _ => None,
                })
                .collect();
        }
        for want in [
            TAB_LOCAL,
            TAB_SANDBOX,
            "alpha",
            "beta",
            OPEN_NOW,
            "CLONE",
            "missing",
            "2 min ago",
        ] {
            assert!(texts.iter().any(|s| s == want), "{want}: {texts:?}");
        }
        assert_eq!(texts.iter().filter(|s| *s == OPEN_NOW).count(), 1);
    }

    #[test]
    fn local_tab_says_when_folders_are_imported_and_esc_respects_busy_jobs() {
        let mut f = super::super::Flow::Open(OpenProjectFlow::new(OpenTab::Local));
        assert!(f.on_escape());
        f.job_mut().apply(JobEvent::Submit);
        assert!(!f.on_escape(), "Esc does not abandon a running request");
        f.job_mut().apply(JobEvent::Fail("x".into()));
        assert!(f.on_escape());
    }

    #[test]
    fn sandbox_tab_renders_loading_card_while_opening_and_recovers_on_failure() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut f = OpenProjectFlow::new(OpenTab::Sandbox);
        f.sandbox.list = Some(list());
        assert_eq!(
            f.open_sandbox("p-b"),
            Some(FlowAction::OpenSandbox("p-b".into()))
        );
        let progress = OpenProgress::new(
            OpenPhase::WaitingForHost,
            Some("p-b".into()),
            Some("beta".into()),
        );
        let env = FlowEnv {
            open_progress: Some(&progress),
            ..FlowEnv::test()
        };
        let mut texts = Vec::new();
        for _ in 0..2 {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        Pos2::ZERO,
                        Vec2::new(900.0, 700.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    let mut flow = super::super::Flow::Open(std::mem::replace(
                        &mut f,
                        OpenProjectFlow::new(OpenTab::Sandbox),
                    ));
                    flow.show(ctx, &t, &env);
                    if let super::super::Flow::Open(back) = flow {
                        f = back;
                    }
                },
            );
            texts = out
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::epaint::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                    _ => None,
                })
                .collect();
        }
        assert!(texts.iter().any(|s| s == "Opening beta"), "{texts:?}");
        assert!(texts.iter().any(|s| s == "Opening project"), "{texts:?}");

        // Failure clears opening_id atomically and displays inline error + Retry.
        f.on_open_failed("Could not reach the sandbox".into(), false);
        assert!(f.opening_id.is_none());
        assert_eq!(
            f.failed_sandbox.as_ref().map(|x| x.id.as_str()),
            Some("p-b")
        );
        let idle_env = FlowEnv::test();
        for _ in 0..2 {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        Pos2::ZERO,
                        Vec2::new(900.0, 700.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    let mut flow = super::super::Flow::Open(std::mem::replace(
                        &mut f,
                        OpenProjectFlow::new(OpenTab::Sandbox),
                    ));
                    flow.show(ctx, &t, &idle_env);
                    if let super::super::Flow::Open(back) = flow {
                        f = back;
                    }
                },
            );
            texts = out
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::epaint::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                    _ => None,
                })
                .collect();
        }
        for want in [
            "Could not open beta",
            "Could not reach the sandbox",
            "Retry",
            "Dismiss",
        ] {
            assert!(texts.iter().any(|s| s == want), "{want}: {texts:?}");
        }

        // Gone failure marks the sandbox row missing without losing the sheet.
        assert_eq!(
            f.open_sandbox("p-b"),
            Some(FlowAction::OpenSandbox("p-b".into()))
        );
        f.on_open_failed("That project is no longer in the sandbox.".into(), true);
        assert!(f.opening_id.is_none());
        let beta = f
            .sandbox
            .list
            .as_ref()
            .unwrap()
            .projects
            .iter()
            .find(|p| p.id == "p-b")
            .unwrap();
        assert!(!beta.exists_on_disk);
    }

    /// The sandbox row menu (#291): Copy project id, Rename inline, Delete after a confirm;
    /// the open project cannot be deleted.
    #[test]
    fn esc_cancels_a_row_edit_before_it_closes_the_sheet() {
        let mut flow = super::super::Flow::Open(OpenProjectFlow::new(OpenTab::Sandbox));
        assert!(
            !flow.cancel_row_edit(),
            "nothing to cancel: Esc closes the sheet"
        );
        for edit in [
            RowEdit::Rename {
                id: "p1".into(),
                draft: "new".into(),
            },
            RowEdit::ConfirmDelete { id: "p1".into() },
        ] {
            if let super::super::Flow::Open(f) = &mut flow {
                f.row_edit = Some(edit);
            }
            assert!(flow.cancel_row_edit(), "Esc cancels the row edit");
            assert!(
                matches!(&flow, super::super::Flow::Open(f) if f.row_edit.is_none()),
                "and the sheet stays"
            );
        }
    }

    #[test]
    fn sandbox_row_menu_copies_renames_and_deletes() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let mut f = OpenProjectFlow::new(OpenTab::Sandbox);
        f.sandbox.list = Some(list());
        let env = FlowEnv::test();
        let frame = |f: &mut OpenProjectFlow, events: Vec<egui::Event>| {
            let mut acts = Vec::new();
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        Pos2::ZERO,
                        Vec2::new(900.0, 700.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    let mut flow = super::super::Flow::Open(std::mem::replace(
                        f,
                        OpenProjectFlow::new(OpenTab::Sandbox),
                    ));
                    acts = flow.show(ctx, &t, &env);
                    if let super::super::Flow::Open(back) = flow {
                        *f = back;
                    }
                },
            );
            // Accessible nodes first: they know whether an item is enabled.
            let mut found: Vec<(String, Pos2, bool)> = Vec::new();
            if let Some(u) = out.platform_output.accesskit_update.as_ref() {
                for (_, n) in &u.nodes {
                    if let (Some(l), Some(b)) = (n.label(), n.bounds()) {
                        let c =
                            Pos2::new(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32);
                        found.push((l.to_string(), c, !n.is_disabled()));
                    }
                }
            }
            found.extend(out.shapes.iter().filter_map(|c| match &c.shape {
                egui::epaint::Shape::Text(ts) => Some((
                    ts.galley.text().to_string(),
                    ts.pos + ts.galley.rect.center().to_vec2(),
                    true,
                )),
                _ => None,
            }));
            let copied = out.platform_output.commands.iter().find_map(|c| match c {
                egui::OutputCommand::CopyText(s) => Some(s.clone()),
                _ => None,
            });
            (found, acts, copied)
        };
        let click = |pos: Pos2, button| {
            let ev = |pressed| egui::Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            vec![
                vec![egui::Event::PointerMoved(pos), ev(true)],
                vec![ev(false)],
                vec![],
            ]
        };
        let at = |found: &[(String, Pos2, bool)], label: &str| {
            found
                .iter()
                .find(|(l, _, _)| l == label)
                .map(|(_, p, on)| (*p, *on))
                .unwrap_or_else(|| {
                    panic!(
                        "no {label}: {:?}",
                        found.iter().map(|f| &f.0).collect::<Vec<_>>()
                    )
                })
        };
        let menu = |f: &mut OpenProjectFlow, row: &str| {
            let (found, _, _) = frame(f, vec![]);
            let mut last = (Vec::new(), Vec::new(), None);
            for e in click(at(&found, row).0, egui::PointerButton::Secondary) {
                last = frame(f, e);
            }
            last.0
        };

        // The sheet sizes itself on its first frames.
        for _ in 0..3 {
            frame(&mut f, vec![]);
        }
        // The open project: everything but Open and Delete.
        let found = menu(&mut f, "alpha");
        assert!(
            !at(&found, "Delete...").1,
            "the open project cannot be deleted"
        );
        assert!(at(&found, "Rename...").1);
        let mut copied = None;
        for e in click(
            at(&found, "Copy project id").0,
            egui::PointerButton::Primary,
        ) {
            copied = copied.or(frame(&mut f, e).2);
        }
        assert_eq!(copied.as_deref(), Some("p-a"));

        // Rename beta inline: Enter saves the trimmed name.
        let found = menu(&mut f, "beta");
        for e in click(at(&found, "Rename...").0, egui::PointerButton::Primary) {
            frame(&mut f, e);
        }
        assert!(matches!(&f.row_edit, Some(RowEdit::Rename { id, .. }) if id == "p-b"));
        frame(&mut f, vec![]);
        let key = |k, m| egui::Event::Key {
            key: k,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: m,
        };
        frame(&mut f, vec![key(Key::A, egui::Modifiers::COMMAND)]);
        frame(&mut f, vec![egui::Event::Text(" bravo ".into())]);
        let (_, acts, _) = frame(&mut f, vec![key(Key::Enter, egui::Modifiers::NONE)]);
        assert_eq!(
            acts,
            [FlowAction::RenameSandbox {
                id: "p-b".into(),
                name: "bravo".into()
            }]
        );
        assert_eq!(f.row_edit, None);

        // Delete asks first; Cancel keeps it, Delete sends it.
        for confirm in ["Cancel", "Delete"] {
            let found = menu(&mut f, "beta");
            assert!(at(&found, "Delete...").1);
            for e in click(at(&found, "Delete...").0, egui::PointerButton::Primary) {
                frame(&mut f, e);
            }
            let (found, _, _) = frame(&mut f, vec![]);
            let warning = found
                .iter()
                .find(|(l, _, _)| l.contains("cannot be undone"))
                .map(|(_, p, _)| *p)
                .expect("the confirm dialog");
            // The dialog's button, not the sheet footer's own "Cancel" behind it: both are
            // named in the accessibility tree (#993 M1).
            let button = found
                .iter()
                .filter(|(l, _, _)| l == confirm)
                .map(|(_, p, _)| *p)
                .min_by(|a, b| a.distance(warning).total_cmp(&b.distance(warning)))
                .unwrap_or_else(|| panic!("no {confirm} in the dialog"));
            let mut acts = Vec::new();
            for e in click(button, egui::PointerButton::Primary) {
                acts.extend(frame(&mut f, e).1);
            }
            let want: Vec<FlowAction> = if confirm == "Delete" {
                vec![FlowAction::DeleteSandbox("p-b".into())]
            } else {
                vec![]
            };
            assert_eq!(acts, want, "{confirm}");
            assert_eq!(f.row_edit, None);
        }
    }
}
