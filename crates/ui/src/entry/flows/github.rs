// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Connect GitHub: the local `gh` sign-in, a searchable repository picker, and `Clone and
//! open`, which hands the URL to the Clone sheet. A private repository's `gh auth token` is
//! read only for that one request; a masked one-shot token is the fallback without `gh`.

use super::clone::{parse_clone_url, validate_branch, AuthSource};
use super::{FlowAction, FlowEnv};
use crate::entry::sheet::{self, Job, JobEvent};
use crate::github::{self, GhAuthStatus, GithubRepo, RepoFilter, RepoScope, TransientToken};
use crate::shell::{self, TextInputOptions};
use crate::theme::Tokens;
use eframe::egui::{self, RichText, Ui};

pub const LIST_STEP: usize = 100;
pub const LIST_MAX: usize = 1000;
const PAT_ID: &str = "petard_github_pat";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Mine,
    Org,
}

/// Overwrites a text buffer that held a secret, then empties it.
fn wipe(s: &mut String) {
    drop(TransientToken::new(std::mem::take(s)));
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

/// Names the session bar: the token the host uses for git fetch, pull, push and clone.
const SESSION_PREFIX: &str = "Sandbox git access:";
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
    /// Not signed in: `owner/repo` or URL, plus a masked one-shot token.
    pub manual: String,
    pat: String,
    wipe_editor: bool,
    handoff: Option<AuthSource>,
    /// One-shot PAT taken by Connect. `None` means the worker runs `gh auth token`.
    session_offer: Option<TransientToken>,
    session_text: String,
    session_connected: bool,
    session_busy: bool,
    session_error: Option<String>,
}

