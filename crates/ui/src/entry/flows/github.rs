// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Connect GitHub: the local `gh` sign-in, a searchable repository picker, and `Clone and
//! open`, which hands the URL to the Clone sheet. The `gh` sign-in only lists repositories
//! on this machine; no token from it goes to petard-host. A private repository clones with
//! the GitHub read token set in Settings > Connection, which petard-host holds (#979).

use super::clone::{parse_clone_url, validate_branch};
use super::{FlowAction, FlowEnv};
use crate::entry::sheet::{self, Job, JobEvent};
use crate::github::{self, GhAuthStatus, GithubRepo, RepoFilter, RepoScope};
use crate::shell::{self, TextInputOptions};
use crate::theme::Tokens;
use eframe::egui::{self, RichText, Ui};

pub const LIST_STEP: usize = 100;
pub const LIST_MAX: usize = 1000;
const READ_TOKEN_HINT: &str =
    "Private repositories clone with the GitHub read token in Settings > Connection.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Mine,
    Org,
}

/// `owner/repo` or a GitHub HTTPS URL, as a credential-free clone URL.
pub fn normalize_repo_input(raw: &str) -> Result<String, String> {
    let s = raw.trim().trim_end_matches('/');
    if s.is_empty() {
        return Err("Enter owner/repo or a GitHub URL.".into());
    }
    let url = if s.contains("://") {
        s.to_string()
    } else {
        let mut parts = s.split('/');
        let ok_part = |p: &str| {
            !p.is_empty()
                && p.len() <= 100
                && !p.starts_with(['-', '.'])
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        match (parts.next(), parts.next(), parts.next()) {
            (Some(o), Some(r), None) if ok_part(o) && ok_part(r) => {
                format!("https://github.com/{o}/{r}")
            }
            _ => return Err("Enter owner/repo or a GitHub URL.".into()),
        }
    };
    let parsed = parse_clone_url(&url)?;
    if parsed.has_credentials {
        return Err("Leave credentials out of the URL; use the token field instead.".into());
    }
    if !parsed.github {
        return Err("That is not a github.com repository. Use Clone Repo for other hosts.".into());
    }
    Ok(parsed.clean)
}

/// What the gh CLI sign-in is for in this sheet, and nothing more.
const GH_LIST_ONLY: &str = "used only to list repositories to clone";

pub struct GithubFlow {
    pub job: Job,
    /// `None` while `gh auth status` runs.
    pub status: Option<GhAuthStatus>,
    pub repos: Vec<GithubRepo>,
    pub loading: bool,
    pub list_error: Option<String>,
    pub query: String,
    pub scope: Scope,
    pub private_only: bool,
    pub org: String,
    pub limit: usize,
    pub selected: Option<String>,
    pub branch: String,
    /// Not signed in: `owner/repo` or URL.
    pub manual: String,
    /// The GitHub read token status line; `None` while it is read.
    session: Option<Result<crate::github_session::SessionView, String>>,
}

impl Default for GithubFlow {
    fn default() -> Self {
        Self::new()
    }
}

impl GithubFlow {
    pub fn new() -> Self {
        Self {
            job: Job::default(),
            status: None,
            repos: Vec::new(),
            loading: false,
            list_error: None,
            query: String::new(),
            scope: Scope::Mine,
            private_only: false,
            org: String::new(),
            limit: LIST_STEP,
            selected: None,
            branch: String::new(),
            manual: String::new(),
            session: None,
        }
    }

    pub fn on_session(&mut self, result: Result<crate::github_session::SessionView, String>) {
        self.session = Some(result);
    }

    pub fn login(&self) -> Option<&str> {
        match &self.status {
            Some(GhAuthStatus::Authenticated { login, .. }) => Some(login),
            _ => None,
        }
    }

    fn list_action(&mut self) -> Option<FlowAction> {
        let owner = match self.scope {
            Scope::Mine => None,
            Scope::Org => {
                let o = self.org.trim();
                if o.is_empty() {
                    self.list_error =
                        Some("Enter an organization to list its repositories.".into());
                    return None;
                }
                Some(o.to_string())
            }
        };
        self.loading = true;
        self.list_error = None;
        Some(FlowAction::GhList {
            owner,
            limit: self.limit,
        })
    }

    /// `gh auth status` finished; signed in starts the repository list.
    pub fn on_status(&mut self, status: GhAuthStatus) -> Option<FlowAction> {
        let signed_in = matches!(status, GhAuthStatus::Authenticated { .. });
        self.status = Some(status);
        if signed_in {
            self.list_action()
        } else {
            None
        }
    }

    pub fn on_repos(&mut self, result: Result<Vec<GithubRepo>, String>) {
        self.loading = false;
        match result {
            Ok(r) => {
                self.repos = r;
                self.list_error = None;
            }
            Err(e) => self.list_error = Some(e),
        }
    }

    pub fn visible(&self) -> Vec<GithubRepo> {
        github::filter_repos(
            &self.repos,
            &RepoFilter {
                query: self.query.clone(),
                scope: match self.scope {
                    Scope::Mine => RepoScope::Mine,
                    Scope::Org => RepoScope::Org,
                },
                private_only: self.private_only,
                current_login: self.login().map(str::to_string),
            },
        )
    }

    fn fail(&mut self, msg: String) -> Option<FlowAction> {
        self.job.apply(JobEvent::Validate);
        self.job.apply(JobEvent::Invalid(msg));
        None
    }

    /// `Clone and open` on the selected repository. No credential is handed on: petard-host
    /// clones a private one with its GitHub read token.
    pub fn clone_selected(&mut self) -> Option<FlowAction> {
        let name = self.selected.clone()?;
        let repo = self
            .repos
            .iter()
            .find(|r| r.name_with_owner == name)?
            .clone();
        let branch = match validate_branch(&self.branch) {
            Ok(b) => b.or_else(|| repo.default_branch.clone()),
            Err(e) => return self.fail(e),
        };
        let url = match normalize_repo_input(&repo.url) {
            Ok(u) => u,
            Err(e) => return self.fail(e),
        };
        Some(FlowAction::OpenClone { url, branch })
    }

    /// Not signed in: `owner/repo` or a GitHub URL, with no credential.
    pub fn clone_manual(&mut self) -> Option<FlowAction> {
        let url = match normalize_repo_input(&self.manual) {
            Ok(u) => u,
            Err(e) => return self.fail(e),
        };
        let branch = match validate_branch(&self.branch) {
            Ok(b) => b,
            Err(e) => return self.fail(e),
        };
        Some(FlowAction::OpenClone { url, branch })
    }

    fn show_session_line(&self, ui: &mut Ui, t: &Tokens) {
        egui::Frame::NONE
            .fill(egui::Color32::from_rgb(0x0B, 0x0D, 0x11))
            .inner_margin(egui::Margin::symmetric(8, 6))
            .show(ui, |ui| match &self.session {
                None => {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().size(12.0).color(shell::ACCENT));
                        ui.label(
                            RichText::new("Checking the GitHub read token...")
                                .size(12.5)
                                .color(t.muted),
                        );
                    });
                }
                Some(Ok(view)) => {
                    ui.label(RichText::new(&view.text).size(12.5).color(t.ink));
                    if !view.connected {
                        ui.add(
                            egui::Label::new(
                                RichText::new(READ_TOKEN_HINT).size(12.0).color(t.muted),
                            )
                            .wrap(),
                        );
                    }
                }
                Some(Err(err)) => {
                    ui.add(egui::Label::new(RichText::new(err).size(12.0).color(t.danger)).wrap());
                }
            });
    }

    pub fn show(&mut self, ui: &mut Ui, t: &Tokens, env: &FlowEnv<'_>) -> Vec<FlowAction> {
        self.show_session_line(ui, t);
        let mut out = Vec::new();
        ui.spacing_mut().item_spacing.y = 6.0;
        match self.status.clone() {
            None => {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(12.0).color(shell::ACCENT));
                    ui.label(
                        RichText::new("Checking the GitHub CLI sign-in...")
                            .size(12.5)
                            .color(t.muted),
                    );
                });
            }
            Some(GhAuthStatus::Authenticated { login, .. }) => {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("gh CLI signed in as {login}: {GH_LIST_ONLY}"))
                            .size(13.0)
                            .color(t.ink),
                    );
                    if shell::themed_ghost_button(ui, t, "Refresh", !self.loading).clicked() {
                        out.extend(self.list_action());
                    }
                });
                self.show_picker(ui, t, env, &mut out);
            }
            Some(GhAuthStatus::NotAuthenticated { .. }) => {
                ui.label(RichText::new("Not signed in").size(13.0).color(t.ink));
                ui.label(
                    RichText::new(
                        "Run gh auth login in a terminal, then press Check again to browse your repositories. Or name one repository below.",
                    )
                    .size(12.0)
                    .color(t.muted),
                );
                self.show_manual(ui, t, env, &mut out);
            }
            Some(GhAuthStatus::GhNotInstalled) => {
                ui.label(
                    RichText::new("The GitHub CLI (gh) is not installed")
                        .size(13.0)
                        .color(t.ink),
                );
                ui.label(
                    RichText::new(
                        "Install it from cli.github.com and run gh auth login to browse your repositories. Or name one repository below.",
                    )
                    .size(12.0)
                    .color(t.muted),
                );
                self.show_manual(ui, t, env, &mut out);
            }
        }
        out
    }

    fn show_picker(
        &mut self,
        ui: &mut Ui,
        t: &Tokens,
        env: &FlowEnv<'_>,
        out: &mut Vec<FlowAction>,
    ) {
        let busy = self.job.busy();
        let w = ui.available_width();
        shell::themed_search_input(
            ui,
            t,
            "github_repo_search",
            &mut self.query,
            "Search repositories",
            w,
        );
        ui.horizontal(|ui| {
            let changed = sheet::segmented(
                ui,
                t,
                &mut self.scope,
                &[(Scope::Mine, "Mine"), (Scope::Org, "Org")],
                !busy,
            );
            shell::themed_checkbox(ui, t, &mut self.private_only, "Private");
            if changed {
                self.selected = None;
                self.repos.clear();
                if self.scope == Scope::Mine {
                    out.extend(self.list_action());
                }
            }
        });
        if self.scope == Scope::Org {
            ui.horizontal(|ui| {
                let org_w = (ui.available_width() - 60.0).max(80.0);
                let enter = shell::themed_text_input(
                    ui,
                    t,
                    "github_org",
                    &mut self.org,
                    TextInputOptions::new("Organization, e.g. rust-lang", org_w),
                )
                .text_response
                .lost_focus()
                    && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if (shell::themed_secondary_button(ui, t, "List", true).clicked() || enter)
                    && !self.loading
                {
                    out.extend(self.list_action());
                }
            });
        }
        if let Some(e) = &self.list_error {
            ui.add(egui::Label::new(RichText::new(e).size(12.0).color(t.danger)).wrap());
        }
        let rows = self.visible();
        egui::ScrollArea::vertical()
            .max_height(220.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                if self.loading {
                    ui.add(egui::Spinner::new().size(12.0).color(shell::ACCENT));
                } else if rows.is_empty() {
                    ui.label(
                        RichText::new("No repositories match.")
                            .size(12.0)
                            .color(t.muted),
                    );
                }
                for r in &rows {
                    let sel = self.selected.as_deref() == Some(r.name_with_owner.as_str());
                    let mut text = r.name_with_owner.clone();
                    if r.is_private {
                        text.push_str("   private");
                    }
                    let resp = ui
                        .add_enabled_ui(!busy, |ui| {
                            shell::themed_selectable(ui, t, sel, &text, true)
                        })
                        .inner
                        .on_hover_text(r.description.clone().unwrap_or_default());
                    if resp.clicked() {
                        self.selected = Some(r.name_with_owner.clone());
                        self.branch.clear();
                    }
                }
                if !self.loading
                    && self.repos.len() >= self.limit
                    && self.limit < LIST_MAX
                    && shell::themed_ghost_button(ui, t, "Load more", true).clicked()
                {
                    self.limit = (self.limit + LIST_STEP).min(LIST_MAX);
                    out.extend(self.list_action());
                }
            });
        sheet::field_label(ui, t, "BRANCH (OPTIONAL)");
        let default_branch = self
            .selected
            .as_deref()
            .and_then(|s| self.repos.iter().find(|r| r.name_with_owner == s))
            .and_then(|r| r.default_branch.clone())
            .unwrap_or_else(|| "Default branch".into());
        if sheet::text_field(
            ui,
            t,
            "github_branch",
            &mut self.branch,
            TextInputOptions::new(&default_branch, w),
            true,
        )
        .changed()
        {
            self.job.apply(JobEvent::Edit);
        }
        if let Some(e) = self.job.error() {
            ui.label(RichText::new(e).size(12.0).color(t.danger));
        }
        if !env.can_submit {
            ui.label(RichText::new(env.blocked_reason).size(12.0).color(t.amber));
        }
        let (go, back) = sheet::footer_buttons(
            ui,
            t,
            "Clone and open",
            env.can_submit && self.selected.is_some(),
            "Cancel",
            true,
        );
        if go {
            out.extend(self.clone_selected());
        }
        if back {
            out.push(FlowAction::Close);
        }
    }

    fn show_manual(
        &mut self,
        ui: &mut Ui,
        t: &Tokens,
        env: &FlowEnv<'_>,
        out: &mut Vec<FlowAction>,
    ) {
        if shell::themed_secondary_button(ui, t, "Check again", true).clicked() {
            self.status = None;
            out.push(FlowAction::GhStatus);
        }
        ui.add_space(4.0);
        let w = ui.available_width();
        sheet::field_label(ui, t, "REPOSITORY");
        let mut edited = sheet::text_field(
            ui,
            t,
            "github_manual_repo",
            &mut self.manual,
            TextInputOptions::new("owner/repo or https://github.com/owner/repo", w),
            true,
        )
        .changed();
        sheet::field_label(ui, t, "BRANCH (OPTIONAL)");
        edited |= sheet::text_field(
            ui,
            t,
            "github_manual_branch",
            &mut self.branch,
            TextInputOptions::new("Default branch", w),
            true,
        )
        .changed();
        if edited {
            self.job.apply(JobEvent::Edit);
        }
        if let Some(e) = self.job.error() {
            ui.label(RichText::new(e).size(12.0).color(t.danger));
        }
        if !env.can_submit {
            ui.label(RichText::new(env.blocked_reason).size(12.0).color(t.amber));
        }
        let (go, back) = sheet::footer_buttons(
            ui,
            t,
            "Clone and open",
            env.can_submit && !self.manual.trim().is_empty(),
            "Cancel",
            true,
        );
        if go {
            out.extend(self.clone_manual());
        }
        if back {
            out.push(FlowAction::Close);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(nwo: &str, private: bool, owner: &str, org: bool) -> GithubRepo {
        GithubRepo {
            name: nwo.rsplit('/').next().unwrap().into(),
            name_with_owner: nwo.into(),
            url: format!("https://github.com/{nwo}"),
            is_private: private,
            default_branch: Some("main".into()),
            description: Some(format!("about {nwo}")),
            updated_at: None,
            owner_login: owner.into(),
            is_org: org,
        }
    }

    fn signed_in() -> GhAuthStatus {
        GhAuthStatus::Authenticated {
            login: "alice".into(),
            host: "github.com".into(),
            scopes: vec!["repo".into()],
        }
    }

    fn render(f: &mut GithubFlow) -> Vec<FlowAction> {
        let ctx = egui::Context::default();
        let env = FlowEnv::test();
        let mut actions = Vec::new();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                actions = f.show(ui, &Tokens::default(), &env);
            });
        });
        actions
    }

    #[test]
    fn the_two_github_sign_ins_are_named_so_they_never_contradict() {
        // #993 M5: "Not connected [Connect]" sat over "Signed in as alice via gh". The
        // session line names the read token petard-host holds (#979); the gh line says it
        // only lists repositories.
        let mut f = GithubFlow::new();
        f.on_status(signed_in());
        f.on_session(Ok(crate::github_session::SessionView::default()));
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let env = FlowEnv::test();
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = f.show(ui, &Tokens::default(), &env);
                });
            }));
        }
        let out = out.unwrap();
        let texts: Vec<String> = out
            .platform_output
            .accesskit_update
            .unwrap()
            .nodes
            .iter()
            .filter_map(|(_, n)| n.label().or(n.value()).map(str::to_string))
            .collect();
        assert!(
            texts.iter().any(|t| t == "No GitHub read token"),
            "session bar unnamed: {texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|t| *t == format!("gh CLI signed in as alice: {GH_LIST_ONLY}")),
            "gh line does not say what it is for: {texts:?}"
        );
        assert!(!texts.iter().any(|t| t == "Not connected"), "{texts:?}");
    }

    #[test]
    fn the_github_sheet_grows_past_its_spinner_and_keeps_the_search_field_inside() {
        // #993 M4: at 1024 the sheet kept the height of its first (spinner) pass, about
        // 90 pt, and the search field's text was painted below the sheet's border.
        let mut f = GithubFlow::new();
        let ctx = egui::Context::default();
        ctx.options_mut(|o| o.max_passes = std::num::NonZeroUsize::new(1).unwrap());
        let t = Tokens::default();
        let env = FlowEnv::test();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 640.0));
        let frame = |f: &mut GithubFlow| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    sheet::show(ctx, &t, "github", "Connect GitHub", false, |ui| {
                        f.show(ui, &t, &env)
                    });
                },
            )
        };
        for _ in 0..12 {
            frame(&mut f);
        }
        f.on_status(signed_in());
        // The first pass after the status arrives, then a settled one.
        for pass in 0..2 {
            let out = frame(&mut f);
            let rects = sheet::rect_shapes(&out.shapes);
            let panel = rects
                .iter()
                .filter(|r| r.fill.to_opaque() == shell::SHELL_BG.to_opaque())
                .map(|r| r.rect)
                .reduce(|a, b| if a.area() >= b.area() { a } else { b })
                .expect("sheet panel");
            assert!(
                panel.height() > 160.0,
                "pass {pass}: the sheet is {panel:?}"
            );
            let mut search = None;
            for c in &out.shapes {
                if let egui::epaint::Shape::Text(ts) = &c.shape {
                    let r = egui::Rect::from_min_size(ts.pos, ts.galley.size());
                    let seen = r.intersect(c.clip_rect);
                    if seen.is_positive() {
                        assert!(
                            panel.expand(0.5).contains_rect(seen),
                            "pass {pass}: {:?} painted at {seen:?}, outside the sheet {panel:?}",
                            ts.galley.text()
                        );
                    }
                    if ts.galley.text() == "Search repositories" {
                        search = Some(seen);
                    }
                }
            }
            let search = search.expect("search hint painted");
            assert!(
                search.is_positive() && search.height() > 8.0,
                "pass {pass}: the search field is clipped away: {search:?}"
            );
        }
    }

    #[test]
    fn manual_form_uses_kit_inputs_and_has_no_token_field() {
        let mut f = GithubFlow::new();
        f.on_status(GhAuthStatus::GhNotInstalled);
        let ctx = egui::Context::default();
        let env = FlowEnv::test();
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    f.show(ui, &Tokens::default(), &env);
                });
            }));
        }
        let out = out.unwrap();
        for c in &out.shapes {
            if let egui::epaint::Shape::Text(ts) = &c.shape {
                assert!(
                    !ts.galley.text().contains("TOKEN"),
                    "no token field: {:?}",
                    ts.galley.text()
                );
            }
        }
        let rects = crate::entry::sheet::rect_shapes(&out.shapes);
        assert!(
            crate::entry::sheet::has_kit_frame(&rects, shell::INPUT_BG, shell::CONTROL_HEIGHT),
            "fields use the kit input frame"
        );
        assert!(
            crate::entry::sheet::has_kit_frame(&rects, shell::CONTROL_BG, shell::CONTROL_HEIGHT),
            "Check again / Cancel use the kit secondary button"
        );
    }

    #[test]
    fn f16_header_states_and_listing() {
        let mut f = GithubFlow::new();
        assert!(render(&mut f).is_empty(), "checking state renders");
        assert_eq!(
            f.on_status(signed_in()),
            Some(FlowAction::GhList {
                owner: None,
                limit: LIST_STEP
            })
        );
        assert_eq!(f.login(), Some("alice"));
        assert!(f.loading);
        f.on_repos(Err("gh repo list failed: boom".into()));
        assert!(!f.loading);
        assert_eq!(f.list_error.as_deref(), Some("gh repo list failed: boom"));
        render(&mut f);

        for s in [
            GhAuthStatus::NotAuthenticated {
                detail: "not logged in".into(),
            },
            GhAuthStatus::GhNotInstalled,
        ] {
            let mut g = GithubFlow::new();
            assert_eq!(g.on_status(s), None);
            assert_eq!(g.login(), None);
            assert!(render(&mut g).is_empty());
        }

        let mut o = GithubFlow::new();
        o.on_status(signed_in());
        o.scope = Scope::Org;
        assert_eq!(o.list_action(), None, "Org needs an organization");
        o.org = "rust-lang".into();
        assert_eq!(
            o.list_action(),
            Some(FlowAction::GhList {
                owner: Some("rust-lang".into()),
                limit: LIST_STEP
            })
        );
    }

    #[test]
    fn f17_picker_filters_mine_org_private_and_search() {
        let mut f = GithubFlow::new();
        f.on_status(signed_in());
        f.on_repos(Ok(vec![
            repo("alice/notes", true, "alice", false),
            repo("alice/site", false, "alice", false),
            repo("acme/engine", true, "acme", true),
        ]));
        let names = |f: &GithubFlow| {
            f.visible()
                .into_iter()
                .map(|r| r.name_with_owner)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&f), ["alice/notes", "alice/site"]);
        f.private_only = true;
        assert_eq!(names(&f), ["alice/notes"]);
        f.private_only = false;
        f.query = "SITE".into();
        assert_eq!(names(&f), ["alice/site"]);
        f.query.clear();
        f.scope = Scope::Org;
        assert_eq!(names(&f), ["acme/engine"]);
        render(&mut f);
    }

    #[test]
    fn f18_clone_hands_on_no_credential_for_private_or_public_repos() {
        let mut f = GithubFlow::new();
        f.on_status(signed_in());
        f.on_repos(Ok(vec![
            repo("alice/notes", true, "alice", false),
            repo("alice/site", false, "alice", false),
        ]));
        assert_eq!(f.clone_selected(), None, "nothing selected");

        f.selected = Some("alice/notes".into());
        assert_eq!(
            f.clone_selected(),
            Some(FlowAction::OpenClone {
                url: "https://github.com/alice/notes".into(),
                branch: Some("main".into()),
            })
        );

        f.selected = Some("alice/site".into());
        f.branch = "dev".into();
        assert_eq!(
            f.clone_selected(),
            Some(FlowAction::OpenClone {
                url: "https://github.com/alice/site".into(),
                branch: Some("dev".into()),
            })
        );

        f.branch = "bad..branch".into();
        assert_eq!(f.clone_selected(), None);
        assert!(f.job.error().is_some());
    }

    #[test]
    fn f19_manual_clone_and_repo_input_normalization() {
        assert_eq!(
            normalize_repo_input(" alice/notes/ ").unwrap(),
            "https://github.com/alice/notes"
        );
        assert_eq!(
            normalize_repo_input("https://github.com/alice/notes.git").unwrap(),
            "https://github.com/alice/notes.git"
        );
        assert!(normalize_repo_input("https://u:p@github.com/a/b").is_err());
        assert!(normalize_repo_input("a/b/c").is_err());
        assert!(normalize_repo_input("-x/y").is_err());

        let mut f = GithubFlow::new();
        f.on_status(GhAuthStatus::GhNotInstalled);
        f.manual = "alice/notes".into();
        assert_eq!(
            f.clone_manual(),
            Some(FlowAction::OpenClone {
                url: "https://github.com/alice/notes".into(),
                branch: None,
            })
        );
        f.manual = "https://gitlab.com/a/b".into();
        assert_eq!(f.clone_manual(), None);
        assert!(f.job.error().unwrap().contains("Clone Repo"));
    }

    #[test]
    fn session_line_shows_the_read_token_status_and_the_settings_hint() {
        fn texts(f: &mut GithubFlow) -> Vec<String> {
            let ctx = egui::Context::default();
            let env = FlowEnv::test();
            let out = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    f.show(ui, &Tokens::default(), &env);
                });
            });
            out.shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::epaint::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                    _ => None,
                })
                .collect()
        }
        let mut f = GithubFlow::new();
        f.on_status(signed_in());
        assert!(texts(&mut f)
            .iter()
            .any(|t| t.contains("Checking the GitHub read token")));
        f.on_session(Ok(crate::github_session::SessionView::default()));
        let none = texts(&mut f);
        assert!(none.iter().any(|t| t == "No GitHub read token"));
        assert!(none.iter().any(|t| t == READ_TOKEN_HINT));
        f.on_session(Ok(crate::github_session::SessionView {
            text: "Read token connected as alice".into(),
            connected: true,
        }));
        let connected = texts(&mut f);
        assert!(connected
            .iter()
            .any(|t| t == "Read token connected as alice"));
        assert!(!connected.iter().any(|t| t == READ_TOKEN_HINT));
    }
}
