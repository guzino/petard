// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The GitHub read token (#979).
//!
//! Petard holds no GitHub write credential. The person pastes a fine-grained personal access
//! token with read-only permissions in Settings > Connection. This window keeps it in the OS
//! secret store (Windows Credential Manager; memory only where there is none) and sends it to
//! petard-host through the signed `POST /api/github/session` route. petard-host keeps it in
//! RAM only, so the app sends it again whenever the host reports none (first connect, host
//! restart). The desktop's own GitHub sign-in (`gh`) is never sent to petard-host.

use crate::endpoints;
use crate::github::TransientToken;
use crate::key_store::KeyStore;
use serde_json::Value;
use std::sync::{Arc, Mutex};

/// Every fine-grained personal access token starts with this.
pub const READ_TOKEN_PREFIX: &str = "github_pat_";
/// Classic, OAuth, user-to-server, installation and refresh tokens: all can carry write
/// access, so none of them is taken.
const REFUSED_PREFIXES: [&str; 5] = ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"];
/// Name of the token in the key store.
const STORE_ID: &str = "read-token";

pub const HOW_TO_CREATE: &str = "Create a fine-grained token in GitHub > Settings > Developer \
settings > Personal access tokens > Fine-grained tokens, with Contents: read (and Issues: read) \
and no write permission.";

/// Client-side check of a pasted token. Only a fine-grained token (`github_pat_...`) passes.
pub fn check_read_token(raw: &str) -> Result<TransientToken, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Paste a GitHub read token.".into());
    }
    if REFUSED_PREFIXES.iter().any(|p| trimmed.starts_with(p)) {
        return Err(format!(
            "This is a classic, OAuth or app token, which can carry write access. Petard takes \
             only a fine-grained read-only token. {HOW_TO_CREATE}"
        ));
    }
    if !trimmed.starts_with(READ_TOKEN_PREFIX) {
        return Err(format!(
            "That is not a fine-grained GitHub token (it starts with {READ_TOKEN_PREFIX}). \
             {HOW_TO_CREATE}"
        ));
    }
    // `github_pat_` and then letters, digits and `_` only, at least one (#1000 review).
    let rest = &trimmed[READ_TOKEN_PREFIX.len()..];
    if trimmed.len() > 512
        || rest.is_empty()
        || !rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err("The token has spaces or characters a GitHub token cannot have.".into());
    }
    Ok(TransientToken::new(trimmed.to_string()))
}

/// A classic, OAuth, user-to-server, installation or refresh token: one that can write.
/// Refused in any clone URL, whatever its host (#1000 review).
pub fn is_write_capable_token(token: &str) -> bool {
    let token = token.trim();
    REFUSED_PREFIXES.iter().any(|p| token.starts_with(p))
}

/// True for a token petard-host may receive for github.com: fine-grained only.
pub fn is_read_token(token: &str) -> bool {
    check_read_token(token).is_ok()
}

/// The status line. Built only from `source` and `login`; a body that names a token is
/// refused, so the line cannot show one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionView {
    pub text: String,
    pub connected: bool,
}

impl Default for SessionView {
    fn default() -> Self {
        Self {
            text: NO_TOKEN.to_string(),
            connected: false,
        }
    }
}

const NO_TOKEN: &str = "No GitHub read token";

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
    Ok(match source {
        "read_token" if login.is_empty() => SessionView {
            text: "Read token connected".into(),
            connected: true,
        },
        "read_token" => SessionView {
            text: format!("Read token connected as {login}"),
            connected: true,
        },
        _ => SessionView::default(),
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

/// The read token this window holds, shared by Settings, the GitHub sheet and the status
/// poller (which sends it again after a host restart).
#[derive(Default)]
pub struct ReadToken {
    store: Option<Arc<dyn KeyStore>>,
    held: Option<TransientToken>,
    pub view: SessionView,
    /// A Save or Remove is running.
    pub busy: bool,
    /// The last failure (refused token, host unreachable, store failure).
    pub error: Option<String>,
}

impl std::fmt::Debug for ReadToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadToken")
            .field("store", &self.store.as_ref().map(|s| s.name()))
            .field("held", &self.held.is_some())
            .field("view", &self.view)
            .finish()
    }
}

impl ReadToken {
    /// Backed by `store`, starting with the token it already holds (a valid one only).
    pub fn with_store(store: Arc<dyn KeyStore>) -> Self {
        let held = store
            .load(STORE_ID)
            .and_then(|raw| check_read_token(&raw).ok());
        Self {
            store: Some(store),
            held,
            ..Self::default()
        }
    }

    pub fn has_token(&self) -> bool {
        self.held.is_some()
    }

