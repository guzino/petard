// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Desktop Connect / Disconnect for the host GitHub session.
//!
//! Connect runs `gh auth token` and falls back to a masked one-shot PAT. The token is posted
//! to `POST /api/github/session` and then dropped. Disconnect calls `DELETE /api/github/session`.
//! The status line is built from `source` and `login` only.

use crate::endpoints;
use crate::github::{self, TransientToken};
use serde_json::Value;
use std::process::{Command, Stdio};

/// Status line for the desktop session. Built only from `source` and `login`.
/// A body that names a token is refused, so the line cannot show one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionView {
    pub text: String,
    /// True only for a desktop session this button can disconnect.
    pub connected: bool,
}

/// A session worker result. A refresh that fails leaves the current line alone.
pub struct SessionUpdate {
    pub refresh: bool,
    pub result: Result<SessionView, String>,
}

pub fn session_view(value: &Value) -> Result<SessionView, String> {
    if value_has_secret_key(value) {
        return Err("session status included a token".into());
    }
    let source = value
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("none");
    let login = value
        .get("login")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if login.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("session status included a token".into());
    }
    let text = match source {
        "desktop_session" if login.is_empty() => "Connected".to_string(),
        "desktop_session" => format!("Connected as {login}"),
        "github_app" if login.is_empty() => "GitHub App connected".to_string(),
        "github_app" => format!("GitHub App connected as {login}"),
        "env_fallback" => "Using an environment token".to_string(),
        _ => "Not connected".to_string(),
    };
    Ok(SessionView {
        text,
        connected: source == "desktop_session",
    })
}

fn value_has_secret_key(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, child)| {
            let folded = key.to_ascii_lowercase();
            folded.contains("token")
                || folded.contains("secret")
                || folded.contains("private")
                || folded == "jwt"
                || folded == "pem"
                || value_has_secret_key(child)
        }),
        Value::Array(items) => items.iter().any(value_has_secret_key),
        _ => false,
    }
}

/// `None` means Connect should run `gh auth token`. `Some` is the masked one-shot fallback.
/// The PAT buffer is wiped whenever it is not left for a later clone.
pub fn take_connect_offer(
    signed_in: bool,
    pat: &mut String,
) -> Result<Option<TransientToken>, String> {
    if signed_in {
        return Ok(None);
    }
    let parsed = github::validate_one_shot_pat(pat);
    let mut raw = std::mem::take(pat);
    drop(TransientToken::new(std::mem::take(&mut raw)));
    match parsed {
        Ok(token) => Ok(Some(token)),
        Err(err) => Err(err),
    }
}

/// Runs `gh auth token`. The token stays in RAM and is not written anywhere.
pub fn fetch_gh_auth_token() -> Result<TransientToken, String> {
    let mut cmd = Command::new("gh");
    cmd.args(["auth", "token", "--hostname", "github.com"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_console_window(&mut cmd);
    let out = cmd
        .output()
        .map_err(|e| format!("run gh auth token: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("gh auth token failed: {}", stderr.trim()));
    }
    let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if token.is_empty() {
        return Err("gh auth token returned an empty token".into());
    }
    Ok(TransientToken::new(token))
}

/// Connect: `gh auth token` first, then the masked one-shot PAT. The local copy is cleared
/// before this returns.
pub fn run_session_connect(offer: Option<TransientToken>) -> Result<SessionView, String> {
    let from_gh = fetch_gh_auth_token();
    let token = match from_gh {
        Ok(token) => {
            drop(offer);
            token
        }
        Err(err) => match offer {
            Some(token) => token,
            None => return Err(err),
        },
    };
    let value = github::handoff_session(token)?;
    session_view(&value)
}

pub fn run_session_disconnect() -> Result<SessionView, String> {
    session_view(&delete_github_session()?)
}

pub fn run_session_status() -> Result<SessionView, String> {
    session_view(&get_github_status()?)
}

/// `DELETE /api/github/session`. Closing the app calls this too.
pub fn delete_github_session() -> Result<Value, String> {
    let url = first_url("/api/github/session", "/github/session")?;
    session_http(
        ureq::delete(&url)
            .timeout(std::time::Duration::from_millis(2000))
            .call(),
    )
}

/// `GET /api/github/status`.
pub fn get_github_status() -> Result<Value, String> {
    let mut last = "unreachable".to_string();
    for (_src, url) in endpoints::current().candidates("/api/github/status", "/github/status") {
        match ureq::get(&url)
            .timeout(std::time::Duration::from_millis(1200))
            .call()
        {
            Ok(resp) => {
                return resp
                    .into_json::<Value>()
                    .map_err(|e| format!("bad json: {e}"));
            }
            Err(e) => last = e.to_string(),
        }
    }
    Err(last)
}

fn first_url(surface: &str, host: &str) -> Result<String, String> {
    endpoints::current()
        .candidates(surface, host)
        .into_iter()
        .next()
        .map(|(_, url)| url)
        .ok_or_else(|| "no endpoint configured".to_string())
}

fn session_http(result: Result<ureq::Response, ureq::Error>) -> Result<Value, String> {
    match result {
        Ok(resp) => session_body(
            resp.status(),
            resp.into_json::<Value>().unwrap_or(Value::Null),
        ),
        Err(ureq::Error::Status(code, resp)) => {
            session_body(code, resp.into_json::<Value>().unwrap_or(Value::Null))
        }
        Err(e) => Err(format!("Could not reach the sandbox: {e}")),
    }
}

fn session_body(code: u16, value: Value) -> Result<Value, String> {
    if code >= 400 {
        let message = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("session request failed");
        Err(message.to_string())
    } else {
        Ok(value)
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
    use serde_json::json;

    #[test]
    fn session_status_shows_the_login_and_never_a_token() {
        let secret = "ghp_status_must_not_show";
        let view = session_view(&json!({
            "ok": true,
            "connected": true,
            "source": "desktop_session",
            "login": "guzino",
        }))
        .unwrap();
        assert_eq!(view.text, "Connected as guzino");
        assert!(view.connected);
        assert!(!view.text.contains(secret));
        assert!(!format!("{view:?}").contains(secret));
        assert!(!format!("{view:?}").contains("token"));
        assert!(session_view(&json!({
            "ok": true,
            "connected": true,
            "source": "desktop_session",
            "login": "guzino",
            "token": secret,
        }))
        .is_err());
        let env = session_view(&json!({
            "ok": true,
            "connected": true,
            "source": "env_fallback",
            "login": null,
        }))
        .unwrap();
        assert_eq!(env.text, "Using an environment token");
        assert!(!env.connected);
        let cleared = session_view(&json!({ "ok": true, "connected": false })).unwrap();
        assert_eq!(cleared.text, "Not connected");
        assert!(!cleared.connected);
    }

    #[test]
    fn connect_uses_gh_when_signed_in_and_a_masked_pat_otherwise() {
        let mut pat = String::from("ghp_keep_for_clone");
        assert!(take_connect_offer(true, &mut pat).unwrap().is_none());
        assert_eq!(pat, "ghp_keep_for_clone");
        let mut missing = String::new();
        assert!(take_connect_offer(false, &mut missing).is_err());
        let mut once = String::from("ghp_OneShotToken42");
        let offer = take_connect_offer(false, &mut once).unwrap().unwrap();
        assert!(once.is_empty());
        assert_eq!(offer.as_str(), "ghp_OneShotToken42");
        drop(offer);
        let mut spaced = String::from("bad token");
        assert!(take_connect_offer(false, &mut spaced).is_err());
        assert!(spaced.is_empty());
    }
}
