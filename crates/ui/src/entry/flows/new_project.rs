// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! New Project (`Ctrl+N`): name + toolchain -> `POST /api/project { kind: "chat" }`.

use super::{status_line, FlowAction, FlowEnv, TOOLCHAINS};
use crate::app_state::ProjectSpec;
use crate::entry::sheet::{self, Job, JobEvent};
use crate::shell::TextInputOptions;
use crate::theme::Tokens;
use eframe::egui::{self, Key, Ui};

pub const DEFAULT_NAME: &str = "sandbox";
pub const NAME_MAX: usize = 64;

pub struct NewProjectFlow {
    pub name: String,
    pub toolchain: &'static str,
    pub job: Job,
    focus_name: bool,
}

/// Trimmed project name, or why it is not usable.
pub fn validate_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("Enter a project name.".into());
    }
    if name.chars().count() > NAME_MAX {
        return Err(format!("Use at most {NAME_MAX} characters."));
    }
    if name.chars().any(char::is_control) {
        return Err("The name cannot contain control characters.".into());
    }
    Ok(name.to_string())
}

impl NewProjectFlow {
    pub fn new(default_toolchain: &str) -> Self {
        let toolchain = TOOLCHAINS
            .iter()
            .map(|(id, _)| *id)
            .find(|id| *id == default_toolchain)
            .unwrap_or("none");
        Self {
            name: DEFAULT_NAME.into(),
            toolchain,
            job: Job::default(),
            focus_name: true,
        }
    }

    /// Validates the form and, when it is good, moves the job to `Submitting`.
    pub fn submit(&mut self) -> Option<ProjectSpec> {
        if !self.job.apply(JobEvent::Validate) {
            return None;
        }
        match validate_name(&self.name) {
            Ok(name) => {
                self.job.apply(JobEvent::Submit);
                Some(ProjectSpec::Chat {
                    name,
                    toolchain: self.toolchain.into(),
                })
            }
            Err(e) => {
                self.job.apply(JobEvent::Invalid(e));
                None
            }
        }
    }

    pub fn show(&mut self, ui: &mut Ui, t: &Tokens, env: &FlowEnv<'_>) -> Vec<FlowAction> {
        let mut out = Vec::new();
        let busy = self.job.busy();
        ui.spacing_mut().item_spacing.y = 6.0;
        sheet::field_label(ui, t, "NAME");
        let w = ui.available_width();
        let resp = sheet::text_field(
            ui,
            t,
            "new_project_name",
            &mut self.name,
            TextInputOptions::new("", w),
            !busy,
        );
        if self.focus_name {
            resp.request_focus();
            self.focus_name = false;
        }
        if resp.changed() {
            sheet::clamp_chars(&mut self.name, NAME_MAX);
            self.job.apply(JobEvent::Edit);
        }
        let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        ui.add_space(6.0);
        sheet::field_label(ui, t, "TOOLCHAIN");
        sheet::segmented(ui, t, &mut self.toolchain, TOOLCHAINS, !busy);
        ui.label(
            egui::RichText::new(
                "An empty project in the sandbox. Ask the agent to write code into it.",
            )
            .size(12.0)
            .color(t.muted),
        );
        ui.add_space(4.0);
        status_line(ui, t, &self.job, "Creating the project...");
        if !env.can_submit && !busy {
            ui.label(
                egui::RichText::new(env.blocked_reason)
                    .size(12.0)
                    .color(t.amber),
            );
        }
        let (create, cancel) =
            sheet::footer_buttons(ui, t, "Create", env.can_submit && !busy, "Cancel", !busy);
        if (create || (enter && env.can_submit)) && !busy {
            if let Some(spec) = self.submit() {
                out.push(FlowAction::Submit(spec));
            }
        }
        if cancel {
            out.push(FlowAction::Close);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::sheet::JobPhase;

    #[test]
    fn new_project_defaults_validate_and_submit_a_chat_spec() {
        let mut f = NewProjectFlow::new("python3");
        assert_eq!(f.name, "sandbox");
        assert_eq!(f.toolchain, "python3");
        assert_eq!(NewProjectFlow::new("cobol").toolchain, "none");

        assert_eq!(
            f.submit(),
            Some(ProjectSpec::Chat {
                name: "sandbox".into(),
                toolchain: "python3".into()
            })
        );
        assert_eq!(f.job.phase, JobPhase::Submitting);
        assert_eq!(f.submit(), None, "no double submit");

        let mut f = NewProjectFlow::new("none");
        f.name = "   ".into();
        assert_eq!(f.submit(), None);
        assert_eq!(f.job.error(), Some("Enter a project name."));
        f.name = "x".repeat(65);
        assert_eq!(f.submit(), None);
        assert_eq!(f.job.error(), Some("Use at most 64 characters."));
        f.name = "  demo  ".into();
        assert!(matches!(f.submit(), Some(ProjectSpec::Chat { name, .. }) if name == "demo"));
        assert_eq!(validate_name(&"y".repeat(64)).unwrap().len(), 64);
        assert!(validate_name("a\tb").is_err());
    }
}
