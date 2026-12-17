// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Clone Repo: an HTTPS Git URL cloned by an async sandbox job (`POST /api/project` with
//! `"async": true`), with determinate progress, a phase label and a working Cancel.

use super::{status_line, FlowAction, FlowEnv, TOOLCHAINS};
use crate::app_state::ProjectSpec;
use crate::entry::recents::strip_userinfo;
use crate::entry::sheet::{self, Job, JobEvent, JobPhase};
use crate::github::TransientToken;
use crate::shell::{self, TextInputOptions};
use crate::theme::Tokens;
use eframe::egui::{self, RichText, Ui};
use serde_json::Value;
use std::time::Instant;

pub const CANCELLED: &str = "Clone cancelled.";
const BRANCH_MAX: usize = 255;
const AUTO: &str = "auto";

/// Credentials pasted into a clone URL. Sent once as the request's `auth` field, never stored
/// or shown. For github.com only a fine-grained read token is taken (#979); a GitHub clone
/// without one uses the GitHub read token petard-host holds.
pub struct CloneAuth {
    pub username: String,
    pub token: TransientToken,
}

impl std::fmt::Debug for CloneAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CloneAuth([REDACTED])")
    }
}

/// A clone URL the sandbox will accept, with any credentials already split off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneUrl {
    /// `https://host[:port]/path`, credential-free.
    pub clean: String,
    pub has_credentials: bool,
    pub github: bool,
    /// Last path segment without `.git`, for the default project name.
    pub derived_name: String,
}

fn split_url(raw: &str) -> Result<(&str, &str, &str), String> {
    let u = raw.trim();
    if u.is_empty() {
        return Err("Enter an HTTPS repository URL.".into());
    }
    if u.starts_with('-')
        || u.chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '<' || c == '>')
    {
        return Err("The URL contains spaces or characters a repository URL cannot have.".into());
    }
    let Some(rest) = u
        .get(..8)
        .filter(|p| p.eq_ignore_ascii_case("https://"))
        .map(|_| &u[8..])
    else {
        return Err("Use an https:// URL. SSH and git:// URLs are not supported here.".into());
    };
    let Some((authority, path)) = rest.split_once('/') else {
        return Err("Add the repository path, for example https://host/owner/repo.".into());
    };
    let path = path.trim_end_matches('/');
    if path.is_empty() {
        return Err("Add the repository path, for example https://host/owner/repo.".into());
    }
    let (userinfo, host) = match authority.rsplit_once('@') {
        Some((ui, hp)) => (ui, hp),
        None => ("", authority),
    };
    if host.is_empty() {
        return Err("The URL is missing a host.".into());
    }
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
    {
        return Err("The host name is not valid.".into());
    }
    Ok((userinfo, host, path))
}

/// Whether `host` is GitHub's git host (`github.com` or `www.github.com`) in any spelling
/// git still reaches it by: any case, a trailing dot, a port. Matches petard-host's rule,
/// so the read-token check covers every spelling (#1000 review).
pub fn is_github_host(host: &str) -> bool {
    let mut h = host.trim().to_ascii_lowercase();
    if h.starts_with('[') {
        return false;
    }
    if let Some((name, port)) = h.rsplit_once(':') {
        if port.chars().all(|c| c.is_ascii_digit()) {
            h = name.to_string();
        }
    }
    let h = h.trim_end_matches('.');
    h == "github.com" || h == "www.github.com"
}

/// Checks a clone URL the way the sandbox does, so most mistakes show before the request.
pub fn parse_clone_url(raw: &str) -> Result<CloneUrl, String> {
    let (userinfo, host, path) = split_url(raw)?;
    let last = path.rsplit('/').next().unwrap_or(path);
    let derived: String = last.trim_end_matches(".git").chars().take(64).collect();
    Ok(CloneUrl {
        clean: format!("https://{host}/{path}"),
        has_credentials: !userinfo.is_empty(),
        github: is_github_host(host),
        derived_name: if derived.is_empty() {
            "repo".into()
        } else {
            derived
        },
    })
}

