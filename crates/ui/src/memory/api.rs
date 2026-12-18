// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Wire types and typed calls for the control surface `/api/memory/*` routes.
//!
//! Every call goes through [`MemoryApi`] so the UI thread never performs HTTP itself: the live
//! feed runs these on worker threads, and tests substitute a mock transport.

use super::ledger::{MemOpDto, OpsDto};
use crate::review::feed::ConstraintItemDto;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;

#[cfg(test)]
pub const SCHEMA: u32 = 1;
pub const MAPS_PAGE_LIMIT: usize = 2048;
pub const MAPS_MAX_PAGES: usize = 8;
pub const OPS_PAGE_LIMIT: usize = 1000;
pub const OPS_MAX_PAGES: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TargetDto {
    pub target_id: String,
    pub pid: i64,
    #[serde(default)]
    pub program: String,
    pub state: String,
    #[serde(default)]
    pub epoch: u64,
    #[serde(default)]
    pub write_seq: u64,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub exit_code: Option<i64>,
    #[serde(default)]
    pub regions_total: u64,
    #[serde(default)]
    pub regions_hash: String,
    #[serde(default)]
    pub breakpoints: u64,
}

impl TargetDto {
    pub fn is_stopped(&self) -> bool {
        self.state == "stopped"
    }

    pub fn is_running(&self) -> bool {
        self.state == "running"
    }

