// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Connect via SSH: saved profiles, `Test connection` with explicit host-key approval, and
//! `Connect`, which opens an `ssh -N -L` tunnel (`ssh_tunnel.rs`) and points the shell at the
//! remote sandbox. Only coordinates and an optional key *path* are saved.

use super::{status_line, FlowAction, FlowEnv};
use crate::entry::sheet::{self, Job, JobEvent, JobPhase};
use crate::ssh_tunnel::{self, HostKeyStatus, SshProfile, SshTunnel};
use crate::theme::Tokens;
use eframe::egui::{self, FontId, RichText, Ui};
use std::path::PathBuf;
use std::time::Duration;

pub const DEFAULT_REMOTE_PORT: u16 = 7410;
const CONNECT_WAIT: Duration = Duration::from_secs(20);
const TEST_WAIT: Duration = Duration::from_secs(15);

/// What the last check found; drives the panel under the form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshProbe {
    Running(&'static str),
    /// First connection: the user must approve this key before anything connects.
    NeedsTrust {
        host: String,
        port: u16,
        key_type: String,
        fingerprint: String,
        raw_key_line: String,
    },
    /// `known_hosts` has a different key for this host. Never overridden from here.
    KeyChanged {
        host: String,
        port: u16,
        key_type: String,
    },
    Failed(String),
    /// Remote Petard answered `/health` through a test tunnel.
    HealthOk(String),
}

/// `None` when the key is already trusted and the caller may go on.
pub fn probe_for_key(status: HostKeyStatus) -> Option<SshProbe> {
    match status {
        HostKeyStatus::Trusted => None,
        HostKeyStatus::Unknown {
            host,
            port,
            key_type,
            fingerprint,
            raw_key_line,
        } => Some(SshProbe::NeedsTrust {
            host,
            port,
            key_type,
            fingerprint,
            raw_key_line,
        }),
        HostKeyStatus::Changed {
            host,
            port,
            key_type,
            ..
        } => Some(SshProbe::KeyChanged {
            host,
            port,
            key_type,
        }),
        HostKeyStatus::Unreachable(e) => Some(SshProbe::Failed(if e.trim().is_empty() {
            "The host did not answer on that port.".into()
        } else {
            format!("The host did not answer: {}", dedupe_lines(&e))
        })),
    }
}

/// OpenSSH tools repeat one failure per key type or address; keep each distinct line once.
fn dedupe_lines(text: &str) -> String {
    let mut seen: Vec<&str> = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !seen.contains(&line) {
            seen.push(line);
        }
    }
    seen.join("\n")
}

/// `~/.ssh/known_hosts`, the file OpenSSH itself checks.
pub fn known_hosts_path() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(|h| PathBuf::from(h).join(".ssh").join("known_hosts"))
}

/// Result of an SSH worker: a status to show, or a live tunnel.
pub enum SshOutcome {
    Probe(SshProbe),
    Connected(SshTunnel),
}

fn check_key(profile: &SshProfile) -> Result<(), SshProbe> {
    let kh = known_hosts_path().ok_or_else(|| {
        SshProbe::Failed("Cannot find your home folder for ~/.ssh/known_hosts.".into())
    })?;
    match ssh_tunnel::inspect_remote_host_key(profile, &kh) {
        Ok(status) => probe_for_key(status).map_or(Ok(()), Err),
        Err(e) => Err(SshProbe::Failed(e)),
    }
}

/// `Test connection`: host key first, then a short-lived tunnel and the remote `/health`.
pub fn run_test(profile: &SshProfile) -> SshOutcome {
    if let Err(p) = check_key(profile) {
        return SshOutcome::Probe(p);
    }
    SshOutcome::Probe(match SshTunnel::connect(profile.clone(), None, TEST_WAIT) {
        Ok(mut tunnel) => {
            let version = ssh_tunnel::probe_surface_health(
                tunnel.local_surface_url(),
                Duration::from_secs(3),
            )
            .ok()
            .and_then(|p| serde_json::from_str::<serde_json::Value>(&p.body).ok())
            .and_then(|v| crate::parse_health(&v).version);
            tunnel.disconnect();
            SshProbe::HealthOk(match version {
                Some(v) => format!("Remote Petard {v} answered /health. Ready to connect."),
                None => "Remote Petard answered /health. Ready to connect.".into(),
            })
        }
        Err(e) => SshProbe::Failed(e),
    })
}