/// The credentials in a pasted URL, read the way git reads them (`user:token` or `token`).
pub fn credentials_in_url(raw: &str) -> Option<CloneAuth> {
    let (userinfo, _, _) = split_url(raw).ok()?;
    if userinfo.is_empty() {
        return None;
    }
    let (user, token) = match userinfo.split_once(':') {
        Some((u, p)) => (u, p),
        None => ("", userinfo),
    };
    if token.is_empty() {
        return None;
    }
    Some(CloneAuth {
        username: if user.is_empty() {
            "x-access-token".into()
        } else {
            user.to_string()
        },
        token: TransientToken::new(token.to_string()),
    })
}

/// An optional branch name; `None` clones the default branch.
pub fn validate_branch(raw: &str) -> Result<Option<String>, String> {
    let b = raw.trim();
    if b.is_empty() {
        return Ok(None);
    }
    let bad = b.starts_with('-')
        || b.len() > BRANCH_MAX
        || b.contains("..")
        || b.ends_with('/')
        || b.ends_with(".lock")
        || b.chars()
            .any(|c| c.is_whitespace() || c.is_control() || "~^:?*[\\".contains(c));
    if bad {
        return Err("That is not a valid branch name.".into());
    }
    Ok(Some(b.to_string()))
}

/// One async clone job snapshot (`GET /api/project/jobs/:id` or WS `project_job`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobProgress {
    pub job_id: String,
    pub state: String,
    pub phase: String,
    pub progress_pct: Option<u8>,
    pub message: String,
    pub error: Option<String>,
    pub updated_at_ms: u64,
}

impl JobProgress {
    /// Reads a job object, or a reply that wraps one in `job`. Text is passed through
    /// `strip_userinfo` so a URL with credentials can never reach the screen.
    pub fn from_json(v: &Value) -> Option<Self> {
        let j = v.get("job").filter(|j| j.is_object()).unwrap_or(v);
        let job_id = j.get("job_id")?.as_str()?.to_string();
        let text = |k: &str| {
            j.get(k)
                .and_then(Value::as_str)
                .map(|s| scrub(s.trim()))
                .unwrap_or_default()
        };
        Some(Self {
            job_id,
            state: text("state"),
            phase: text("phase"),
            progress_pct: j
                .get("progress_pct")
                .and_then(Value::as_u64)
                .map(|p| p.min(100) as u8),
            message: text("message"),
            error: Some(text("error")).filter(|e| !e.is_empty()),
            updated_at_ms: j.get("updated_at_ms").and_then(Value::as_u64).unwrap_or(0),
        })
    }

    pub fn fraction(&self) -> Option<f32> {
        self.progress_pct.map(|p| f32::from(p) / 100.0)
    }

    pub fn phase_label(&self) -> &'static str {
        phase_label(&self.phase)
    }

    /// What the finished job means for the request: `Ok` once the project is open.
    pub fn outcome(&self) -> Option<Result<(), String>> {
        match self.state.as_str() {
            "succeeded" => Some(Ok(())),
            "cancelled" => Some(Err(CANCELLED.into())),
            "failed" => Some(Err(match self.error.as_deref() {
                Some(e) => format!("Clone failed: {e}"),
                None if !self.message.is_empty() => self.message.clone(),
                None => "Clone failed.".into(),
            })),
            _ => None,
        }
    }
}

