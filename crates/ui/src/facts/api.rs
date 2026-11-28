// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! HTTP client for the Facts control-surface routes (`/api/facts*`).
//!
//! All network calls run off the egui UI thread (scheduled by `facts::live::FactsLiveFeed`).

use super::model::{FactItemDto, FactItemReply, FactsIndexDto, FactsIndexReply};
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;

const REQUEST_TIMEOUT: Duration = Duration::from_millis(2500);

#[derive(Debug, Clone, Default, Deserialize)]
struct ErrorDto {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FactsApiError {
    /// Transport failure: surface is unreachable.
    Offline(String),
    /// `409 no_project`: no active project open on the host.
    NoProject(String),
    /// `404` or `405`: endpoint not implemented on this host version yet (e.g. before H2).
    Unsupported(String),
    /// `400`/`409`/`500` with structured error payload.
    Bad {
        error: String,
        message: Option<String>,
    },
    /// Invalid JSON payload.
    Parse(String),
}

impl FactsApiError {
    pub fn message(&self) -> String {
        match self {
            Self::Offline(e) => format!("surface offline: {e}"),
            Self::NoProject(m) => m.clone(),
            Self::Unsupported(m) => m.clone(),
            Self::Bad { error, message } => match message {
                Some(m) if !m.is_empty() => format!("{error}: {m}"),
                _ => error.clone(),
            },
            Self::Parse(e) => format!("bad response: {e}"),
        }
    }
}

/// Minimal HTTP transport for Facts routes; `path` includes any query string.
pub trait FactsApi: Send + Sync + 'static {
    fn get(&self, path: &str) -> Result<(u16, String), String>;
    fn post(&self, path: &str, body: &Value) -> Result<(u16, String), String>;
    fn put(&self, path: &str, body: &Value) -> Result<(u16, String), String>;
}

/// Production transport talking to the configured control surface (`endpoints::surface`).
pub struct UreqFactsApi;

impl FactsApi for UreqFactsApi {
    fn get(&self, path: &str) -> Result<(u16, String), String> {
        let req = ureq::get(&crate::endpoints::surface(path)).timeout(REQUEST_TIMEOUT);
        finish(req.call())
    }

    fn post(&self, path: &str, body: &Value) -> Result<(u16, String), String> {
        let req = ureq::post(&crate::endpoints::surface(path)).timeout(REQUEST_TIMEOUT);
        finish(req.send_json(body.clone()))
    }

    fn put(&self, path: &str, body: &Value) -> Result<(u16, String), String> {
        let req = ureq::put(&crate::endpoints::surface(path)).timeout(REQUEST_TIMEOUT);
        finish(req.send_json(body.clone()))
    }
}

fn finish(res: Result<ureq::Response, ureq::Error>) -> Result<(u16, String), String> {
    match res {
        Ok(resp) => {
            let status = resp.status();
            resp.into_string()
                .map(|b| (status, b))
                .map_err(|e| e.to_string())
        }
        Err(ureq::Error::Status(code, resp)) => Ok((code, resp.into_string().unwrap_or_default())),
        Err(e) => Err(e.to_string()),
    }
}

/// Strict RFC 3986 path-segment percent-encoding (encodes `:` as `%3A` and `/` as `%2F`),
/// matching H1's `percent_decode` for `<kind>:<origin>:<rel_path>` IDs.
pub fn percent_encode_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for b in input.bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn classify_error(status: u16, body: &str) -> FactsApiError {
    let err: ErrorDto = serde_json::from_str(body).unwrap_or_default();
    let code = err.error.unwrap_or_else(|| format!("http_{status}"));
    let msg = err.message.clone();
    match status {
        404 | 405 => FactsApiError::Unsupported(
            msg.unwrap_or_else(|| format!("endpoint unavailable ({status})")),
        ),
        409 if code == "no_project" => {
            FactsApiError::NoProject(msg.unwrap_or_else(|| "No active project open".into()))
        }
        _ => FactsApiError::Bad {
            error: code,
            message: msg,
        },
    }
}

/// `GET /api/facts` (with optional `?since_epoch=N`).
pub fn fetch_index(
    api: &dyn FactsApi,
    since_epoch: Option<u64>,
) -> Result<FactsIndexReply, FactsApiError> {
    let path = match since_epoch {
        Some(epoch) if epoch > 0 => format!("/api/facts?since_epoch={epoch}"),
        _ => "/api/facts".to_string(),
    };
    let (status, body) = api.get(&path).map_err(FactsApiError::Offline)?;
    if status != 200 {
        return Err(classify_error(status, &body));
    }
    let val: Value =
        serde_json::from_str(&body).map_err(|e| FactsApiError::Parse(e.to_string()))?;
    if val
        .get("unchanged")
        .and_then(|b| b.as_bool())
        .unwrap_or(false)
    {
        let scan_epoch = val.get("scan_epoch").and_then(|n| n.as_u64()).unwrap_or(0);
        return Ok(FactsIndexReply::Unchanged { scan_epoch });
    }
    let idx: FactsIndexDto =
        serde_json::from_value(val).map_err(|e| FactsApiError::Parse(e.to_string()))?;
    Ok(FactsIndexReply::Full(Box::new(idx)))
}