/// `Connect`: refuses unless the host key is already trusted, then keeps the tunnel open.
pub fn run_connect(profile: &SshProfile) -> SshOutcome {
    if let Err(p) = check_key(profile) {
        return SshOutcome::Probe(p);
    }
    match SshTunnel::connect(profile.clone(), None, CONNECT_WAIT) {
        Ok(t) => SshOutcome::Connected(t),
        Err(e) => SshOutcome::Probe(SshProbe::Failed(e)),
    }
}

/// Writes the approved key line, then repeats the check or the connect that asked for it.
pub fn run_trust(profile: &SshProfile, raw_key_line: &str, connect: bool) -> SshOutcome {
    let Some(kh) = known_hosts_path() else {
        return SshOutcome::Probe(SshProbe::Failed(
            "Cannot find your home folder for ~/.ssh/known_hosts.".into(),
        ));
    };
    if let Err(e) = ssh_tunnel::approve_tofu_host_key(&kh, raw_key_line) {
        return SshOutcome::Probe(SshProbe::Failed(e));
    }
    if connect {
        run_connect(profile)
    } else {
        run_test(profile)
    }
}

/// Stable id for a profile, derived from where it points.
pub fn profile_id(user: &str, host: &str, port: u16) -> String {
    let clean = |s: &str| {
        s.trim()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect::<String>()
    };
    format!("ssh-{}-{}-{port}", clean(user), clean(host))
}