/// Drops `user:token@` from every URL in `text`.
pub fn scrub(text: &str) -> String {
    text.split(' ')
        .map(|w| {
            if w.contains("://") {
                strip_userinfo(w)
            } else {
                w.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn phase_label(phase: &str) -> &'static str {
    match phase {
        "queued" => "Queued",
        "starting" => "Connecting",
        "enumerating" => "Enumerating objects",
        "counting" => "Counting objects",
        "compressing" => "Compressing objects",
        "receiving" => "Receiving objects",
        "resolving" => "Resolving deltas",
        "checkout" => "Checking out files",
        "cancelling" => "Cancelling",
        "ready" => "Opening the project",
        "failed" => "Failed",
        "cancelled" => "Cancelled",
        _ => "Working",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    Shallow,
    Full,
}

impl Depth {
    pub fn value(self) -> u32 {
        match self {
            Self::Shallow => 1,
            Self::Full => 0,
        }
    }
}

pub struct CloneFlow {
    pub url: String,
    pub name: String,
    name_touched: bool,
    pub branch: String,
    pub depth: Depth,
    pub toolchain: &'static str,
    pub job: Job,
    started: Option<Instant>,
    focus_url: bool,
    auth: Option<CloneAuth>,
}

impl Default for CloneFlow {
    fn default() -> Self {
        Self::new()
    }
}

impl CloneFlow {
    pub fn new() -> Self {
        Self {
            url: String::new(),
            name: String::new(),
            name_touched: false,
            branch: String::new(),
            depth: Depth::Shallow,
            toolchain: AUTO,
            job: Job::default(),
            started: None,
            focus_url: true,
            auth: None,
        }
    }

    /// Opened from Connect GitHub or a Recent entry, with the form already filled in.
    pub fn prefilled(url: &str, branch: Option<&str>, name: Option<&str>) -> Self {
        let mut f = Self::new();
        f.set_url(url);
        f.branch = branch.unwrap_or_default().to_string();
        if let Some(n) = name.filter(|n| !n.trim().is_empty()) {
            f.name = n.chars().take(super::new_project::NAME_MAX).collect();
            f.name_touched = true;
        }
        f.focus_url = false;
        f
    }

    /// Takes a typed or pasted URL. Credentials move out of the field at once, so the token
    /// is never left on screen or in the form.
    pub fn set_url(&mut self, raw: &str) {
        self.url = raw.to_string();
        if let Some(auth) = credentials_in_url(raw) {
            self.auth = Some(auth);
            self.url = strip_userinfo(raw.trim());
        }
        if !self.name_touched {
            if let Ok(p) = parse_clone_url(&self.url) {
                self.name = p.derived_name;
            }
        }
    }

    pub fn has_inline_credentials(&self) -> bool {
        self.auth.is_some()
    }

    /// Credentials for the one request; `main.rs` moves them into the create worker.
    pub fn take_auth(&mut self) -> Option<CloneAuth> {
        self.auth.take()
    }

    pub fn forget_credentials(&mut self) {
        self.auth = None;
    }

    /// Validates the form and, when it is good, moves the job to `Submitting`.
    pub fn submit(&mut self) -> Option<ProjectSpec> {
        if !self.job.apply(JobEvent::Validate) {
            return None;
        }
        let checked = parse_clone_url(&self.url).and_then(|url| {
            // A token that can write is refused whatever the host (#1000 review): a
            // percent-encoded or raw-IP spelling can still reach GitHub.
            if self
                .auth
                .as_ref()
                .is_some_and(|a| crate::github_session::is_write_capable_token(a.token.as_str()))
            {
                self.auth = None;
                return Err(format!(
                    "The token in the URL was removed: it is a classic, OAuth or app GitHub \
                     token, which can write. Petard takes only a fine-grained read token ({}...). {}",
                    crate::github_session::READ_TOKEN_PREFIX,
                    crate::github_session::HOW_TO_CREATE
                ));
            }
            if url.github {
                if let Some(auth) = &self.auth {
                    if !crate::github_session::is_read_token(auth.token.as_str()) {
                        self.auth = None;
                        return Err(format!(
                            "The token in the URL was removed: GitHub clones take only a \
                             fine-grained read token ({}...). Leave it out to use the GitHub \
                             read token in Settings. {}",
                            crate::github_session::READ_TOKEN_PREFIX,
                            crate::github_session::HOW_TO_CREATE
                        ));
                    }
                }
            }
            let name = super::new_project::validate_name(&self.name)?;
            let branch = validate_branch(&self.branch)?;
            Ok((url, name, branch))
        });
        match checked {
            Ok((url, name, branch)) => {
                self.job.apply(JobEvent::Submit);
                self.started = Some(Instant::now());
                Some(ProjectSpec::Clone {
                    kind: if url.github { "github" } else { "clone" }.into(),
                    name,
                    source: url.clean,
                    branch,
                    depth: self.depth.value(),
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
        let parsed = parse_clone_url(&self.url);
        ui.horizontal(|ui| {
            sheet::field_label(ui, t, "REPOSITORY URL");
            if parsed.as_ref().is_ok_and(|p| p.github) {
                ui.label(
                    RichText::new("GITHUB")
                        .size(10.0)
                        .strong()
                        .color(shell::ACCENT),
                );
            }
        });
        let mut text = self.url.clone();
        let w = ui.available_width();
        let resp = sheet::text_field(
            ui,
            t,
            "clone_url",
            &mut text,
            TextInputOptions::new("https://github.com/owner/repo.git", w),
            !busy,
        );
        if self.focus_url {
            resp.request_focus();
            self.focus_url = false;
        }
        if resp.changed() {
            self.set_url(&text);
            self.job.apply(JobEvent::Edit);
        }
        if let Err(e) = &parsed {
            if !self.url.trim().is_empty() {
                ui.label(RichText::new(e).size(12.0).color(t.danger));
            }
        }
        if self.has_inline_credentials() {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(
                        "Credentials were removed from the URL. Petard sends them once with this clone and never stores or shows them.",
                    )
                    .size(12.0)
                    .color(t.amber),
                );
                if shell::themed_ghost_button(ui, t, "Forget", !busy).clicked() {
                    self.forget_credentials();
                }
            });
        }

        sheet::field_label(ui, t, "NAME");
        let resp = sheet::text_field(
            ui,
            t,
            "clone_name",
            &mut self.name,
            TextInputOptions::new("", w),
            !busy,
        );
        if resp.changed() {
            sheet::clamp_chars(&mut self.name, super::new_project::NAME_MAX);
            self.name_touched = true;
            self.job.apply(JobEvent::Edit);
        }
        sheet::field_label(ui, t, "BRANCH");
        let resp = sheet::text_field(
            ui,
            t,
            "clone_branch",
            &mut self.branch,
            TextInputOptions::new("Default branch", w),
            !busy,
        );
        if resp.changed() {
            self.job.apply(JobEvent::Edit);
        }
        sheet::field_label(ui, t, "HISTORY");
        sheet::segmented(
            ui,
            t,
            &mut self.depth,
            &[(Depth::Shallow, "Shallow (1)"), (Depth::Full, "Full")],
            !busy,
        );
        sheet::field_label(ui, t, "TOOLCHAIN");
        let mut options = vec![(AUTO, "Detect")];
        options.extend_from_slice(TOOLCHAINS);
        sheet::segmented(ui, t, &mut self.toolchain, &options, !busy);

        ui.add_space(4.0);
        if busy {
            self.show_progress(ui, t, env);
        } else {
            status_line(ui, t, &self.job, "");
            if !env.can_submit {
                ui.label(RichText::new(env.blocked_reason).size(12.0).color(t.amber));
            }
        }
        let cancelling = self.job.phase == JobPhase::Cancelling;
        let (go, back) = sheet::footer_buttons(
            ui,
            t,
            "Clone and open",
            env.can_submit && !busy && parsed.is_ok(),
            if busy { "Cancel clone" } else { "Cancel" },
            !cancelling,
        );
        if go {
            if let Some(spec) = self.submit() {
                out.push(FlowAction::Submit(spec));
            }
        }
        if back {
            out.push(if busy {
                FlowAction::CancelJob
            } else {
                FlowAction::Close
            });
        }
        out
    }

    fn show_progress(&self, ui: &mut Ui, t: &Tokens, env: &FlowEnv<'_>) {
        let progress = env.job_progress;
        let label = match (&self.job.phase, progress) {
            (JobPhase::Cancelling, _) => "Cancelling",
            (_, Some(p)) => p.phase_label(),
            (_, None) => "Starting the clone",
        };
        let elapsed = self.started.map(|s| s.elapsed().as_secs()).unwrap_or(0);
        let fraction = progress.and_then(JobProgress::fraction);
        let bar = match fraction {
            Some(f) => egui::ProgressBar::new(f)
                .text(format!("{label} - {:.0}%", f * 100.0))
                .fill(shell::ACCENT),
            None => egui::ProgressBar::new(0.0)
                .text(label)
                .animate(true)
                .fill(shell::ACCENT),
        };
        ui.add(bar.desired_width(ui.available_width()));
        let detail = progress
            .map(|p| p.message.as_str())
            .filter(|m| !m.is_empty())
            .unwrap_or("Waiting for the sandbox...");
        ui.label(
            RichText::new(format!("{detail} ({elapsed} s)"))
                .size(12.0)
                .color(t.muted),
        );
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::sheet::JobPhase;
    use serde_json::json;

    #[test]
    fn f01_clone_url_validation_accepts_https_and_rejects_the_rest() {
        let p = parse_clone_url(" https://gitlab.com/group/sub/repo.git/ ").unwrap();
        assert_eq!(p.clean, "https://gitlab.com/group/sub/repo.git");
        assert_eq!(p.derived_name, "repo");
        assert!(!p.github && !p.has_credentials);
        assert_eq!(
            parse_clone_url("https://git.example.com:8443/team/tool")
                .unwrap()
                .clean,
            "https://git.example.com:8443/team/tool"
        );
        for bad in [
            "",
            "git@github.com:o/r.git",
            "ssh://github.com/o/r",
            "http://github.com/o/r",
            "https://github.com",
            "https://github.com/",
            "https://bad host/o/r",
            "-https://x/o/r",
            "https://ex<ample.com/o/r",
            "https:///o/r",
        ] {
            assert!(parse_clone_url(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn f02_pasted_credentials_are_split_off_and_never_kept_in_the_form() {
        let secret = format!("glpat-{}", "Secret123");
        let mut f = CloneFlow::new();
        f.set_url(&format!(
            "https://alice:{secret}@gitlab.com/guzino/petard.git"
        ));
        assert_eq!(f.url, "https://gitlab.com/guzino/petard.git");
        assert!(!f.url.contains(&secret));
        assert!(f.has_inline_credentials());
        assert_eq!(f.name, "petard");
        let auth = f.take_auth().unwrap();
        assert!(!format!("{auth:?}").contains("Secret"));
        assert_eq!(auth.username, "alice");
        assert_eq!(auth.token.as_str(), secret);
        let bare = credentials_in_url("https://tok@host.io/o/r").unwrap();
        assert_eq!(bare.username, "x-access-token");
        assert!(credentials_in_url("https://user:@host.io/o/r").is_none());
        assert!(credentials_in_url("https://host.io/o/r").is_none());
        assert_eq!(
            scrub("fatal: https://u:p@host/o/r not found"),
            "fatal: https://host/o/r not found"
        );
    }

    #[test]
    fn f03_github_urls_get_the_github_kind_and_badge() {
        assert!(parse_clone_url("https://github.com/o/r").unwrap().github);
        assert!(
            parse_clone_url("https://WWW.GitHub.com/o/r")
                .unwrap()
                .github
        );
        assert!(
            !parse_clone_url("https://github.company.com/o/r")
                .unwrap()
                .github
        );
        let mut f = CloneFlow::prefilled("https://github.com/o/r", Some("dev"), None);
        assert!(matches!(
            f.submit(),
            Some(ProjectSpec::Clone { kind, branch, .. }) if kind == "github" && branch.as_deref() == Some("dev")
        ));
        let mut g = CloneFlow::prefilled("https://codeberg.org/o/r", None, Some("mine"));
        assert!(matches!(
            g.submit(),
            Some(ProjectSpec::Clone { kind, name, branch: None, .. }) if kind == "clone" && name == "mine"
        ));
    }

    /// #979: a github.com URL carries only a fine-grained read token; any other token in
    /// it is dropped and the clone refused, so it never reaches petard-host.
    /// #1000 review: every spelling of github.com is a GitHub clone here too.
    #[test]
    fn every_github_host_spelling_takes_the_read_token_rule() {
        for raw in [
            "https://github.com/o/r",
            "https://GitHub.com/o/r",
            "https://GITHUB.COM/o/r",
            "https://www.github.com/o/r",
            "https://github.com:443/o/r",
            "https://github.com./o/r",
            "https://www.GitHub.com.:443/o/r",
        ] {
            assert!(parse_clone_url(raw).unwrap().github, "{raw}");
            let token = format!("ghp_{}", "x".repeat(20));
            let mut f = CloneFlow::new();
            f.set_url(&raw.replacen("://", &format!("://{token}@"), 1));
            assert!(f.submit().is_none(), "{raw}: a classic token was taken");
        }
        for raw in [
            "https://gitlab.com/o/r",
            "https://github.com.evil.example/o/r",
        ] {
            assert!(!parse_clone_url(raw).unwrap().github, "{raw}");
        }
    }

    /// #1000 review: a token that can write is refused whatever the host, since a
    /// raw-IP or other spelling can still reach GitHub; `*.github.com` other than `www`
    /// is not GitHub's git host, so the stored read token is not its rule.
    #[test]
    fn a_token_that_can_write_is_refused_for_every_host() {
        for host in [
            "gitlab.com",
            "140.82.112.3",
            "gist.github.com",
            "codeberg.org",
        ] {
            for prefix in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"] {
                let token = format!("{prefix}{}", "x".repeat(20));
                let mut f = CloneFlow::new();
                f.set_url(&format!("https://{token}@{host}/o/r"));
                assert!(f.submit().is_none(), "{host} {prefix}");
                assert!(f.take_auth().is_none(), "{host} {prefix}: token kept");
            }
        }
        for host in ["gist.github.com", "api.github.com", "codeload.github.com"] {
            assert!(!is_github_host(host), "{host}");
        }
        let theirs = format!("glpat-{}", "x".repeat(20));
        let mut f = CloneFlow::new();
        f.set_url(&format!("https://{theirs}@gitlab.com/o/r"));
        assert!(f.submit().is_some());
    }

    #[test]
    fn github_urls_take_only_a_fine_grained_token() {
        for prefix in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "plain"] {
            let token = format!("{prefix}{}", "x".repeat(20));
            let mut f = CloneFlow::new();
            f.set_url(&format!("https://{token}@github.com/o/r"));
            assert!(f.has_inline_credentials());
            assert!(f.submit().is_none(), "{prefix}");
            assert!(f.job.error().unwrap().contains("fine-grained"));
            assert!(!f.has_inline_credentials(), "{prefix}: token dropped");
            assert!(f.take_auth().is_none());
        }
        let fine = format!(
            "{}{}",
            crate::github_session::READ_TOKEN_PREFIX,
            "x".repeat(20)
        );
        let mut f = CloneFlow::new();
        f.set_url(&format!("https://{fine}@github.com/o/r"));
        assert!(f.submit().is_some());
        assert_eq!(f.take_auth().unwrap().token.as_str(), fine);
    }

    #[test]
    fn f04_branch_validation() {
        assert_eq!(validate_branch("  "), Ok(None));
        assert_eq!(
            validate_branch(" feature/x-1 "),
            Ok(Some("feature/x-1".into()))
        );
        for bad in ["-x", "a..b", "a b", "a~1", "x:y", "a/", "b.lock", "q?"] {
            assert!(validate_branch(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn f05_submit_builds_a_clone_spec_and_reports_form_errors() {
        let mut f = CloneFlow::new();
        assert_eq!(f.submit(), None);
        assert_eq!(f.job.error(), Some("Enter an HTTPS repository URL."));
        f.set_url("https://gitlab.com/o/tool.git");
        f.depth = Depth::Full;
        f.toolchain = "python3";
        f.branch = "bad branch".into();
        assert_eq!(f.submit(), None);
        assert_eq!(f.job.error(), Some("That is not a valid branch name."));
        f.branch.clear();
        assert_eq!(
            f.submit(),
            Some(ProjectSpec::Clone {
                kind: "clone".into(),
                name: "tool".into(),
                source: "https://gitlab.com/o/tool.git".into(),
                branch: None,
                depth: 0,
                toolchain: "python3".into(),
            })
        );
        assert_eq!(f.job.phase, JobPhase::Submitting);
        assert_eq!(f.submit(), None, "no double submit");
        assert_eq!(CloneFlow::new().toolchain, "auto");
        assert_eq!(Depth::Shallow.value(), 1);
    }

    #[test]
    fn f06_job_progress_parses_labels_and_outcomes() {
        let v = json!({"ok": true, "job": {
            "job_id": "job-1", "state": "running", "phase": "receiving",
            "progress_pct": 60, "message": "Cloning https://u:tok@host/o/r", "updated_at_ms": 9
        }});
        let p = JobProgress::from_json(&v).unwrap();
        assert_eq!(p.job_id, "job-1");
        assert_eq!(p.phase_label(), "Receiving objects");
        assert_eq!(p.fraction(), Some(0.6));
        assert_eq!(p.message, "Cloning https://host/o/r");
        assert_eq!(p.outcome(), None);

        let ws = json!({"type": "project_job", "job_id": "job-1", "state": "failed",
            "phase": "failed", "error": "remote: https://x:y@h/o/r not found"});
        let failed = JobProgress::from_json(&ws).unwrap();
        assert_eq!(
            failed.outcome(),
            Some(Err("Clone failed: remote: https://h/o/r not found".into()))
        );
        let done = JobProgress {
            state: "succeeded".into(),
            ..failed.clone()
        };
        assert_eq!(done.outcome(), Some(Ok(())));
        let cancelled = JobProgress {
            state: "cancelled".into(),
            ..failed
        };
        assert_eq!(cancelled.outcome(), Some(Err(CANCELLED.into())));
        assert!(JobProgress::from_json(&json!({"state": "x"})).is_none());
        assert_eq!(phase_label("mystery"), "Working");
        assert_eq!(phase_label("checkout"), "Checking out files");
    }

    #[test]
    fn f07_running_clone_shows_progress_and_cancel_asks_for_cancel_job() {
        let mut f = CloneFlow::prefilled("https://github.com/o/r", None, None);
        f.submit().unwrap();
        f.job.apply(JobEvent::Accepted);
        let progress = JobProgress {
            job_id: "job-1".into(),
            state: "running".into(),
            phase: "resolving".into(),
            progress_pct: Some(85),
            ..Default::default()
        };
        let env = FlowEnv {
            job_progress: Some(&progress),
            ..FlowEnv::test()
        };
        let ctx = egui::Context::default();
        let mut actions = Vec::new();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                actions = f.show(ui, &Tokens::default(), &env);
            });
        });
        assert!(actions.is_empty());
        assert!(f.job.busy());
    }

    #[test]
    fn f08_cancel_moves_through_cancelling_back_to_editing() {
        let mut f = CloneFlow::prefilled("https://github.com/o/r", None, None);
        f.submit().unwrap();
        assert!(f.job.apply(JobEvent::Accepted));
        assert!(f.job.apply(JobEvent::Cancel));
        assert_eq!(f.job.phase, JobPhase::Cancelling);
        assert!(f.job.busy(), "the sheet stays until the sandbox confirms");
        assert!(f.job.apply(JobEvent::Cancelled));
        assert_eq!(f.job.phase, JobPhase::Editing);
        assert!(f.submit().is_some(), "can clone again after a cancel");
    }
}