    pub fn store_name(&self) -> Option<&'static str> {
        self.store.as_ref().map(|s| s.name())
    }

    /// A copy of the held token for one request.
    fn copy(&self) -> Option<TransientToken> {
        self.held
            .as_ref()
            .map(|t| TransientToken::new(t.as_str().to_string()))
    }

    /// Keeps a token petard-host accepted, here and in the store.
    fn keep(&mut self, token: TransientToken) {
        if let Some(store) = &self.store {
            self.error = store
                .save(STORE_ID, token.as_str())
                .err()
                .map(|e| format!("{e}; the token is kept for this window only"));
        }
        self.held = Some(token);
    }

    /// Drops the token here and in the store.
    fn forget(&mut self) {
        self.held = None;
        if let Some(store) = &self.store {
            self.error = store.delete(STORE_ID).err();
        }
    }

    /// Takes a Save click: checks the draft (always wiping it) and marks the token busy.
    /// `Some` is the token for `spawn_save`.
    pub fn begin_save(&mut self, draft: &mut String) -> Option<TransientToken> {
        let checked = check_read_token(draft);
        drop(TransientToken::new(std::mem::take(draft)));
        match checked {
            Ok(token) => {
                self.busy = true;
                self.error = None;
                Some(token)
            }
            Err(e) => {
                self.error = Some(e);
                None
            }
        }
    }

    fn finish(&mut self, result: Result<SessionView, String>) {
        self.busy = false;
        match result {
            Ok(view) => self.view = view,
            Err(e) => self.error = Some(e),
        }
    }
}

pub type SharedReadToken = Arc<Mutex<ReadToken>>;

/// Sends `token` to petard-host; on success the token is kept in the store.
pub fn spawn_save(shared: SharedReadToken, token: TransientToken, ctx: eframe::egui::Context) {
    std::thread::Builder::new()
        .name("petard-gh-read-token".into())
        .spawn(move || {
            let result = crate::chat::client::post_github_session(&token)
                .and_then(|value| session_view(&value));
            if let Ok(mut g) = shared.lock() {
                if result.is_ok() {
                    g.keep(token);
                }
                g.finish(result);
            }
            ctx.request_repaint();
        })
        .ok();
}

/// Removes the token from the store and from petard-host.
pub fn spawn_remove(shared: SharedReadToken, ctx: eframe::egui::Context) {
    if let Ok(mut g) = shared.lock() {
        g.forget();
        g.busy = true;
    }
    std::thread::Builder::new()
        .name("petard-gh-read-token".into())
        .spawn(move || {
            let result = delete_github_session().and_then(|value| session_view(&value));
            if let Ok(mut g) = shared.lock() {
                let store_error = g.error.take();
                g.finish(result);
                if g.error.is_none() {
                    g.error = store_error;
                }
            }
            ctx.request_repaint();
        })
        .ok();
}

/// Reads `GET /api/github/status` and, when petard-host holds no token but this window
/// does, sends it again. Blocking; returns the status line.
pub fn refresh(shared: &SharedReadToken) -> Result<SessionView, String> {
    let view = session_view(&get_github_status()?)?;
    let resend = if view.connected {
        None
    } else {
        shared.lock().ok().and_then(|g| g.copy())
    };
    let view = match resend {
        Some(token) => crate::chat::client::post_github_session(&token)
            .and_then(|value| session_view(&value))?,
        None => view,
    };
    if let Ok(mut g) = shared.lock() {
        if !g.busy {
            g.view = view.clone();
        }
    }
    Ok(view)
}

/// `DELETE /api/github/session`. Closing the app calls this too.
pub fn delete_github_session() -> Result<Value, String> {
    let _held = crate::endpoints::hold();
    let url = endpoints::current()
        .candidates("/api/github/session", "/github/session")
        .into_iter()
        .next()
        .map(|(_, url)| url)
        .ok_or_else(|| "no endpoint configured".to_string())?;
    session_http(crate::human_key::call(
        ureq::delete(&url).timeout(std::time::Duration::from_millis(2000)),
    ))
}

