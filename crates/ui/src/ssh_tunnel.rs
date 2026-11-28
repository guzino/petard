// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! B3: Desktop OpenSSH tunnel manager (`ssh -N -L`) for connecting Petard to a remote Linux
//! sandbox without storing private keys or passphrases.

#![allow(dead_code)]

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Saved SSH tunnel target. Stores only connection coordinates and an optional identity file
/// *path* -- never private key contents or passphrases.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SshProfile {
    pub id: String,
    pub label: String,
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    pub user: String,
    #[serde(default = "default_remote_surface_port")]
    pub remote_surface_port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_file_path: Option<String>,
}

fn default_ssh_port() -> u16 {
    22
}

fn default_remote_surface_port() -> u16 {
    7410
}

impl SshProfile {
    /// Strict validation against flag injection (`-oProxyCommand=...`), shell metacharacters,
    /// control chars, and accidental private-key material in `identity_file_path`.
    pub fn validate(&self) -> Result<(), String> {
        validate_ssh_token("host", &self.host, false)?;
        validate_ssh_token("user", &self.user, false)?;
        if self.port == 0 {
            return Err("SSH port must be between 1 and 65535".into());
        }
        if self.remote_surface_port == 0 {
            return Err("Remote surface port must be between 1 and 65535".into());
        }
        if let Some(ref key_path) = self.identity_file_path {
            let trimmed = key_path.trim();
            if trimmed.is_empty() {
                return Err("Identity file path must not be blank (omit if unused)".into());
            }
            if trimmed.starts_with('-') {
                return Err("Identity file path must not start with '-'".into());
            }
            if trimmed.contains("-----BEGIN") || trimmed.contains("PRIVATE KEY") {
                return Err(
                    "Identity file must be a filesystem path, never raw private key contents"
                        .into(),
                );
            }
            if trimmed.chars().any(|c| c.is_control() || c == '\0') {
                return Err("Identity file path contains invalid control characters".into());
            }
        }
        Ok(())
    }

    pub fn destination(&self) -> String {
        format!("{}@{}", self.user.trim(), self.host.trim())
    }
}

fn validate_ssh_token(field: &str, raw: &str, allow_spaces: bool) -> Result<(), String> {
    let val = raw.trim();
    if val.is_empty() {
        return Err(format!("SSH {field} must not be empty"));
    }
    if val.len() > 253 {
        return Err(format!("SSH {field} is too long"));
    }
    if val.starts_with('-') {
        return Err(format!("SSH {field} must not start with '-'"));
    }
    const FORBIDDEN: &[char] = &[
        ';', '|', '&', '`', '$', '(', ')', '<', '>', '\\', '\'', '"', '@', '/', '*', '?',
    ];
    for ch in val.chars() {
        if ch.is_control() || ch == '\0' {
            return Err(format!("SSH {field} contains invalid control characters"));
        }
        if !allow_spaces && ch.is_whitespace() {
            return Err(format!("SSH {field} must not contain whitespace"));
        }
        if FORBIDDEN.contains(&ch) {
            return Err(format!("SSH {field} contains disallowed character '{ch}'"));
        }
    }
    Ok(())
}