    pub fn is_gone(&self) -> bool {
        self.state == "exited" || self.state == "detached"
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct TargetsDto {
    #[allow(dead_code)]
    pub schema: u32,
    #[serde(default)]
    pub sandbox_backend: String,
    #[serde(default)]
    pub targets: Vec<TargetDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RegionDto {
    pub start: u64,
    pub end: u64,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub perms: String,
    #[serde(default)]
    pub offset: u64,
    #[serde(default)]
    pub dev: String,
    #[serde(default)]
    pub inode: u64,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub jit_like: bool,
    #[serde(default)]
    pub rwx: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct MapsDto {
    pub schema: u32,
    pub target_id: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub epoch: u64,
    #[serde(default)]
    pub fresh: bool,
    #[serde(default)]
    pub hash: String,
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub regions: Vec<RegionDto>,
    #[serde(default)]
    pub next_cursor: Option<String>,
    #[serde(default)]
    pub unchanged: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RegsDto {
    pub target_id: String,
    pub tid: i64,
    #[serde(default)]
    pub epoch: u64,
    #[serde(default)]
    pub write_seq: u64,
    #[serde(default)]
    pub regs: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct HoleDto {
    pub addr: u64,
    pub len: u64,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MaskedDto {
    pub addr: u64,
    pub original: u8,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChunkDto {
    pub addr: u64,
    pub len: u64,
    pub bytes_hex: String,
    #[serde(default)]
    pub holes: Vec<HoleDto>,
    #[serde(default)]
    pub masked_breakpoints: Vec<MaskedDto>,
}

impl ChunkDto {
    pub fn bytes(&self) -> Result<Vec<u8>, String> {
        decode_hex(&self.bytes_hex)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReadDto {
    pub target_id: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub epoch: u64,
    #[serde(default)]
    pub write_seq: u64,
    #[serde(default)]
    pub torn: bool,
    #[serde(flatten)]
    pub chunk: ChunkDto,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReadBatchDto {
    pub target_id: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub epoch: u64,
    #[serde(default)]
    pub write_seq: u64,
    #[serde(default)]
    pub torn: bool,
    #[serde(default)]
    pub results: Vec<ChunkDto>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EvalResultDto {
    pub expr: String,
    pub kind: String,
    pub value: u64,
    #[serde(default)]
    pub addr: Option<u64>,
    #[serde(default)]
    pub derefs: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EvalDto {
    pub target_id: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub epoch: u64,
    pub result: EvalResultDto,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ErrorDto {
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub current_epoch: Option<u64>,
}

/// One memory WS event (`memory_epoch`, `memory_regions_changed`, or `memory_op`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MemoryWsEvent {
    #[serde(rename = "type")]
    pub kind: String,
    pub target_id: String,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub epoch: u64,
    #[serde(default)]
    pub write_seq: Option<u64>,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub hash: Option<String>,
    #[serde(default)]
    pub total: Option<u64>,
    /// Ledger summary carried by a `memory_op` event (no bytes).
    #[serde(skip)]
    pub op: Option<MemOpDto>,
}

impl MemoryWsEvent {
    pub fn parse(v: &Value) -> Option<Self> {
        let kind = v.get("type")?.as_str()?;
        if !matches!(
            kind,
            "memory_epoch" | "memory_regions_changed" | "memory_op"
        ) {
            return None;
        }
        let mut ev: Self = serde_json::from_value(v.clone()).ok()?;
        if kind == "memory_op" {
            ev.op = serde_json::from_value(v.clone()).ok();
        }
        Some(ev)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// Transport failure: the surface is unreachable.
    Offline(String),
    /// `404`: the route or target is unknown (an older control without the memory API).
    NotFound(String),
    /// `409`: `running`, `exited`, `detached`, `epoch_mismatch`, or `no_regs`.
    Conflict {
        reason: String,
        current_epoch: Option<u64>,
    },
    /// `400` and other errors with a body.
    Bad {
        error: String,
        detail: Option<String>,
    },
    Parse(String),
}

impl ApiError {
    pub fn message(&self) -> String {
        match self {
            Self::Offline(e) => format!("surface offline: {e}"),
            Self::NotFound(e) => format!("not found: {e}"),
            Self::Conflict { reason, .. } => format!("target {reason}"),
            Self::Bad { error, detail } => match detail {
                Some(d) => format!("{error}: {d}"),
                None => error.clone(),
            },
            Self::Parse(e) => format!("bad response: {e}"),
        }
    }
}

/// Minimal HTTP transport for the memory routes; `path` includes the query string.
pub trait MemoryApi: Send + Sync + 'static {
    fn get(&self, path: &str) -> Result<(u16, String), String>;
    fn post(&self, path: &str, body: &Value) -> Result<(u16, String), String>;
    fn delete(&self, path: &str) -> Result<(u16, String), String>;
}

/// Production transport against the configured control surface.
pub struct UreqApi;

impl MemoryApi for UreqApi {
    fn get(&self, path: &str) -> Result<(u16, String), String> {
        let _held = crate::endpoints::hold();
        let req = ureq::get(&crate::endpoints::surface(path)).timeout(Duration::from_millis(2000));
        finish(req.call())
    }

    fn post(&self, path: &str, body: &Value) -> Result<(u16, String), String> {
        let _held = crate::endpoints::hold();
        let req = ureq::post(&crate::endpoints::surface(path)).timeout(Duration::from_millis(2000));
        finish(crate::human_key::send_json(req, body))
    }

    fn delete(&self, path: &str) -> Result<(u16, String), String> {
        // Retiring a constraint is human-only (#778).
        let _held = crate::endpoints::hold();
        let req =
            ureq::delete(&crate::endpoints::surface(path)).timeout(Duration::from_millis(2000));
        finish(crate::human_key::call(req))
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

fn parse_reply<T: serde::de::DeserializeOwned>(
    reply: Result<(u16, String), String>,
) -> Result<T, ApiError> {
    let (status, body) = reply.map_err(ApiError::Offline)?;
    if status == 200 {
        return serde_json::from_str(&body).map_err(|e| ApiError::Parse(e.to_string()));
    }
    let err: ErrorDto = serde_json::from_str(&body).unwrap_or_default();
    Err(match status {
        404 => ApiError::NotFound(err.error.unwrap_or_else(|| "not_found".into())),
        409 => ApiError::Conflict {
            reason: err.reason.unwrap_or_else(|| "conflict".into()),
            current_epoch: err.current_epoch,
        },
        _ => ApiError::Bad {
            error: err
                .error
                .or(err.reason)
                .unwrap_or_else(|| format!("http {status}")),
            detail: err.detail,
        },
    })
}

pub fn fetch_targets(api: &dyn MemoryApi) -> Result<TargetsDto, ApiError> {
    parse_reply(api.get("/api/memory/targets"))
}

pub fn fetch_maps(
    api: &dyn MemoryApi,
    target: &str,
    cursor: Option<&str>,
    since_hash: Option<&str>,
) -> Result<MapsDto, ApiError> {
    let mut path = format!("/api/memory/maps?target={target}&limit={MAPS_PAGE_LIMIT}");
    if let Some(c) = cursor {
        path.push_str(&format!("&cursor={c}"));
    }
    if let Some(h) = since_hash.filter(|h| !h.is_empty()) {
        path.push_str(&format!("&since_hash={h}"));
    }
    parse_reply(api.get(&path))
}

/// Follows `next_cursor` (bounded) and returns the whole region list, or `unchanged`.
pub fn fetch_all_maps(
    api: &dyn MemoryApi,
    target: &str,
    since_hash: Option<&str>,
) -> Result<MapsDto, ApiError> {
    let mut first = fetch_maps(api, target, None, since_hash)?;
    if first.unchanged {
        return Ok(first);
    }
    let mut pages = 1;
    while let Some(cursor) = first.next_cursor.take() {
        if pages >= MAPS_MAX_PAGES {
            break;
        }
        let next = fetch_maps(api, target, Some(&cursor), None)?;
        first.regions.extend(next.regions);
        first.next_cursor = next.next_cursor;
        pages += 1;
    }
    Ok(first)
}

pub fn fetch_regs(api: &dyn MemoryApi, target: &str) -> Result<RegsDto, ApiError> {
    parse_reply(api.get(&format!("/api/memory/regs?target={target}")))
}

pub fn read(
    api: &dyn MemoryApi,
    target: &str,
    addr: u64,
    len: u64,
    epoch: Option<u64>,
    live: bool,
) -> Result<ReadDto, ApiError> {
    let mut path = format!("/api/memory/read?target={target}&addr=0x{addr:x}&len={len}");
    if let Some(e) = epoch {
        path.push_str(&format!("&epoch={e}"));
    }
    if live {
        path.push_str("&live=1");
    }
    parse_reply(api.get(&path))
}

pub fn read_batch(
    api: &dyn MemoryApi,
    target: &str,
    ranges: &[(u64, u64)],
    epoch: Option<u64>,
    live: bool,
) -> Result<ReadBatchDto, ApiError> {
    let ranges: Vec<Value> = ranges
        .iter()
        .map(|(a, l)| json!({ "addr": format!("0x{a:x}"), "len": l }))
        .collect();
    let mut body = json!({ "target": target, "ranges": ranges, "live": live });
    if let Some(e) = epoch {
        body["epoch"] = json!(e);
    }
    parse_reply(api.post("/api/memory/read_batch", &body))
}

pub fn eval(
    api: &dyn MemoryApi,
    target: &str,
    expr: &str,
    epoch: Option<u64>,
) -> Result<EvalDto, ApiError> {
    let mut body = json!({ "target": target, "expr": expr });
    if let Some(e) = epoch {
        body["epoch"] = json!(e);
    }
    parse_reply(api.post("/api/memory/eval", &body))
}

/// One page of agent memory ops after `since_seq` (ascending), with bytes.
pub fn fetch_ops(
    api: &dyn MemoryApi,
    target: &str,
    since_seq: Option<u64>,
) -> Result<OpsDto, ApiError> {
    let mut path =
        format!("/api/memory/ops?target={target}&include_bytes=1&limit={OPS_PAGE_LIMIT}");
    if let Some(s) = since_seq {
        path.push_str(&format!("&since_seq={s}"));
    }
    parse_reply(api.get(&path))
}

/// Follows `next_seq` (bounded) from `since_seq`.
pub fn fetch_all_ops(
    api: &dyn MemoryApi,
    target: &str,
    since_seq: Option<u64>,
) -> Result<OpsDto, ApiError> {
    let mut first = fetch_ops(api, target, since_seq)?;
    let mut pages = 1;
    while let Some(next) = first.next_seq.take() {
        if pages >= OPS_MAX_PAGES {
            break;
        }
        let page = fetch_ops(api, target, Some(next))?;
        first.ops.extend(page.ops);
        first.next_seq = page.next_seq;
        pages += 1;
    }
    Ok(first)
}

/// Reply of `POST /api/constraints` and `DELETE /api/constraints/:id`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ConstraintsReplyDto {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub constraints: Vec<ConstraintItemDto>,
}

pub fn post_constraint(api: &dyn MemoryApi, body: &Value) -> Result<ConstraintsReplyDto, ApiError> {
    parse_reply(api.post("/api/constraints", body))
}

pub fn delete_constraint(api: &dyn MemoryApi, id: &str) -> Result<ConstraintsReplyDto, ApiError> {
    let path = format!(
        "/api/constraints/{}",
        crate::review::feed::percent_encode(id)
    );
    parse_reply(api.delete(&path))
}

pub fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        return Err("odd hex length".into());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    fn fixture_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/memory")
    }

    pub(crate) fn fixture(name: &str) -> String {
        std::fs::read_to_string(fixture_dir().join(name))
            .unwrap_or_else(|e| panic!("fixture {name}: {e}"))
    }

    /// Scripted transport: each call pops the next canned reply for its path prefix.
    #[derive(Default)]
    pub(crate) struct MockApi {
        pub replies: Mutex<Vec<(String, u16, String)>>,
        pub calls: Mutex<Vec<(String, std::thread::ThreadId)>>,
    }

    impl MockApi {
        pub(crate) fn reply(&self, prefix: &str, status: u16, body: &str) {
            self.replies
                .lock()
                .unwrap()
                .push((prefix.into(), status, body.into()));
        }

        fn answer(&self, path: &str) -> Result<(u16, String), String> {
            self.calls
                .lock()
                .unwrap()
                .push((path.into(), std::thread::current().id()));
            let mut replies = self.replies.lock().unwrap();
            match replies
                .iter()
                .position(|(p, _, _)| path.starts_with(p.as_str()))
            {
                Some(i) => {
                    let (_, s, b) = replies.remove(i);
                    Ok((s, b))
                }
                None => Err("connection refused".into()),
            }
        }
    }

    impl MemoryApi for MockApi {
        fn get(&self, path: &str) -> Result<(u16, String), String> {
            self.answer(path)
        }

        fn post(&self, path: &str, body: &Value) -> Result<(u16, String), String> {
            self.answer(&format!("{path} {body}"))
        }

        fn delete(&self, path: &str) -> Result<(u16, String), String> {
            self.answer(&format!("DELETE {path}"))
        }
    }

    #[test]
    fn every_shared_memory_fixture_parses_into_its_ui_type() {
        let mut seen = Vec::new();
        for entry in std::fs::read_dir(fixture_dir()).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            if !name.ends_with(".json") {
                continue;
            }
            let raw = fixture(&name);
            let v: Value = serde_json::from_str(&raw).unwrap();
            // M1.3 op-ledger shapes are not memory endpoint envelopes.
            let ledger = matches!(name.as_str(), "ops.json" | "constraint_memory.json");
            if !name.starts_with("ws_") && !ledger {
                assert_eq!(v["schema"], SCHEMA, "{name} schema");
                assert!(v["sandbox_backend"].is_string(), "{name} sandbox_backend");
            }
            let ok = match name.as_str() {
                "targets.json" => serde_json::from_str::<TargetsDto>(&raw).is_ok(),
                "maps.json" | "maps_unchanged.json" => {
                    serde_json::from_str::<MapsDto>(&raw).is_ok()
                }
                "regs.json" => serde_json::from_str::<RegsDto>(&raw).is_ok(),
                "read.json" | "read_masked_bp.json" | "read_holes.json" | "read_live_torn.json" => {
                    serde_json::from_str::<ReadDto>(&raw).is_ok()
                }
                "read_batch.json" => serde_json::from_str::<ReadBatchDto>(&raw).is_ok(),
                "eval.json" => serde_json::from_str::<EvalDto>(&raw).is_ok(),
                "ws_memory_epoch.json" | "ws_memory_regions_changed.json" | "ws_memory_op.json" => {
                    MemoryWsEvent::parse(&v).is_some()
                }
                "ops.json" => v["ops"].is_array(),
                "constraint_memory.json" => v["memory"]["target_id"].is_string(),
                n if n.contains("_409") || n.contains("_404") || n.contains("_400") => {
                    serde_json::from_str::<ErrorDto>(&raw).is_ok()
                }
                other => panic!("unclassified memory fixture {other}: add a UI parse case"),
            };
            assert!(ok, "{name} failed to parse into its UI type");
            seen.push(name);
        }
        assert!(
            seen.len() >= 17,
            "expected the full M1.1+M1.2 fixture set, got {seen:?}"
        );
    }

    #[test]
    fn typed_calls_map_fixture_bodies_and_errors() {
        let api = MockApi::default();
        api.reply("/api/memory/targets", 200, &fixture("targets.json"));
        api.reply("/api/memory/read?", 200, &fixture("read_masked_bp.json"));
        api.reply("/api/memory/read?", 409, &fixture("read_running_409.json"));
        api.reply(
            "/api/memory/read?",
            409,
            &fixture("read_epoch_mismatch_409.json"),
        );
        api.reply("/api/memory/read_batch", 200, &fixture("read_batch.json"));
        api.reply("/api/memory/eval", 200, &fixture("eval.json"));
        api.reply("/api/memory/eval", 400, &fixture("eval_error_400.json"));
        api.reply(
            "/api/memory/regs",
            404,
            &fixture("error_unknown_target_404.json"),
        );

        let targets = fetch_targets(&api).unwrap();
        assert_eq!(targets.targets.len(), 2);
        assert!(targets.targets[0].is_stopped() && targets.targets[1].is_gone());

        let r = read(&api, "pid:40", 0x401190, 16, Some(0), false).unwrap();
        assert_eq!(r.chunk.masked_breakpoints[0].original, 0x55);
        assert_eq!(
            r.chunk.bytes().unwrap()[6],
            0x55,
            "masked byte is the original"
        );

        assert_eq!(
            read(&api, "pid:40", 0x401180, 8, None, false).unwrap_err(),
            ApiError::Conflict {
                reason: "running".into(),
                current_epoch: Some(1)
            }
        );
        assert_eq!(
            read(&api, "pid:40", 0x401180, 8, Some(3), false).unwrap_err(),
            ApiError::Conflict {
                reason: "epoch_mismatch".into(),
                current_epoch: Some(0)
            }
        );
        let batch = read_batch(&api, "pid:40", &[(0x401194, 4)], Some(0), false).unwrap();
        assert_eq!(batch.results[2].holes[0].reason, "eperm");
        assert_eq!(
            eval(&api, "pid:40", "$rip", None).unwrap().result.kind,
            "deref_u32"
        );
        match eval(&api, "pid:40", "*0", None).unwrap_err() {
            ApiError::Bad { error, detail } => {
                assert_eq!(error, "eval_failed");
                assert!(detail.unwrap().contains("eperm"));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            fetch_regs(&api, "pid:99").unwrap_err(),
            ApiError::NotFound(_)
        ));
        assert!(matches!(
            fetch_targets(&api).unwrap_err(),
            ApiError::Offline(_)
        ));
        let calls = api.calls.lock().unwrap();
        assert!(calls[1].0.contains("addr=0x401190&len=16&epoch=0"));
        assert!(calls[4].0.contains("\"epoch\":0"));
    }

    #[test]
    fn ops_pages_follow_next_seq_and_constraint_calls_hit_their_routes() {
        let api = MockApi::default();
        let mut first: Value = serde_json::from_str(&fixture("ops.json")).unwrap();
        first["ops"] = json!([first["ops"][0].clone()]);
        first["next_seq"] = json!(1);
        api.reply("/api/memory/ops?", 200, &first.to_string());
        api.reply("/api/memory/ops?", 200, &fixture("ops.json"));
        let all = fetch_all_ops(&api, "pid:40", Some(0)).unwrap();
        assert_eq!(all.ops.len(), 3, "both pages concatenated");
        {
            let calls = api.calls.lock().unwrap();
            assert!(calls[0].0.contains("target=pid:40&include_bytes=1"));
            assert!(calls[0].0.ends_with("&since_seq=0"));
            assert!(calls[1].0.ends_with("&since_seq=1"));
        }

        let reply = json!({"ok": true, "id": "contract:protect-header",
            "constraints": [serde_json::from_str::<Value>(&fixture("constraint_memory.json")).unwrap()]});
        api.reply("/api/constraints ", 200, &reply.to_string());
        let out = post_constraint(&api, &json!({"text": "x"})).unwrap();
        assert_eq!(out.constraints[0].memory.as_ref().unwrap().addr, 0x404000);
        api.reply(
            "DELETE /api/constraints/contract%3Aprotect-header",
            200,
            r#"{"constraints":[]}"#,
        );
        assert!(delete_constraint(&api, "contract:protect-header")
            .unwrap()
            .constraints
            .is_empty());
        api.reply(
            "DELETE /api/constraints/",
            404,
            r#"{"error":"no_constraint"}"#,
        );
        assert!(matches!(
            delete_constraint(&api, "contract:gone").unwrap_err(),
            ApiError::NotFound(_)
        ));
    }

    #[test]
    fn ws_memory_op_carries_a_ledger_summary() {
        let v: Value = serde_json::from_str(&fixture("ws_memory_op.json")).unwrap();
        let ev = MemoryWsEvent::parse(&v).unwrap();
        let op = ev.op.unwrap();
        assert_eq!(
            (op.seq, op.op_id.as_str(), op.kind.as_str()),
            (2, "op-0002", "write")
        );
        assert!(op.after_b64.is_none());
        let epoch: Value = serde_json::from_str(&fixture("ws_memory_epoch.json")).unwrap();
        assert!(MemoryWsEvent::parse(&epoch).unwrap().op.is_none());
    }

    #[test]
    fn hex_decoding_rejects_odd_and_non_hex() {
        assert_eq!(decode_hex("00ff7f").unwrap(), vec![0, 255, 127]);
        assert!(decode_hex("abc").is_err());
        assert!(decode_hex("zz").is_err());
    }
}