/// Recents surface key for projects reached through a profile: stable across local tunnel
/// ports, and free of user info so `strip_userinfo` leaves it unchanged.
pub fn surface_key(p: &SshProfile) -> String {
    format!(
        "ssh://{}:{}/{}",
        p.host.trim().to_ascii_lowercase(),
        p.port,
        p.remote_surface_port
    )
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SshForm {
    pub label: String,
    pub user: String,
    pub host: String,
    pub port: String,
    pub remote_port: String,
    pub key_path: String,
}

impl SshForm {
    pub fn blank() -> Self {
        Self {
            port: "22".into(),
            remote_port: DEFAULT_REMOTE_PORT.to_string(),
            ..Self::default()
        }
    }

    pub fn from_profile(p: &SshProfile) -> Self {
        Self {
            label: p.label.clone(),
            user: p.user.clone(),
            host: p.host.clone(),
            port: p.port.to_string(),
            remote_port: p.remote_surface_port.to_string(),
            key_path: p.identity_file_path.clone().unwrap_or_default(),
        }
    }

    /// A validated profile, or the first problem in plain words.
    pub fn to_profile(&self) -> Result<SshProfile, String> {
        let port = |raw: &str, what: &str| {
            raw.trim()
                .parse::<u16>()
                .ok()
                .filter(|p| *p != 0)
                .ok_or_else(|| format!("{what} must be a number from 1 to 65535."))
        };
        let user = self.user.trim().to_string();
        let host = self.host.trim().to_string();
        if user.is_empty() {
            return Err("Enter the SSH user name.".into());
        }
        if host.is_empty() {
            return Err("Enter the SSH host.".into());
        }
        let p = SshProfile {
            id: String::new(),
            label: String::new(),
            port: port(&self.port, "SSH port")?,
            remote_surface_port: port(&self.remote_port, "Remote Petard port")?,
            identity_file_path: Some(self.key_path.trim().to_string()).filter(|k| !k.is_empty()),
            user,
            host,
        };
        p.validate()?;
        let label = self.label.trim();
        Ok(SshProfile {
            id: profile_id(&p.user, &p.host, p.port),
            label: if label.is_empty() {
                format!("{}@{}:{}", p.user, p.host, p.port)
            } else {
                label.chars().take(64).collect()
            },
            ..p
        })
    }
}

pub struct SshFlow {
    pub profiles: Vec<SshProfile>,
    pub selected: Option<String>,
    pub form: SshForm,
    pub probe: Option<SshProbe>,
    /// The pending trust prompt came from `Connect` (not `Test connection`).
    trust_for_connect: bool,
    pub job: Job,
    /// `user@host:port` of the tunnel that is up now.
    pub connected: Option<String>,
    pub picking_key: bool,
}

impl SshFlow {
    pub fn new(
        profiles: Vec<SshProfile>,
        selected: Option<&str>,
        connected: Option<String>,
    ) -> Self {
        let mut f = Self {
            profiles,
            selected: None,
            form: SshForm::blank(),
            probe: None,
            trust_for_connect: false,
            job: Job::default(),
            connected,
            picking_key: false,
        };
        let pick = selected
            .map(str::to_string)
            .or_else(|| f.profiles.first().map(|p| p.id.clone()));
        if let Some(id) = pick {
            f.select(&id);
        }
        f
    }

    pub fn select(&mut self, id: &str) {
        if let Some(p) = self.profiles.iter().find(|p| p.id == id) {
            self.form = SshForm::from_profile(p);
            self.selected = Some(id.to_string());
            self.probe = None;
        }
    }

    pub fn new_profile(&mut self) {
        self.form = SshForm::blank();
        self.selected = None;
        self.probe = None;
    }

    fn checking(&self) -> bool {
        matches!(self.probe, Some(SshProbe::Running(_)))
    }

    /// `Test connection`.
    pub fn test(&mut self) -> Option<FlowAction> {
        if self.job.busy() || self.checking() {
            return None;
        }
        match self.form.to_profile() {
            Ok(p) => {
                self.probe = Some(SshProbe::Running("Checking the host key and /health..."));
                self.trust_for_connect = false;
                Some(FlowAction::SshTest(p))
            }
            Err(e) => {
                self.probe = Some(SshProbe::Failed(e));
                None
            }
        }
    }

    /// `Connect`.
    pub fn connect(&mut self) -> Option<FlowAction> {
        if self.checking() || self.job.error().is_some() {
            self.job.apply(JobEvent::Edit);
        }
        if self.checking() || !self.job.apply(JobEvent::Submit) {
            return None;
        }
        match self.form.to_profile() {
            Ok(p) => {
                self.probe = Some(SshProbe::Running("Opening the SSH tunnel..."));
                self.trust_for_connect = true;
                Some(FlowAction::SshConnect(p))
            }
            Err(e) => {
                self.job.apply(JobEvent::Fail(e));
                self.probe = None;
                None
            }
        }
    }

    /// `Trust and continue` on the host-key prompt.
    pub fn trust(&mut self) -> Option<FlowAction> {
        let Some(SshProbe::NeedsTrust { raw_key_line, .. }) = self.probe.clone() else {
            return None;
        };
        let profile = self.form.to_profile().ok()?;
        if self.trust_for_connect && !self.job.apply(JobEvent::Submit) {
            return None;
        }
        self.probe = Some(SshProbe::Running("Saving the host key..."));
        Some(FlowAction::SshTrust {
            profile,
            raw_key_line,
            connect: self.trust_for_connect,
        })
    }

    /// A worker finished with something to show (the tunnel itself goes to `main.rs`).
    pub fn on_probe(&mut self, probe: SshProbe) {
        let probe = match probe {
            SshProbe::Failed(e) => SshProbe::Failed(dedupe_lines(&e)),
            other => other,
        };
        if self.job.busy() {
            self.job = Job::default();
            if let SshProbe::Failed(e) = &probe {
                self.job.apply(JobEvent::Validate);
                self.job.apply(JobEvent::Invalid(e.clone()));
                self.probe = None;
                return;
            }
        }
        self.probe = Some(probe);
    }

    pub fn show(&mut self, ui: &mut Ui, t: &Tokens, env: &FlowEnv<'_>) -> Vec<FlowAction> {
        let mut out = Vec::new();
        let busy = self.job.busy() || self.checking();
        ui.spacing_mut().item_spacing.y = 6.0;
        if let Some(dest) = self.connected.clone() {
            ui.label(
                RichText::new(format!(
                    "Connected to {dest} through an SSH tunnel. Projects now come from that sandbox."
                ))
                .size(12.5)
                .color(t.cyan),
            );
            ui.horizontal(|ui| {
                if ui
                    .button(RichText::new("Open a project").color(t.purple))
                    .clicked()
                {
                    out.push(FlowAction::OpenSandboxList);
                }
                if ui
                    .add_enabled(
                        !env.in_workspace,
                        egui::Button::new(RichText::new("Disconnect").color(t.muted)),
                    )
                    .on_disabled_hover_text("Close the current project first.")
                    .clicked()
                {
                    out.push(FlowAction::SshDisconnect);
                }
            });
            ui.add_space(8.0);
        }

        if !self.profiles.is_empty() {
            sheet::field_label(ui, t, "SAVED PROFILES");
            let mut pick = None;
            for p in &self.profiles {
                let selected = self.selected.as_deref() == Some(p.id.as_str());
                let text = format!("{}   {}@{}:{}", p.label, p.user, p.host, p.port);
                if ui
                    .add_enabled(
                        !busy,
                        egui::Button::new(RichText::new(text).size(12.5).color(if selected {
                            t.ink
                        } else {
                            t.muted
                        }))
                        .fill(if selected {
                            crate::entry::SELECTED_FILL
                        } else {
                            egui::Color32::TRANSPARENT
                        })
                        .stroke(egui::Stroke::NONE),
                    )
                    .clicked()
                {
                    pick = Some(p.id.clone());
                }
            }
            if let Some(id) = pick {
                self.select(&id);
            }
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!busy, egui::Button::new("New profile").frame(false))
                    .clicked()
                {
                    self.new_profile();
                }
                if let Some(id) = self.selected.clone() {
                    if ui
                        .add_enabled(
                            !busy,
                            egui::Button::new(RichText::new("Remove profile").color(t.danger))
                                .frame(false),
                        )
                        .clicked()
                    {
                        self.profiles.retain(|p| p.id != id);
                        self.new_profile();
                        out.push(FlowAction::SshRemoveProfile(id));
                    }
                }
            });
            ui.add_space(4.0);
        }

        let mut edited = false;
        let mut field = |ui: &mut Ui, label: &str, value: &mut String, hint: &str| {
            sheet::field_label(ui, t, label);
            edited |= ui
                .add_enabled(
                    !busy,
                    egui::TextEdit::singleline(value)
                        .hint_text(hint)
                        .desired_width(f32::INFINITY),
                )
                .changed();
        };
        field(
            ui,
            "LABEL",
            &mut self.form.label,
            "Optional, e.g. Lab server",
        );
        field(ui, "USER", &mut self.form.user, "e.g. alice");
        field(ui, "HOST", &mut self.form.host, "e.g. dev.example.com");
        field(ui, "SSH PORT", &mut self.form.port, "22");
        field(ui, "REMOTE PETARD PORT", &mut self.form.remote_port, "7410");
        sheet::field_label(ui, t, "KEY FILE (OPTIONAL)");
        ui.horizontal(|ui| {
            let browse_w = if super::local::PICKER_AVAILABLE {
                84.0
            } else {
                0.0
            };
            edited |= ui
                .add_enabled(
                    !busy,
                    egui::TextEdit::singleline(&mut self.form.key_path)
                        .hint_text("Uses ssh-agent and ~/.ssh/config when empty")
                        .desired_width((ui.available_width() - browse_w).max(80.0)),
                )
                .changed();
            if super::local::PICKER_AVAILABLE
                && ui
                    .add_enabled(
                        !busy && !self.picking_key,
                        egui::Button::new(RichText::new("Browse...").color(t.cyan)).frame(false),
                    )
                    .clicked()
            {
                out.push(FlowAction::PickKeyFile);
            }
        });
        ui.label(
            RichText::new(
                "Only the key file path is saved. Keys and passphrases stay with ssh-agent and your ~/.ssh files.",
            )
            .size(11.5)
            .color(t.muted),
        );
        if edited {
            self.probe = None;
            self.job.apply(JobEvent::Edit);
        }

        self.show_probe(ui, t, &mut out);
        status_line(ui, t, &self.job, "Opening the SSH tunnel...");
        let blocked = if env.in_workspace {
            Some("Close the current project before switching sandboxes.")
        } else if !env.can_submit {
            Some(env.blocked_reason)
        } else {
            None
        };
        if let Some(reason) = blocked.filter(|_| !busy) {
            ui.label(RichText::new(reason).size(12.0).color(t.amber));
        }
        ui.add_space(4.0);
        if ui
            .add_enabled(
                !busy,
                egui::Button::new(RichText::new("Test connection").color(t.cyan)),
            )
            .clicked()
        {
            out.extend(self.test());
        }
        let can_connect = blocked.is_none() && !busy && self.form.to_profile().is_ok();
        let (go, back) = sheet::footer_buttons(ui, t, "Connect", can_connect, "Cancel", !busy);
        if go {
            out.extend(self.connect());
        }
        if back {
            out.push(FlowAction::Close);
        }
        out
    }

    fn show_probe(&mut self, ui: &mut Ui, t: &Tokens, out: &mut Vec<FlowAction>) {
        let Some(probe) = self.probe.clone() else {
            return;
        };
        match probe {
            SshProbe::Running(text) => {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(12.0).color(t.purple));
                    ui.label(RichText::new(text).size(12.0).color(t.muted));
                });
            }
            SshProbe::NeedsTrust {
                host,
                port,
                key_type,
                fingerprint,
                ..
            } => {
                ui.label(
                    RichText::new(format!(
                        "First connection to {host}:{port}. Check this {key_type} host key with the server's administrator before you trust it:"
                    ))
                    .size(12.0)
                    .color(t.amber),
                );
                ui.label(
                    RichText::new(fingerprint)
                        .font(FontId::monospace(12.0))
                        .color(t.ink),
                );
                ui.horizontal(|ui| {
                    if ui
                        .button(RichText::new("Trust and continue").color(t.amber))
                        .clicked()
                    {
                        out.extend(self.trust());
                    }
                    if ui.button("Do not trust").clicked() {
                        self.probe = None;
                        if self.job.phase == JobPhase::Submitting {
                            self.job = Job::default();
                        }
                    }
                });
            }
            SshProbe::KeyChanged {
                host,
                port,
                key_type,
            } => {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "The {key_type} host key for {host}:{port} is different from the one in ~/.ssh/known_hosts. Someone may be intercepting the connection, so Petard will not connect. Update known_hosts yourself only if you know why the key changed."
                        ))
                        .size(12.0)
                        .color(t.danger),
                    )
                    .wrap(),
                );
            }
            SshProbe::Failed(e) => {
                ui.add(egui::Label::new(RichText::new(e).size(12.0).color(t.danger)).wrap());
            }
            SshProbe::HealthOk(text) => {
                ui.label(RichText::new(text).size(12.0).color(t.cyan));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form() -> SshForm {
        SshForm {
            label: String::new(),
            user: "alice".into(),
            host: "dev.example.com".into(),
            port: "2222".into(),
            remote_port: "7410".into(),
            key_path: String::new(),
        }
    }

    #[test]
    fn f11_ssh_form_validates_and_builds_a_keyless_profile() {
        let p = form().to_profile().unwrap();
        assert_eq!(p.id, "ssh-alice-dev-example-com-2222");
        assert_eq!(p.label, "alice@dev.example.com:2222");
        assert_eq!(p.remote_surface_port, 7410);
        assert_eq!(p.identity_file_path, None);
        assert_eq!(surface_key(&p), "ssh://dev.example.com:2222/7410");
        assert_eq!(
            crate::entry::recents::strip_userinfo(&surface_key(&p)),
            surface_key(&p)
        );
        assert_eq!(SshForm::blank().remote_port, "7410");
        assert_eq!(SshForm::blank().port, "22");

        let mut f = form();
        f.key_path = " C:\\Users\\me\\.ssh\\id_ed25519 ".into();
        assert_eq!(
            f.to_profile().unwrap().identity_file_path.as_deref(),
            Some("C:\\Users\\me\\.ssh\\id_ed25519")
        );
        for (edit, msg) in [
            (
                (|f: &mut SshForm| f.user.clear()) as fn(&mut SshForm),
                "Enter the SSH user name.",
            ),
            (|f| f.host = " ".into(), "Enter the SSH host."),
            (|f| f.port = "0".into(), "SSH port must be a number"),
            (|f| f.remote_port = "x".into(), "Remote Petard port must be"),
        ] {
            let mut f = form();
            edit(&mut f);
            let e = f.to_profile().unwrap_err();
            assert!(e.starts_with(msg), "{e}");
        }
        for bad in ["-oProxyCommand=calc", "h;id", "a b"] {
            let mut f = form();
            f.host = bad.into();
            assert!(f.to_profile().is_err(), "{bad}");
        }
        let mut f = form();
        f.key_path = "-----BEGIN OPENSSH PRIVATE KEY-----".into();
        assert!(f.to_profile().is_err());
    }

    fn unknown() -> HostKeyStatus {
        HostKeyStatus::Unknown {
            host: "dev.example.com".into(),
            port: 2222,
            key_type: "ssh-ed25519".into(),
            fingerprint: "256 SHA256:abc dev (ED25519)".into(),
            raw_key_line: "[dev.example.com]:2222 ssh-ed25519 AAAA".into(),
        }
    }

    #[test]
    fn f12_unknown_host_key_asks_before_trusting_and_trust_resumes_connect() {
        let mut f = SshFlow::new(Vec::new(), None, None);
        f.form = form();
        let Some(FlowAction::SshConnect(p)) = f.connect() else {
            panic!("connect");
        };
        assert_eq!(p.host, "dev.example.com");
        assert!(f.job.busy());
        f.on_probe(probe_for_key(unknown()).unwrap());
        assert!(!f.job.busy(), "the prompt hands control back to the user");
        assert!(matches!(f.probe, Some(SshProbe::NeedsTrust { .. })));
        assert_eq!(probe_for_key(HostKeyStatus::Trusted), None);

        match f.trust() {
            Some(FlowAction::SshTrust {
                raw_key_line,
                connect,
                ..
            }) => {
                assert_eq!(raw_key_line, "[dev.example.com]:2222 ssh-ed25519 AAAA");
                assert!(connect, "approval resumes the Connect that asked");
            }
            other => panic!("{other:?}"),
        }
        assert!(f.job.busy());
        assert_eq!(f.trust(), None, "one approval per prompt");

        let mut t = SshFlow::new(Vec::new(), None, None);
        t.form = form();
        assert!(matches!(t.test(), Some(FlowAction::SshTest(_))));
        assert_eq!(t.test(), None, "one check at a time");
        t.on_probe(probe_for_key(unknown()).unwrap());
        assert!(matches!(
            t.trust(),
            Some(FlowAction::SshTrust { connect: false, .. })
        ));
    }

    #[test]
    fn repeated_ssh_error_lines_show_once() {
        let line = "getaddrinfo invalid.invalid: No such host is known.";
        let stderr = format!("{line}\r\n{line}\r\n  {line}\n{line}\n");
        assert!(matches!(
            probe_for_key(HostKeyStatus::Unreachable(stderr.clone())),
            Some(SshProbe::Failed(m)) if m == format!("The host did not answer: {line}")
        ));
        assert_eq!(dedupe_lines("a\nb\na\n\nb\nc"), "a\nb\nc");

        let mut g = SshFlow::new(Vec::new(), None, None);
        g.on_probe(SshProbe::Failed(stderr));
        assert!(matches!(&g.probe, Some(SshProbe::Failed(m)) if m == line));
    }

    #[test]
    fn f13_changed_key_or_unreachable_never_connects() {
        let changed = probe_for_key(HostKeyStatus::Changed {
            host: "h".into(),
            port: 22,
            key_type: "ssh-ed25519".into(),
            expected_key: "A".into(),
            presented_key: "B".into(),
        })
        .unwrap();
        let mut f = SshFlow::new(Vec::new(), None, None);
        f.form = form();
        f.connect().unwrap();
        f.on_probe(changed.clone());
        assert_eq!(f.probe, Some(changed));
        assert_eq!(f.trust(), None, "a changed key offers no trust button");

        let mut g = SshFlow::new(Vec::new(), None, None);
        g.form = form();
        g.connect().unwrap();
        g.on_probe(SshProbe::Failed("ssh exited early".into()));
        assert_eq!(g.job.error(), Some("ssh exited early"));
        assert!(matches!(
            probe_for_key(HostKeyStatus::Unreachable(String::new())),
            Some(SshProbe::Failed(m)) if m.contains("did not answer")
        ));
        let mut bad = SshFlow::new(Vec::new(), None, None);
        bad.form = SshForm::blank();
        assert_eq!(bad.connect(), None);
        assert_eq!(bad.job.error(), Some("Enter the SSH user name."));
    }

    #[test]
    fn f14_saved_profiles_select_remove_and_render_connected_state() {
        let a = form().to_profile().unwrap();
        let mut bf = form();
        bf.host = "lab.local".into();
        let b = bf.to_profile().unwrap();
        let mut f = SshFlow::new(vec![a.clone(), b.clone()], Some(&b.id), None);
        assert_eq!(f.form.host, "lab.local");
        f.select(&a.id);
        assert_eq!(f.form.host, "dev.example.com");
        f.new_profile();
        assert_eq!(f.form, SshForm::blank());

        let mut live = SshFlow::new(vec![a], None, Some("alice@dev.example.com:2222".into()));
        let ctx = egui::Context::default();
        let env = FlowEnv {
            in_workspace: true,
            ..FlowEnv::test()
        };
        let mut actions = Vec::new();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                actions = live.show(ui, &Tokens::default(), &env);
            });
        });
        assert!(actions.is_empty());
        assert!(!live.job.busy());
    }
}