/// Builds a direct argv list for `ssh -N -L` (never invoked through a shell).
/// Always enforces `BatchMode=yes`, `ExitOnForwardFailure=yes`, and `StrictHostKeyChecking=yes`
/// so unknown host keys are never silently auto-trusted.
pub fn build_tunnel_args(
    profile: &SshProfile,
    local_port: u16,
    known_hosts_override: Option<&Path>,
) -> Result<Vec<String>, String> {
    profile.validate()?;
    if local_port == 0 {
        return Err("local forward port must be non-zero".into());
    }
    let mut args = vec![
        "-N".to_string(),
        "-T".to_string(),
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        "ExitOnForwardFailure=yes".to_string(),
        "-o".to_string(),
        "StrictHostKeyChecking=yes".to_string(),
        "-o".to_string(),
        "ServerAliveInterval=15".to_string(),
        "-o".to_string(),
        "ServerAliveCountMax=3".to_string(),
        "-o".to_string(),
        "ConnectTimeout=10".to_string(),
    ];
    if let Some(kh) = known_hosts_override {
        let s = kh
            .to_str()
            .ok_or_else(|| "known_hosts path is not valid UTF-8".to_string())?;
        if s.chars().any(|c| c.is_control() || c == '\0') {
            return Err("known_hosts path contains control characters".into());
        }
        args.push("-o".to_string());
        args.push(format!("UserKnownHostsFile={s}"));
    }
    args.push("-p".to_string());
    args.push(profile.port.to_string());
    if let Some(ref key_path) = profile.identity_file_path {
        args.push("-i".to_string());
        args.push(key_path.trim().to_string());
    }
    args.push("-L".to_string());
    args.push(format!(
        "127.0.0.1:{local_port}:127.0.0.1:{}",
        profile.remote_surface_port
    ));
    args.push("--".to_string());
    args.push(profile.destination());
    Ok(args)
}

/// One public host key returned by `ssh-keyscan`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedHostKey {
    pub host_pattern: String,
    pub key_type: String,
    pub key_data: String,
    pub raw_line: String,
}

/// Result of checking a remote host key against local `known_hosts` (explicit TOFU).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyStatus {
    Trusted,
    Unknown {
        host: String,
        port: u16,
        key_type: String,
        fingerprint: String,
        raw_key_line: String,
    },
    Changed {
        host: String,
        port: u16,
        key_type: String,
        expected_key: String,
        presented_key: String,
    },
    Unreachable(String),
}

/// Parses non-comment lines from `ssh-keyscan` output.
pub fn parse_ssh_keyscan_output(stdout: &str) -> Vec<ScannedHostKey> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(host_pattern) = parts.next() else {
            continue;
        };
        let Some(key_type) = parts.next() else {
            continue;
        };
        let Some(key_data) = parts.next() else {
            continue;
        };
        out.push(ScannedHostKey {
            host_pattern: host_pattern.to_string(),
            key_type: key_type.to_string(),
            key_data: key_data.to_string(),
            raw_line: format!("{host_pattern} {key_type} {key_data}"),
        });
    }
    out
}

/// Formats the canonical OpenSSH host selector used in `known_hosts` (`host` or `[host]:port`).
pub fn known_hosts_selector(host: &str, port: u16) -> String {
    let h = host.trim().to_ascii_lowercase();
    if port == 22 {
        h
    } else {
        format!("[{h}]:{port}")
    }
}

/// Checks a scanned host key against `known_hosts` text without modifying any file.
/// Never auto-trusts unknown keys; returns `HostKeyStatus::Unknown` for explicit TOFU approval
/// or `HostKeyStatus::Changed` if an existing key of the same type differs.
pub fn check_known_hosts(
    known_hosts_text: &str,
    host: &str,
    port: u16,
    scanned: &ScannedHostKey,
    fingerprint: &str,
) -> HostKeyStatus {
    let selector = known_hosts_selector(host, port);
    let mut mismatched: Option<String> = None;

    for line in known_hosts_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('@') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hosts_col) = parts.next() else {
            continue;
        };
        let Some(key_type) = parts.next() else {
            continue;
        };
        let Some(key_data) = parts.next() else {
            continue;
        };
        let host_matches = hosts_col
            .split(',')
            .any(|h| h.trim().eq_ignore_ascii_case(&selector));
        if !host_matches || key_type != scanned.key_type {
            continue;
        }
        if key_data == scanned.key_data {
            return HostKeyStatus::Trusted;
        }
        mismatched = Some(key_data.to_string());
    }

    if let Some(expected_key) = mismatched {
        return HostKeyStatus::Changed {
            host: host.trim().to_string(),
            port,
            key_type: scanned.key_type.clone(),
            expected_key,
            presented_key: scanned.key_data.clone(),
        };
    }

    HostKeyStatus::Unknown {
        host: host.trim().to_string(),
        port,
        key_type: scanned.key_type.clone(),
        fingerprint: fingerprint.to_string(),
        raw_key_line: format!("{selector} {} {}", scanned.key_type, scanned.key_data),
    }
}