/// `GET /api/github/status`.
fn get_github_status() -> Result<Value, String> {
    let _held = crate::endpoints::hold();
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

fn session_http(result: Result<ureq::Response, ureq::Error>) -> Result<Value, String> {
    match result {
        Ok(resp) => session_result(
            resp.status(),
            resp.into_json::<Value>().unwrap_or(Value::Null),
        ),
        Err(ureq::Error::Status(code, resp)) => {
            session_result(code, resp.into_json::<Value>().unwrap_or(Value::Null))
        }
        Err(e) => Err(format!("Could not reach the sandbox: {e}")),
    }
}

/// A session reply: the body on 2xx, otherwise the reason in words (`detail` first).
pub fn session_result(code: u16, value: Value) -> Result<Value, String> {
    if code < 400 {
        return Ok(value);
    }
    let text = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    Err(text("detail")
        .or_else(|| (code == 401).then(|| "GitHub did not accept this token.".to_string()))
        .or_else(|| text("error"))
        .unwrap_or_else(|| format!("GitHub read token request failed (HTTP {code})")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key_store::MemoryStore;
    use serde_json::json;

    fn fine_grained() -> String {
        format!("{READ_TOKEN_PREFIX}{}", "11AAAAAAA0fixture0only")
    }

    /// #1000 review: `github_pat_` with nothing after it, or with a character a GitHub
    /// token cannot have, is refused.
    #[test]
    fn a_malformed_fine_grained_token_is_refused() {
        for rest in ["", "a-b", "a.b", "a/b", "a:b", "a%20b", "\u{e4}"] {
            let token = format!("{READ_TOKEN_PREFIX}{rest}");
            assert!(check_read_token(&token).is_err(), "{token:?}");
            assert!(!is_read_token(&token), "{token:?}");
        }
        assert!(check_read_token(&format!("{READ_TOKEN_PREFIX}11A_b9")).is_ok());
    }

    #[test]
    fn only_a_fine_grained_token_passes_the_client_check() {
        for prefix in REFUSED_PREFIXES {
            let token = format!("{prefix}{}", "x".repeat(36));
            let err = check_read_token(&token).map(|_| ()).expect_err(prefix);
            assert!(err.contains("fine-grained"), "{err}");
            assert!(err.contains("Contents: read"), "{err}");
            assert!(err.contains("Fine-grained tokens"), "{err}");
            assert!(!err.contains(&token), "the refusal never repeats the token");
            assert!(!is_read_token(&token));
        }
        let ok = check_read_token(&format!("  {}\n", fine_grained())).unwrap();
        assert_eq!(ok.as_str(), fine_grained());
        assert!(is_read_token(&fine_grained()));
        assert!(check_read_token("").is_err());
        assert!(check_read_token("some-other-token").is_err());
        assert!(check_read_token(&format!("{} x", fine_grained())).is_err());
    }

    #[test]
    fn status_line_maps_the_read_token_and_never_shows_a_token() {
        let view = session_view(&json!({
            "ok": true,
            "connected": true,
            "source": "read_token",
            "login": "guzino",
        }))
        .unwrap();
        assert_eq!(view.text, "Read token connected as guzino");
        assert!(view.connected);
        let anon = session_view(&json!({ "ok": true, "source": "read_token" })).unwrap();
        assert_eq!(anon.text, "Read token connected");
        for source in ["none", "desktop_session", "github_app", "env_fallback"] {
            let view =
                session_view(&json!({ "ok": true, "source": source, "login": "x" })).unwrap();
            assert_eq!(view.text, "No GitHub read token", "{source}");
            assert!(!view.connected);
        }
        assert!(session_view(&json!({
            "source": "read_token",
            "login": "guzino",
            "token": fine_grained(),
        }))
        .is_err());
        assert!(session_view(&json!({ "source": "read_token", "login": "a b" })).is_err());
    }

    #[test]
    fn host_refusals_read_as_words() {
        let refused = session_result(
            400,
            json!({ "ok": false, "error": "read_token_refused", "detail": "Use a fine-grained token." }),
        );
        assert_eq!(refused.unwrap_err(), "Use a fine-grained token.");
        let rejected = session_result(401, json!({ "ok": false, "error": "github_rejected" }));
        assert_eq!(rejected.unwrap_err(), "GitHub did not accept this token.");
        assert!(session_result(200, json!({ "ok": true })).is_ok());
    }

    #[test]
    fn save_wipes_the_draft_and_the_store_keeps_only_an_accepted_token() {
        let store = Arc::new(MemoryStore::default());
        let mut rt = ReadToken::with_store(store.clone());
        assert!(!rt.has_token());
        assert_eq!(rt.store_name(), Some("test store"));

        let mut draft = format!("ghp_{}", "x".repeat(36));
        assert!(rt.begin_save(&mut draft).is_none());
        assert!(draft.is_empty(), "a refused draft is wiped too");
        assert!(rt.error.as_deref().unwrap().contains("fine-grained"));
        assert!(!rt.busy);

        let mut draft = fine_grained();
        let token = rt.begin_save(&mut draft).expect("accepted");
        assert!(draft.is_empty());
        assert!(rt.busy && rt.error.is_none());
        assert!(
            store.load(STORE_ID).is_none(),
            "stored only once the host took it"
        );
        rt.keep(token);
        rt.finish(Ok(SessionView {
            text: "Read token connected as alice".into(),
            connected: true,
        }));
        assert!(!rt.busy && rt.has_token());
        assert_eq!(store.load(STORE_ID), Some(fine_grained()));
        assert_eq!(rt.copy().unwrap().as_str(), fine_grained());
        assert!(!format!("{rt:?}").contains(READ_TOKEN_PREFIX));

        // A new window starts with the stored token; a classic one in the store is ignored.
        assert!(ReadToken::with_store(store.clone()).has_token());
        rt.forget();
        assert!(!rt.has_token());
        assert!(store.load(STORE_ID).is_none());
        store
            .save(STORE_ID, &format!("ghp_{}", "y".repeat(36)))
            .unwrap();
        assert!(!ReadToken::with_store(store).has_token());
    }
}