/// `POST /api/facts/rescan`.
pub fn rescan(api: &dyn FactsApi) -> Result<FactsIndexDto, FactsApiError> {
    let (status, body) = api
        .post("/api/facts/rescan", &serde_json::json!({}))
        .map_err(FactsApiError::Offline)?;
    if status != 200 {
        return Err(classify_error(status, &body));
    }
    serde_json::from_str(&body).map_err(|e| FactsApiError::Parse(e.to_string()))
}

/// `GET /api/facts/items/{percent_encoded_id}` for lazy full-body fetch when `body_omitted == true`.
pub fn fetch_item(api: &dyn FactsApi, id: &str) -> Result<FactItemReply, FactsApiError> {
    let path = format!("/api/facts/items/{}", percent_encode_segment(id));
    let (status, body) = api.get(&path).map_err(FactsApiError::Offline)?;
    if status != 200 {
        return Err(classify_error(status, &body));
    }
    serde_json::from_str(&body).map_err(|e| FactsApiError::Parse(e.to_string()))
}

/// `POST /api/facts/import` with Section 6 payload `{ "paths": [string], "mode": "link"|"copy"|"ignore"|"unignore" }`.
/// Returns `Ok(Some(idx))` if the server returned an updated index, `Ok(None)` if it returned a
/// minimal ack, or `Err(FactsApiError::Unsupported(_))` before H2 write routes merge.
pub fn post_import(
    api: &dyn FactsApi,
    paths: &[String],
    mode: &str,
) -> Result<Option<FactsIndexDto>, FactsApiError> {
    let payload = serde_json::json!({ "paths": paths, "mode": mode });
    let (status, body) = api
        .post("/api/facts/import", &payload)
        .map_err(FactsApiError::Offline)?;
    if !(200..300).contains(&status) {
        return Err(classify_error(status, &body));
    }
    if let Ok(idx) = serde_json::from_str::<FactsIndexDto>(&body) {
        if !idx.project_id.is_empty() || !idx.items.is_empty() || idx.scan_epoch > 0 {
            return Ok(Some(idx));
        }
    }
    Ok(None)
}

/// `POST /api/facts/import` with `{ "mode": "trust_repo", "trusted": bool }` (matches H2 PR #170).
pub fn post_trust_repo(
    api: &dyn FactsApi,
    trusted: bool,
) -> Result<Option<FactsIndexDto>, FactsApiError> {
    let payload = serde_json::json!({ "mode": "trust_repo", "trusted": trusted });
    let (status, body) = api
        .post("/api/facts/import", &payload)
        .map_err(FactsApiError::Offline)?;
    if !(200..300).contains(&status) {
        return Err(classify_error(status, &body));
    }
    if let Ok(idx) = serde_json::from_str::<FactsIndexDto>(&body) {
        if !idx.project_id.is_empty() || !idx.items.is_empty() || idx.scan_epoch > 0 {
            return Ok(Some(idx));
        }
    }
    Ok(None)
}

/// Override-only `PUT /api/facts/items/{percent_encoded_id}` per Section 6 (`{ "enabled": bool }`,
/// no `expected_etag` required for override-only updates).
/// Returns `Err(FactsApiError::Unsupported(_))` cleanly if H2 write routes are not mounted yet.
pub fn put_item_override(
    api: &dyn FactsApi,
    id: &str,
    enabled: bool,
) -> Result<Option<FactItemDto>, FactsApiError> {
    let path = format!("/api/facts/items/{}", percent_encode_segment(id));
    let payload = serde_json::json!({ "enabled": enabled });
    let (status, body) = api.put(&path, &payload).map_err(FactsApiError::Offline)?;
    if !(200..300).contains(&status) {
        return Err(classify_error(status, &body));
    }
    if let Ok(reply) = serde_json::from_str::<FactItemReply>(&body) {
        return Ok(Some(reply.item));
    }
    if let Ok(item) = serde_json::from_str::<FactItemDto>(&body) {
        if !item.id.is_empty() {
            return Ok(Some(item));
        }
    }
    Ok(None)
}