/// Appends one explicitly user-approved host-key line to `known_hosts_path`.
pub fn approve_tofu_host_key(known_hosts_path: &Path, raw_key_line: &str) -> Result<(), String> {
    let trimmed = raw_key_line.trim();
    if trimmed.is_empty()
        || trimmed.contains('\n')
        || trimmed.contains('\r')
        || trimmed.contains('\0')
    {
        return Err("invalid host key line".into());
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() < 3 {
        return Err("host key line must have '<host> <type> <key>'".into());
    }
    if let Some(parent) = known_hosts_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create known_hosts parent dir: {e}"))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(known_hosts_path)
        .map_err(|e| format!("open known_hosts: {e}"))?;
    writeln!(file, "{trimmed}").map_err(|e| format!("write known_hosts: {e}"))?;
    Ok(())
}

/// Probes remote host key via `ssh-keyscan` + `ssh-keygen -lf` and compares against `known_hosts`.
pub fn inspect_remote_host_key(
    profile: &SshProfile,
    known_hosts_path: &Path,
) -> Result<HostKeyStatus, String> {
    profile.validate()?;
    let mut cmd = Command::new("ssh-keyscan");
    cmd.args([
        "-T",
        "8",
        "-p",
        &profile.port.to_string(),
        "--",
        profile.host.trim(),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    hide_console_window(&mut cmd);

    let out = cmd
        .output()
        .map_err(|e| format!("spawn ssh-keyscan (is OpenSSH installed?): {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Ok(HostKeyStatus::Unreachable(stderr.trim().to_string()));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let keys = parse_ssh_keyscan_output(&stdout);
    let preferred = keys
        .iter()
        .find(|k| k.key_type == "ssh-ed25519")
        .or_else(|| keys.first());
    let Some(scanned) = preferred else {
        return Ok(HostKeyStatus::Unreachable(
            "no host keys returned by ssh-keyscan".into(),
        ));
    };

    let fingerprint = fingerprint_key_line(&scanned.raw_line)
        .unwrap_or_else(|_| format!("{} (raw key)", scanned.key_type));
    let kh_text = std::fs::read_to_string(known_hosts_path).unwrap_or_default();
    Ok(check_known_hosts(
        &kh_text,
        &profile.host,
        profile.port,
        scanned,
        &fingerprint,
    ))
}

fn fingerprint_key_line(raw_line: &str) -> Result<String, String> {
    let mut cmd = Command::new("ssh-keygen");
    cmd.args(["-lf", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    hide_console_window(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("spawn ssh-keygen: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{raw_line}");
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("wait ssh-keygen: {e}"))?;
    if !out.status.success() {
        return Err("ssh-keygen fingerprint failed".into());
    }
    let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok(line)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthProbe {
    pub ok: bool,
    pub status_code: u16,
    pub body: String,
}

/// Probes `GET <base_url>/health` on the forwarded loopback surface endpoint.
pub fn probe_surface_health(base_url: &str, timeout: Duration) -> Result<HealthProbe, String> {
    let url = format!("{}/health", base_url.trim_end_matches('/'));
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(timeout)
        .timeout_read(timeout)
        .timeout_write(timeout)
        .build();
    match agent.get(&url).call() {
        Ok(resp) => {
            let status_code = resp.status();
            let body = resp.into_string().unwrap_or_default();
            Ok(HealthProbe {
                ok: (200..300).contains(&status_code),
                status_code,
                body,
            })
        }
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_string().unwrap_or_default();
            Ok(HealthProbe {
                ok: false,
                status_code: code,
                body,
            })
        }
        Err(e) => Err(format!("health probe failed: {e}")),
    }
}

/// Picks an unused loopback TCP port for the local end of `ssh -L`.
pub fn pick_ephemeral_local_port() -> Result<u16, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("bind ephemeral loopback port: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("read ephemeral port: {e}"))?
        .port();
    Ok(port)
}

/// Running desktop-managed OpenSSH tunnel. Kills the child `ssh` process automatically on `Drop`.
pub struct SshTunnel {
    profile: SshProfile,
    local_port: u16,
    local_surface_url: String,
    child: Option<Child>,
}

impl SshTunnel {
    /// Spawns `ssh -N -L` and waits up to `wait_timeout` for the forwarded `/health` probe to pass.
    pub fn connect(
        profile: SshProfile,
        known_hosts_override: Option<&Path>,
        wait_timeout: Duration,
    ) -> Result<Self, String> {
        let local_port = pick_ephemeral_local_port()?;
        let args = build_tunnel_args(&profile, local_port, known_hosts_override)?;
        let mut cmd = Command::new("ssh");
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        hide_console_window(&mut cmd);

        let child = cmd
            .spawn()
            .map_err(|e| format!("spawn ssh (is OpenSSH installed?): {e}"))?;
        let local_surface_url = format!("http://127.0.0.1:{local_port}");
        let mut tunnel = Self {
            profile,
            local_port,
            local_surface_url,
            child: Some(child),
        };

        let deadline = Instant::now() + wait_timeout;
        while Instant::now() < deadline {
            if let Some(ref mut c) = tunnel.child {
                if let Ok(Some(status)) = c.try_wait() {
                    let mut err_msg = String::new();
                    if let Some(mut stderr) = c.stderr.take() {
                        let _ = std::io::Read::read_to_string(&mut stderr, &mut err_msg);
                    }
                    tunnel.child = None;
                    let detail = err_msg.trim();
                    return Err(if detail.is_empty() {
                        format!("ssh exited early with {status}")
                    } else {
                        format!("ssh exited early ({status}): {detail}")
                    });
                }
            }
            if let Ok(probe) =
                probe_surface_health(&tunnel.local_surface_url, Duration::from_millis(400))
            {
                if probe.ok {
                    return Ok(tunnel);
                }
            }
            std::thread::sleep(Duration::from_millis(120));
        }

        tunnel.disconnect();
        Err(format!(
            "SSH tunnel did not reach remote Petard /health within {}s",
            wait_timeout.as_secs()
        ))
    }

    pub fn profile(&self) -> &SshProfile {
        &self.profile
    }

    pub fn local_port(&self) -> u16 {
        self.local_port
    }

    pub fn local_surface_url(&self) -> &str {
        &self.local_surface_url
    }

    pub fn is_alive(&mut self) -> bool {
        match self.child.as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(None)),
            None => false,
        }
    }

    pub fn disconnect(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for SshTunnel {
    fn drop(&mut self) {
        self.disconnect();
    }
}

#[cfg(windows)]
fn hide_console_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console_window(_cmd: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn sample_profile() -> SshProfile {
        SshProfile {
            id: "ssh-1".into(),
            label: "Lab Linux".into(),
            host: "dev.example.com".into(),
            port: 2222,
            user: "alice".into(),
            remote_surface_port: 7410,
            identity_file_path: Some("/home/alice/.ssh/id_ed25519".into()),
        }
    }

    #[test]
    fn profile_validation_rejects_flag_injection_and_raw_keys() {
        assert!(sample_profile().validate().is_ok());

        for bad_host in [
            "",
            "-oProxyCommand=calc",
            "host;rm -rf /",
            "bad host",
            "user@host",
            "host\nnewline",
        ] {
            let mut p = sample_profile();
            p.host = bad_host.into();
            assert!(p.validate().is_err(), "must reject host {bad_host:?}");
        }

        for bad_user in ["", "-oPermitLocalCommand=yes", "alice;id", "a b"] {
            let mut p = sample_profile();
            p.user = bad_user.into();
            assert!(p.validate().is_err(), "must reject user {bad_user:?}");
        }

        let mut p = sample_profile();
        p.identity_file_path = Some("-oProxyCommand=evil".into());
        assert!(p.validate().is_err());

        let mut p_pem = sample_profile();
        p_pem.identity_file_path = Some("-----BEGIN OPENSSH PRIVATE KEY-----".into());
        assert!(p_pem.validate().is_err());

        let mut p_zero = sample_profile();
        p_zero.port = 0;
        assert!(p_zero.validate().is_err());
    }

    #[test]
    fn build_tunnel_args_enforces_strict_host_key_checking_and_double_dash() {
        let p = sample_profile();
        let args = build_tunnel_args(&p, 17410, None).unwrap();
        assert!(args.contains(&"-N".to_string()));
        assert!(args.contains(&"BatchMode=yes".to_string()));
        assert!(args.contains(&"ExitOnForwardFailure=yes".to_string()));
        assert!(args.contains(&"StrictHostKeyChecking=yes".to_string()));
        assert!(args.contains(&"127.0.0.1:17410:127.0.0.1:7410".to_string()));
        let len = args.len();
        assert_eq!(args[len - 2], "--");
        assert_eq!(args[len - 1], "alice@dev.example.com");
    }

    #[test]
    fn tofu_known_hosts_detects_trusted_unknown_and_changed() {
        let scanned = ScannedHostKey {
            host_pattern: "[dev.example.com]:2222".into(),
            key_type: "ssh-ed25519".into(),
            key_data: "AAAAC3NzaC1lZDI1NTE5AAAAITestKeyData".into(),
            raw_line: "[dev.example.com]:2222 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKeyData"
                .into(),
        };

        // Empty known_hosts -> Unknown (never auto-trusted).
        let st = check_known_hosts("", "dev.example.com", 2222, &scanned, "SHA256:abc");
        assert!(matches!(st, HostKeyStatus::Unknown { .. }), "{st:?}");

        // Matching entry -> Trusted.
        let kh_ok = "[dev.example.com]:2222 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKeyData\n";
        let st_ok = check_known_hosts(kh_ok, "dev.example.com", 2222, &scanned, "SHA256:abc");
        assert_eq!(st_ok, HostKeyStatus::Trusted);

        // Different key for same host/type -> Changed.
        let kh_diff = "[dev.example.com]:2222 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOtherKey\n";
        let st_diff = check_known_hosts(kh_diff, "dev.example.com", 2222, &scanned, "SHA256:abc");
        assert!(
            matches!(st_diff, HostKeyStatus::Changed { .. }),
            "{st_diff:?}"
        );
    }

    #[test]
    fn approve_tofu_host_key_writes_valid_line_and_rejects_multiline_injection() {
        let dir = std::env::temp_dir().join(format!("petard-ssh-tofu-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let kh = dir.join("known_hosts");

        assert!(
            approve_tofu_host_key(&kh, "host ssh-ed25519 AAAA\nevil ssh-ed25519 BBBB").is_err()
        );
        assert!(approve_tofu_host_key(&kh, "incomplete").is_err());

        approve_tofu_host_key(&kh, "[dev.example.com]:2222 ssh-ed25519 AAAATest").unwrap();
        let content = std::fs::read_to_string(&kh).unwrap();
        assert!(content.contains("[dev.example.com]:2222 ssh-ed25519 AAAATest"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_surface_health_reads_loopback_http() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf);
            let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
            let _ = sock.write_all(resp.as_bytes());
        });

        let probe =
            probe_surface_health(&format!("http://{addr}"), Duration::from_secs(2)).unwrap();
        assert!(probe.ok);
        assert_eq!(probe.status_code, 200);
        assert!(probe.body.contains("\"ok\":true"));
        handle.join().unwrap();
    }

    #[test]
    fn drop_kills_child_process_cleanly() {
        #[cfg(windows)]
        let child = {
            let mut cmd = Command::new("powershell");
            cmd.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            hide_console_window(&mut cmd);
            cmd.spawn().unwrap()
        };
        #[cfg(not(windows))]
        let child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let mut tunnel = SshTunnel {
            profile: sample_profile(),
            local_port: 17410,
            local_surface_url: "http://127.0.0.1:17410".into(),
            child: Some(child),
        };
        assert!(tunnel.is_alive());
        tunnel.disconnect();
        assert!(!tunnel.is_alive());
    }
}