impl Drop for GithubFlow {
    fn drop(&mut self) {
        wipe(&mut self.pat);
    }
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
            pat: String::new(),
            wipe_editor: false,
            handoff: None,
            session_offer: None,
            session_text: "Not connected".to_string(),
            session_connected: false,
            session_busy: false,
            session_error: None,
        }
    }

    /// Moves the one-shot fallback, if Connect captured one, into the worker.
    pub fn take_session_offer(&mut self) -> Option<TransientToken> {
        self.session_offer.take()
    }

    pub fn on_session(&mut self, update: crate::github_session::SessionUpdate) {
        if update.refresh && self.session_busy {
            return;
        }
        if !update.refresh {
            self.session_busy = false;
        }
        match update.result {
            Ok(view) => {
                self.session_connected = view.connected;
                self.session_text = view.text;
                self.session_error = None;
            }
            Err(_) if update.refresh => {}
            Err(err) => self.session_error = Some(err),
        }
    }

    fn connect_clicked(&mut self) -> Option<FlowAction> {
        let signed_in = matches!(
            self.status,
            Some(github::GhAuthStatus::Authenticated { .. })
        );
        match crate::github_session::take_connect_offer(signed_in, &mut self.pat) {
            Ok(offer) => {
                if offer.is_some() {
                    self.wipe_editor = true;
                }
                self.session_offer = offer;
                self.session_busy = true;
                self.session_error = None;
                Some(FlowAction::ConnectSession)
            }
            Err(err) => {
                self.wipe_editor = true;
                self.session_busy = false;
                self.session_error = Some(err);
                None
            }
        }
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

    #[cfg(test)]
    pub fn set_pat(&mut self, value: &str) {
        wipe(&mut self.pat);
        self.pat.push_str(value);
    }

    #[cfg(test)]
    pub fn pat_is_empty(&self) -> bool {
        self.pat.is_empty()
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

    /// `Clone and open` on the selected repository. A private one reads `gh auth token`
    /// for that single request; a public one sends no credential.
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
        self.handoff = repo.is_private.then(|| AuthSource::Gh(repo));
        Some(FlowAction::OpenClone { url, branch })
    }

    /// Not signed in: `owner/repo` with an optional one-shot token. The token field is wiped
    /// as soon as it is read.
    pub fn clone_manual(&mut self) -> Option<FlowAction> {
        let url = match normalize_repo_input(&self.manual) {
            Ok(u) => u,
            Err(e) => return self.fail(e),
        };
        let branch = match validate_branch(&self.branch) {
            Ok(b) => b,
            Err(e) => return self.fail(e),
        };
        let token = if self.pat.trim().is_empty() {
            None
        } else {
            let t = github::validate_one_shot_pat(&self.pat);
            wipe(&mut self.pat);
            self.wipe_editor = true;
            match t {
                Ok(t) => Some(t),
                Err(e) => return self.fail(e),
            }
        };
        self.handoff = token.map(AuthSource::Pat);
        Some(FlowAction::OpenClone { url, branch })
    }

    /// Public URL shortcut: straight to Clone Repo, never with a token.
    pub fn public_shortcut(&mut self) -> FlowAction {
        wipe(&mut self.pat);
        self.wipe_editor = true;
        self.handoff = None;
        FlowAction::OpenClone {
            url: normalize_repo_input(&self.manual).unwrap_or_default(),
            branch: validate_branch(&self.branch).ok().flatten(),
        }
    }

    /// The credential for the clone this flow just handed off, if any.
    pub fn take_auth(&mut self) -> Option<AuthSource> {
        self.handoff.take()
    }

    fn show_session_bar(&mut self, ui: &mut Ui, t: &Tokens) -> Vec<FlowAction> {
        let mut out = Vec::new();
        egui::Frame::NONE
            .fill(egui::Color32::from_rgb(0x0B, 0x0D, 0x11))
            .inner_margin(egui::Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    // Two sign-ins meet here: this bar is the host's git token, the gh line
                    // below only lists repositories. Name each (#993 M5).
                    ui.label(
                        RichText::new(format!("{SESSION_PREFIX} {}", self.session_text))
                            .size(12.5)
                            .color(t.ink),
                    );
                    if self.session_busy {
                        ui.add(egui::Spinner::new().size(12.0).color(shell::ACCENT));
                    } else if self.session_connected {
                        if shell::themed_secondary_button(ui, t, "Disconnect", true).clicked() {
                            self.session_busy = true;
                            self.session_error = None;
                            out.push(FlowAction::DisconnectSession);
                        }
                    } else if shell::themed_secondary_button(ui, t, "Connect", true).clicked() {
                        if let Some(action) = self.connect_clicked() {
                            out.push(action);
                        }
                    }
                });
                if let Some(err) = &self.session_error {
                    ui.add(egui::Label::new(RichText::new(err).size(12.0).color(t.danger)).wrap());
                } else if !self.session_connected && !self.session_busy {
                    let needs_pat = matches!(
                        self.status,
                        Some(
                            github::GhAuthStatus::NotAuthenticated { .. }
                                | github::GhAuthStatus::GhNotInstalled
                        )
                    );
                    if needs_pat {
                        ui.label(
                            RichText::new("Uses gh auth token, or the one-shot token below.")
                                .size(12.0)
                                .color(t.muted),
                        );
                    }
                }
            });
        out
    }

    pub fn show(&mut self, ui: &mut Ui, t: &Tokens, env: &FlowEnv<'_>) -> Vec<FlowAction> {
        let mut out = self.show_session_bar(ui, t);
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
                        "Run gh auth login in a terminal, then press Check again. Or clone one repository below with a token that is used once and not saved.",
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
                        "Install it from cli.github.com and run gh auth login to browse your repositories. Or clone one repository below with a token that is used once and not saved.",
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
        sheet::field_label(ui, t, "TOKEN (PRIVATE REPOSITORIES ONLY)");
        // `themed_text_input` keys its editor on `ui.make_persistent_id(PAT_ID)`.
        let pat_id = ui.make_persistent_id(PAT_ID);
        if std::mem::take(&mut self.wipe_editor) {
            egui::text_edit::TextEditState::default().store(ui.ctx(), pat_id);
        }
        edited |= shell::themed_text_input(
            ui,
            t,
            PAT_ID,
            &mut self.pat,
            TextInputOptions::new("Used for this clone only, then wiped", w).password(true),
        )
        .text_response
        .changed();
        if edited {
            self.job.apply(JobEvent::Edit);
        }
        if let Some(e) = self.job.error() {
            ui.label(RichText::new(e).size(12.0).color(t.danger));
        }
        if shell::themed_ghost_button(ui, t, "Clone a public URL instead", true).clicked() {
            out.push(self.public_shortcut());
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
        // #993 M5: "Not connected [Connect]" sat over "Signed in as alice via gh".
        let mut f = GithubFlow::new();
        f.on_status(signed_in());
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
            texts
                .iter()
                .any(|t| t == "Sandbox git access: Not connected"),
            "session bar unnamed: {texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|t| t == "gh CLI signed in as alice: used only to list repositories to clone"),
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
        let mut frame = |f: &mut GithubFlow| {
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
    fn one_shot_token_field_is_a_masked_kit_input() {
        let mut f = GithubFlow::new();
        f.on_status(GhAuthStatus::GhNotInstalled);
        f.set_pat("ghp_FixtureOnly0");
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
                    !ts.galley.text().contains("FixtureOnly"),
                    "token painted in clear: {:?}",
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
    fn f18_private_repo_uses_gh_token_public_sends_none() {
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
        assert!(
            matches!(f.take_auth(), Some(AuthSource::Gh(r)) if r.name_with_owner == "alice/notes")
        );
        assert!(f.take_auth().is_none(), "handed off once");

        f.selected = Some("alice/site".into());
        f.branch = "dev".into();
        assert_eq!(
            f.clone_selected(),
            Some(FlowAction::OpenClone {
                url: "https://github.com/alice/site".into(),
                branch: Some("dev".into()),
            })
        );
        assert!(
            f.take_auth().is_none(),
            "public repositories never read gh auth token"
        );

        f.branch = "bad..branch".into();
        assert_eq!(f.clone_selected(), None);
        assert!(f.job.error().is_some());
    }

    #[test]
    fn f19_one_shot_token_is_wiped_when_read() {
        let mut f = GithubFlow::new();
        f.on_status(GhAuthStatus::GhNotInstalled);
        f.manual = "alice/notes".into();
        f.set_pat("ghp_secret123");
        let action = f.clone_manual();
        assert_eq!(
            action,
            Some(FlowAction::OpenClone {
                url: "https://github.com/alice/notes".into(),
                branch: None,
            })
        );
        assert!(f.pat_is_empty(), "field wiped as soon as the token is read");
        let auth = f.take_auth();
        assert!(matches!(&auth, Some(AuthSource::Pat(t)) if t.as_str() == "ghp_secret123"));
        let dbg = format!("{auth:?} {action:?}");
        assert!(!dbg.contains("ghp_secret123"), "{dbg}");

        f.set_pat("bad token");
        assert_eq!(f.clone_manual(), None);
        assert!(f.pat_is_empty(), "wiped even when rejected");
        assert!(f.take_auth().is_none());

        f.manual = "https://gitlab.com/a/b".into();
        assert_eq!(f.clone_manual(), None);
        assert!(f.job.error().unwrap().contains("Clone Repo"));
    }

    #[test]
    fn f20_public_url_shortcut_and_repo_input_normalization() {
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
        f.on_status(GhAuthStatus::NotAuthenticated {
            detail: String::new(),
        });
        f.manual = "alice/site".into();
        f.set_pat("ghp_unused");
        assert_eq!(
            f.public_shortcut(),
            FlowAction::OpenClone {
                url: "https://github.com/alice/site".into(),
                branch: None,
            }
        );
        assert!(f.pat_is_empty());
        assert!(f.take_auth().is_none());
        f.manual.clear();
        assert_eq!(
            f.public_shortcut(),
            FlowAction::OpenClone {
                url: String::new(),
                branch: None,
            }
        );
    }

    #[test]
    fn connect_posts_the_session_and_disconnect_clears_it_without_showing_a_token() {
        let mut signed = GithubFlow::new();
        signed.on_status(signed_in());
        assert_eq!(signed.connect_clicked(), Some(FlowAction::ConnectSession));
        assert!(signed.take_session_offer().is_none());
        assert!(signed.pat_is_empty());
        signed.on_session(crate::github_session::SessionUpdate {
            refresh: false,
            result: Ok(crate::github_session::SessionView {
                text: "Connected as alice".into(),
                connected: true,
            }),
        });
        assert!(signed.session_connected);
        assert_eq!(signed.session_text, "Connected as alice");
        assert!(!signed.session_text.contains("ghp_"));

        let mut manual = GithubFlow::new();
        manual.on_status(GhAuthStatus::GhNotInstalled);
        manual.set_pat("ghp_OneShotToken42");
        assert_eq!(manual.connect_clicked(), Some(FlowAction::ConnectSession));
        let offer = manual.take_session_offer().unwrap();
        assert_eq!(offer.as_str(), "ghp_OneShotToken42");
        assert!(manual.pat_is_empty());
        drop(offer);
        manual.on_session(crate::github_session::SessionUpdate {
            refresh: false,
            result: Err("session status included a token".into()),
        });
        assert!(!manual.session_connected);
        assert_eq!(
            manual.session_error.as_deref(),
            Some("session status included a token")
        );
    }
}
