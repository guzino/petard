// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Pluggable model provider for host chat turns (H2).
//! Default is stub (offline). `openai` / `xai` / `openrouter` / `gemini` use OpenAI-compatible chat completions.

use crate::review_client::{Constraint, ConstraintSet, Decision, ReviewFeedback};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::env;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_XAI_BASE_URL: &str = "https://api.x.ai/v1";
const DEFAULT_OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta/openai";
const DEFAULT_OPENAI_MODEL: &str = "gpt-4o-mini";
/// Strong default for xAI diagnose + first live proof (P2).
const DEFAULT_XAI_MODEL: &str = "grok-4.7";
const DEFAULT_XAI_FAST_MODEL: &str = "grok-4-fast-non-reasoning";
/// Sent on xAI chat completions unless the selected model is non-reasoning.
const DEFAULT_XAI_REASONING_EFFORT: &str = "high";
const DEFAULT_OPENROUTER_MODEL: &str = "anthropic/claude-opus-4.5";
/// Gemini 4 Neon. Thinking levels are low, medium, high (default), and xhigh.
const DEFAULT_GEMINI_MODEL: &str = "gemini-4-neon";
/// Faster Gemini 4 id for mechanical promote rounds. Same tool-calling path.
const DEFAULT_GEMINI_FAST_MODEL: &str = "gemini-4-hydrogen";
const DEFAULT_GEMINI_REASONING_EFFORT: &str = "high";
const DEFAULT_MAX_ROUNDS: u32 = 8;
/// Whole chat-completions call. grok-4.7 high reasoning can sit past two minutes
/// with no HTTP status; 120s ended those rounds.
const CHAT_COMPLETIONS_TIMEOUT: Duration = Duration::from_secs(600);
/// First try plus two retries when the provider sends no status.
const CHAT_COMPLETION_ATTEMPTS: u32 = 3;
const CHAT_COMPLETION_RETRY_GAP: Duration = Duration::from_millis(250);
/// ~3k tokens at ~4 chars/token; hard ceiling stays inside the 2–4k pack budget.
pub const CONTEXT_PACK_MAX_CHARS: usize = 12_000;

/// Estimated context window for a model id. Unknown ids use 128000.
pub fn context_window_tokens(model: &str) -> u32 {
    let id = model.trim().to_ascii_lowercase();
    if id.contains("gemini") {
        1_000_000
    } else if id.contains("grok-4") {
        256_000
    } else if id.contains("claude") && id.contains("opus") {
        200_000
    } else {
        128_000
    }
}

/// Tokens occupying the window: the last prompt size, else a 4-chars-per-token pack estimate.
pub fn context_used_tokens(prompt_tokens: Option<u32>, pack_chars: u32) -> u32 {
    if let Some(n) = prompt_tokens.filter(|n| *n > 0) {
        return n;
    }
    pack_chars / 4
}
pub const CONTEXT_PACK_RECENT_OPS: usize = 8;
pub const TOOL_RESULT_MAX_CHARS_DIAGNOSE: usize = 4_000;
pub const TOOL_RESULT_MAX_CHARS_MECHANICAL: usize = 1_500;
pub const TOOL_RESULT_MAX_CHARS_WORKSPACE_READ: usize = 32_000;

/// Character cap applied when serializing a tool result into the model prompt.
/// `workspace_read` gets a larger cap so ranged reads of large files are not clipped at 4k.
pub fn tool_result_max_chars(tool_name: &str, mechanical: bool) -> usize {
    if matches!(
        tool_name,
        "workspace_read"
            | "facts_read"
            | "web_fetch"
            | "github_read"
            | "terminal"
            | "terminal_input"
            | "sweep"
    ) {
        TOOL_RESULT_MAX_CHARS_WORKSPACE_READ
    } else if mechanical {
        TOOL_RESULT_MAX_CHARS_MECHANICAL
    } else {
        TOOL_RESULT_MAX_CHARS_DIAGNOSE
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Stub,
    OpenaiCompatible,
    Scripted,
}

const MAX_SCRIPT_DELAY_MS: u64 = 30_000;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenUsage {
    #[serde(default)]
    pub prompt_tokens: u32,
    #[serde(default)]
    pub completion_tokens: u32,
    #[serde(default)]
    pub total_tokens: u32,
    /// Hidden reasoning tokens (`completion_tokens_details.reasoning_tokens` on the wire).
    /// Reasoning models such as grok-4.7 count them in `total_tokens` but not in
    /// `completion_tokens`; absent when the provider does not report them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u32>,
    /// Prompt tokens served from the provider's prompt cache
    /// (`prompt_tokens_details.cached_tokens`; Gemini `cached_content_token_count`). Absent
    /// when the provider does not report it, which is not the same as zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u32>,
}

impl TokenUsage {
    pub fn accumulate(&mut self, other: &TokenUsage) {
        self.prompt_tokens = self.prompt_tokens.saturating_add(other.prompt_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(other.completion_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        self.reasoning_tokens = match (self.reasoning_tokens, other.reasoning_tokens) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
        };
        self.cached_tokens = match (self.cached_tokens, other.cached_tokens) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
        };
    }

    /// Reads an OpenAI-compatible `usage` object, including the nested
    /// `completion_tokens_details.reasoning_tokens`.
    pub fn from_wire(usage: &Value) -> Option<Self> {
        let mut out = serde_json::from_value::<TokenUsage>(usage.clone()).ok()?;
        if out.reasoning_tokens.is_none() {
            out.reasoning_tokens = usage
                .pointer("/completion_tokens_details/reasoning_tokens")
                .or_else(|| usage.get("thoughts_token_count"))
                .and_then(Value::as_u64)
                .map(|n| u32::try_from(n).unwrap_or(u32::MAX));
        }
        if out.cached_tokens.is_none() {
            out.cached_tokens = usage
                .pointer("/prompt_tokens_details/cached_tokens")
                .or_else(|| usage.get("cached_content_token_count"))
                .and_then(Value::as_u64)
                .map(|n| u32::try_from(n).unwrap_or(u32::MAX));
        }
        Some(out)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScriptToolCall {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ScriptStep {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub delay_ms: Option<u64>,
    #[serde(default)]
    pub usage: Option<TokenUsage>,
    #[serde(default)]
    pub tool_calls: Vec<ScriptToolCall>,
    /// A barrier: the round waits for this event before it answers (#983).
    #[serde(default)]
    pub wait_for: Option<crate::script::ScriptBarrier>,
    /// An injected provider fault instead of a normal reply (#983).
    #[serde(default)]
    pub fault: Option<crate::script::ScriptFault>,
}

pub type ScriptQueue = Arc<Mutex<VecDeque<ScriptStep>>>;
pub type ScriptLog = Arc<Mutex<Vec<Vec<ChatMsg>>>>;
pub type ScriptToolsLog = Arc<Mutex<Vec<Vec<String>>>>;

/// Where the in-memory API key came from. Never serialized with the key itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    /// No key. A live provider is not ready.
    None,
    /// Process environment. Used until Settings saves or clears a key.
    Env,
    /// Saved from Settings for this process. Not written to disk.
    Settings,
}

#[derive(Clone)]
pub struct ModelConfig {
    pub kind: ProviderKind,
    /// Status label: stub | openai | xai | openrouter | gemini | scripted
    pub label: String,
    pub api_key: Option<String>,
    pub key_source: KeySource,
    pub base_url: String,
    /// Strong model: diagnose + first live proof.
    pub model: String,
    /// Cheaper/faster model for promote / golden / board tool-loop after live proof.
    pub fast_model: String,
    /// `low`, `medium`, `high`, or `extra-high`. Empty when the provider does not send it.
    /// Gemini maps `extra-high` to `xhigh` on the wire.
    pub reasoning_effort: String,
    /// Optional session context window override in tokens, capped to `context_window_tokens(&model)`.
    pub context_window_tokens: Option<u32>,
    pub max_rounds: u32,
    /// True when scripted test provider mode was explicitly opted in via env.
    pub scripted_opt_in: bool,
    /// Deterministic script queue consumed when `kind == ProviderKind::Scripted`.
    pub script_queue: ScriptQueue,
    /// Recorded model-round inputs when `kind == ProviderKind::Scripted` (test assertions).
    pub script_log: ScriptLog,
    /// Tool names offered in each scripted round (parallel to `script_log`).
    pub script_tools: ScriptToolsLog,
    /// Per-agent queues, barriers, strict mode and the recorded inputs (#983), shared by
    /// every clone.
    pub script_ctl: Arc<crate::script::ScriptControl>,
    /// The agent this config runs for in a script: `None` is the primary turn, a worker's
    /// clone names the worker (#983).
    pub script_agent: Option<String>,
}

impl std::fmt::Debug for ModelConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelConfig")
            .field("kind", &self.kind)
            .field("label", &self.label)
            .field("api_key", &self.api_key.as_ref().map(|_| "redacted"))
            .field("key_source", &self.key_source)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("fast_model", &self.fast_model)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("context_window_tokens", &self.context_window_tokens)
            .field("max_rounds", &self.max_rounds)
            .field("scripted_opt_in", &self.scripted_opt_in)
            .field("script_queue", &self.script_queue)
            .field("script_log", &self.script_log)
            .field("script_tools", &self.script_tools)
            .field("script_agent", &self.script_agent)
            .finish()
    }
}

fn env_flag(name: &str) -> bool {
    env::var(name)
        .ok()
        .map(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

pub fn parse_script_steps(value: &Value) -> Result<Vec<ScriptStep>> {
    if let Some(steps) = value.get("steps") {
        serde_json::from_value(steps.clone()).context("parse script.steps")
    } else if value.is_array() {
        serde_json::from_value(value.clone()).context("parse script array")
    } else {
        Err(anyhow!(
            "script payload must be a JSON array or object with `steps`"
        ))
    }
}

struct ModelInputs<'a> {
    provider: &'a str,
    api_key: Option<&'a str>,
    base_url: Option<&'a str>,
    model: Option<&'a str>,
    fast_model: Option<&'a str>,
    reasoning_effort: Option<&'a str>,
    max_rounds: Option<u32>,
    scripted_opt_in: bool,
}

impl ModelConfig {
    pub fn from_env() -> Self {
        let scripted_opt_in = env_flag("PETARD_SCRIPTED_PROVIDER");
        let provider = env::var("PETARD_MODEL_PROVIDER").unwrap_or_default();
        let api_key = env_api_key(&provider);
        let base_url = env::var("PETARD_MODEL_BASE_URL").ok();
        // PETARD_MODEL preferred; PETARD_MODEL_NAME kept as alias.
        let model = env::var("PETARD_MODEL")
            .ok()
            .or_else(|| env::var("PETARD_MODEL_NAME").ok());
        let fast_model = env::var("PETARD_MODEL_FAST").ok();
        let reasoning_effort = env::var("PETARD_REASONING_EFFORT").ok();
        let max_rounds = env::var("PETARD_MODEL_MAX_ROUNDS")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .filter(|n: &u32| *n > 0);
        let cfg = Self::from_inputs(ModelInputs {
            provider: &provider,
            api_key: api_key.as_deref(),
            base_url: base_url.as_deref(),
            model: model.as_deref(),
            fast_model: fast_model.as_deref(),
            reasoning_effort: reasoning_effort.as_deref(),
            max_rounds,
            scripted_opt_in,
        });
        if cfg.kind == ProviderKind::Scripted || scripted_opt_in {
            if let Ok(path) = env::var("PETARD_SCRIPT_FILE") {
                let path = path.trim();
                if !path.is_empty() {
                    match std::fs::read_to_string(path)
                        .with_context(|| format!("read PETARD_SCRIPT_FILE {path}"))
                        .and_then(|s| {
                            serde_json::from_str::<Value>(&s).context("parse script file")
                        })
                        .and_then(|v| parse_script_steps(&v))
                    {
                        Ok(steps) => {
                            if let Ok(mut q) = cfg.script_queue.lock() {
                                q.extend(steps);
                            }
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, path = %path, "failed to load PETARD_SCRIPT_FILE");
                        }
                    }
                }
            }
        }
        cfg
    }

    fn from_inputs(inputs: ModelInputs<'_>) -> Self {
        let raw = inputs.provider.trim().to_ascii_lowercase();
        let (kind, label) = match raw.as_str() {
            "scripted" => (ProviderKind::Scripted, "scripted".to_string()),
            "" | "stub" | "none" | "off" if inputs.scripted_opt_in => {
                (ProviderKind::Scripted, "scripted".to_string())
            }
            "" | "stub" | "none" | "off" => (ProviderKind::Stub, "stub".to_string()),
            "openai" | "openai_compatible" | "openai-compatible" => {
                (ProviderKind::OpenaiCompatible, "openai".to_string())
            }
            "xai" | "grok" => (ProviderKind::OpenaiCompatible, "xai".to_string()),
            "openrouter" | "or" => (ProviderKind::OpenaiCompatible, "openrouter".to_string()),
            "gemini" | "google" => (ProviderKind::OpenaiCompatible, "gemini".to_string()),
            other => {
                tracing::warn!(provider = %other, "unknown PETARD_MODEL_PROVIDER; using stub");
                (ProviderKind::Stub, "stub".to_string())
            }
        };
        let api_key = inputs
            .api_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let key_source = if api_key.is_some() {
            KeySource::Env
        } else {
            KeySource::None
        };
        let (default_base, default_model, default_fast) = provider_defaults(&label);
        let base_url = inputs
            .base_url
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| default_base.to_string());
        let model = inputs
            .model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| default_model.to_string());
        let fast_model = inputs
            .fast_model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| default_fast.to_string());
        let reasoning_effort = resolve_reasoning_effort(&label, inputs.reasoning_effort);
        Self {
            kind,
            label,
            api_key,
            key_source,
            base_url,
            model,
            fast_model,
            reasoning_effort,
            context_window_tokens: None,
            max_rounds: inputs.max_rounds.unwrap_or(DEFAULT_MAX_ROUNDS),
            scripted_opt_in: inputs.scripted_opt_in || kind == ProviderKind::Scripted,
            script_queue: Arc::new(Mutex::new(VecDeque::new())),
            script_log: Arc::new(Mutex::new(Vec::new())),
            script_tools: Arc::new(Mutex::new(Vec::new())),
            script_ctl: Arc::default(),
            script_agent: None,
        }
    }

    #[cfg(test)]
    pub fn scripted(steps: Vec<ScriptStep>) -> Self {
        Self {
            kind: ProviderKind::Scripted,
            label: "scripted".to_string(),
            api_key: None,
            key_source: KeySource::None,
            base_url: String::new(),
            model: "scripted".to_string(),
            fast_model: "scripted".to_string(),
            reasoning_effort: String::new(),
            context_window_tokens: None,
            max_rounds: DEFAULT_MAX_ROUNDS,
            scripted_opt_in: true,
            script_queue: Arc::new(Mutex::new(VecDeque::from(steps))),
            script_log: Arc::new(Mutex::new(Vec::new())),
            script_tools: Arc::new(Mutex::new(Vec::new())),
            script_ctl: Arc::default(),
            script_agent: None,
        }
    }

    /// This config for worker `agent_id`: it takes that worker's script queue (#983).
    pub fn for_script_agent(&self, agent_id: &str) -> Self {
        let mut c = self.clone();
        c.script_agent = Some(agent_id.to_string());
        c
    }

    #[cfg(test)]
    pub fn script_log_snapshot(&self) -> Vec<Vec<ChatMsg>> {
        self.script_log
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub fn script_tools_snapshot(&self) -> Vec<Vec<String>> {
        self.script_tools
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    /// Maximum context window (tokens) supported by the configured model.
    pub fn max_context_window_tokens(&self) -> u32 {
        context_window_tokens(&self.model)
    }

    /// Active context window limit (tokens), capped to what the configured model supports.
    pub fn effective_context_window_tokens(&self) -> u32 {
        let max = self.max_context_window_tokens();
        self.context_window_tokens
            .filter(|&cw| cw > 0)
            .map_or(max, |cw| cw.min(max))
    }

    /// Public config. Never includes the API key or an `api_key` field.
    pub fn public_json(&self) -> Value {
        json!({
            "ok": true,
            "provider": self.label,
            "model": self.model,
            "fast_model": self.fast_model,
            "reasoning_effort": self.reasoning_effort,
            "context_window_tokens": self.effective_context_window_tokens(),
            "context_window_max_tokens": self.max_context_window_tokens(),
            "base_url": self.base_url,
            "max_rounds": self.max_rounds,
            "provider_ready": self.ready(),
            "key_configured": self.api_key.is_some(),
            "key_source": match self.key_source {
                KeySource::None => "none",
                KeySource::Env => "env",
                KeySource::Settings => "settings",
            },
        })
    }

    /// Config check for Settings. The message and JSON never include the API key,
    /// and this does not call the provider.
    pub fn test_report(&self) -> Value {
        let mut view = self.public_json();
        let (ok, message) = match (self.kind, self.api_key.is_some()) {
            (ProviderKind::Stub, _) => (true, "Stub provider does not call a live model."),
            (ProviderKind::Scripted, _) => (true, "Scripted provider is ready."),
            (ProviderKind::OpenaiCompatible, true) => (true, "Key is set."),
            (ProviderKind::OpenaiCompatible, false) => (false, "No API key is set."),
        };
        view["ok"] = json!(ok);
        view["message"] = json!(message);
        view
    }

    /// Apply non-secret fields. Omitted fields stay, except reasoning effort, which
    /// resets when the provider changes. `null` on base URL, either model id, or
    /// reasoning effort resets that field to the provider default. A secret field
    /// is rejected and the config is left unchanged.
    pub fn apply_public(&mut self, body: &Value) -> Result<(), String> {
        let obj = body.as_object().ok_or("JSON object required")?;
        if obj.contains_key("api_key") || obj.contains_key("key") || obj.contains_key("token") {
            return Err("secrets are not accepted on this route".into());
        }
        let mut kind = self.kind;
        let mut label = self.label.clone();
        if let Some(raw) = obj.get("provider") {
            let raw = raw.as_str().ok_or("provider must be a string")?;
            let (next_kind, next_label) = parse_provider_strict(raw)?;
            // The scripted test provider is enabled only by the environment at startup
            // (#983): this route never turns it on, and switching away never turns it off.
            if next_kind == ProviderKind::Scripted && !self.scripted_opt_in {
                return Err(
                    "the scripted provider is enabled only by PETARD_SCRIPTED_PROVIDER (or PETARD_MODEL_PROVIDER=scripted) at startup".into(),
                );
            }
            kind = next_kind;
            label = next_label;
        }
        let (default_base, default_model, default_fast) = provider_defaults(&label);
        let base_url = match obj.get("base_url") {
            None => self.base_url.clone(),
            Some(Value::Null) => default_base.to_string(),
            Some(Value::String(s)) => parse_base_url(s)?,
            Some(_) => return Err("base_url must be a string".into()),
        };
        let model = match obj.get("model") {
            None => self.model.clone(),
            Some(Value::Null) => default_model.to_string(),
            Some(Value::String(s)) => parse_model_id(s, "model")?,
            Some(_) => return Err("model must be a string".into()),
        };
        let fast_model = match obj.get("fast_model") {
            None => self.fast_model.clone(),
            Some(Value::Null) => default_fast.to_string(),
            Some(Value::String(s)) => parse_model_id(s, "fast_model")?,
            Some(_) => return Err("fast_model must be a string".into()),
        };
        let reasoning_effort = match obj.get("reasoning_effort") {
            None if label != self.label => default_reasoning_effort(&label),
            None => self.reasoning_effort.clone(),
            Some(Value::Null) => default_reasoning_effort(&label),
            Some(Value::String(s)) => parse_reasoning_effort(s)?,
            Some(_) => return Err("reasoning_effort must be a string".into()),
        };
        let max_cw = context_window_tokens(&model);
        let context_window_tokens = match obj.get("context_window_tokens") {
            None => self.context_window_tokens.map(|cw| cw.min(max_cw)),
            Some(Value::Null) => None,
            Some(v) => check_context_window_tokens(v)?.map(|cw| cw.min(max_cw)),
        };
        let max_rounds = match obj.get("max_rounds") {
            None => self.max_rounds,
            Some(Value::Number(n)) => {
                let n = n.as_u64().ok_or("max_rounds must be a positive integer")?;
                if n == 0 || n > u32::MAX as u64 {
                    return Err("max_rounds must be from 1 to 4294967295".into());
                }
                n as u32
            }
            Some(_) => return Err("max_rounds must be a positive integer".into()),
        };
        if label != self.label {
            // A key belongs to one provider. Switching takes the new provider's own key
            // from the environment, or none (the desktop app re-sends the key it holds);
            // keeping the old one made the new provider look ready with a foreign key.
            self.api_key = env_api_key(&label);
            self.key_source = if self.api_key.is_some() {
                KeySource::Env
            } else {
                KeySource::None
            };
        }
        self.kind = kind;
        self.label = label;
        self.base_url = base_url;
        self.model = model;
        self.fast_model = fast_model;
        self.reasoning_effort = reasoning_effort;
        self.context_window_tokens = context_window_tokens;
        self.max_rounds = max_rounds;
        Ok(())
    }
}

fn provider_defaults(label: &str) -> (&'static str, &'static str, &'static str) {
    match label {
        "xai" => (
            DEFAULT_XAI_BASE_URL,
            DEFAULT_XAI_MODEL,
            DEFAULT_XAI_FAST_MODEL,
        ),
        "openrouter" => (
            DEFAULT_OPENROUTER_BASE_URL,
            DEFAULT_OPENROUTER_MODEL,
            DEFAULT_OPENROUTER_MODEL,
        ),
        "gemini" => (
            DEFAULT_GEMINI_BASE_URL,
            DEFAULT_GEMINI_MODEL,
            DEFAULT_GEMINI_FAST_MODEL,
        ),
        "scripted" => (DEFAULT_OPENAI_BASE_URL, "scripted", "scripted"),
        _ => (
            DEFAULT_OPENAI_BASE_URL,
            DEFAULT_OPENAI_MODEL,
            DEFAULT_OPENAI_MODEL,
        ),
    }
}

fn parse_provider_strict(raw: &str) -> Result<(ProviderKind, String), String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "stub" | "none" | "off" => Ok((ProviderKind::Stub, "stub".into())),
        "scripted" => Ok((ProviderKind::Scripted, "scripted".into())),
        "openai" | "openai_compatible" | "openai-compatible" => {
            Ok((ProviderKind::OpenaiCompatible, "openai".into()))
        }
        "xai" | "grok" => Ok((ProviderKind::OpenaiCompatible, "xai".into())),
        "openrouter" | "or" => Ok((ProviderKind::OpenaiCompatible, "openrouter".into())),
        "gemini" | "google" => Ok((ProviderKind::OpenaiCompatible, "gemini".into())),
        "" => Err("provider is empty".into()),
        other => {
            let shown: String = other.chars().take(40).collect();
            Err(format!("unknown provider: {shown}"))
        }
    }
}

fn parse_base_url(raw: &str) -> Result<String, String> {
    let s = raw.trim().trim_end_matches('/').to_string();
    if s.is_empty() {
        return Err("base_url is empty".into());
    }
    if !(s.starts_with("https://") || s.starts_with("http://")) {
        return Err("base_url must start with http:// or https://".into());
    }
    if s.len() > 300 {
        return Err("base_url is too long".into());
    }
    Ok(s)
}

fn default_reasoning_effort(label: &str) -> String {
    match label {
        "xai" => DEFAULT_XAI_REASONING_EFFORT.to_string(),
        "gemini" => DEFAULT_GEMINI_REASONING_EFFORT.to_string(),
        _ => String::new(),
    }
}

fn nonempty_env(name: &str) -> Option<String> {
    // Through EnvSource: the model keys are sealed out of the process environment (#772).
    crate::env_source::EnvSource::process()
        .var(name)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The environment key for `provider` (see [`api_key_for`]).
fn env_api_key(provider_raw: &str) -> Option<String> {
    api_key_for(provider_raw, nonempty_env)
}

/// The key for `provider` from the environment, never another provider's key.
///
/// `PETARD_MODEL_API_KEY` belongs to the provider named by `PETARD_MODEL_PROVIDER`;
/// otherwise only the provider's own variables count. Borrowing, say, `XAI_API_KEY`
/// for Gemini sent one vendor's secret to another and made a missing key look ready.
fn api_key_for(provider_raw: &str, lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    let raw = normalize_provider(provider_raw);
    let env_provider = lookup("PETARD_MODEL_PROVIDER").map(|p| normalize_provider(&p));
    if env_provider.as_deref() == Some(raw.as_str()) {
        if let Some(key) = lookup("PETARD_MODEL_API_KEY") {
            return Some(key);
        }
    }
    let own: &[&str] = match raw.as_str() {
        "gemini" => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        "xai" => &["XAI_API_KEY"],
        "openai" => &["OPENAI_API_KEY"],
        "openrouter" => &["OPENROUTER_API_KEY"],
        _ => &[],
    };
    own.iter().find_map(|name| lookup(name))
}

/// Canonical provider label for key lookup (`grok` -> `xai`, `google` -> `gemini`, ...).
fn normalize_provider(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "gemini" | "google" => "gemini",
        "xai" | "grok" => "xai",
        "openai" | "openai_compatible" | "openai-compatible" => "openai",
        "openrouter" | "or" => "openrouter",
        other => return other.to_string(),
    }
    .to_string()
}

fn resolve_reasoning_effort(label: &str, raw: Option<&str>) -> String {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return default_reasoning_effort(label);
    };
    match parse_reasoning_effort(raw) {
        Ok(effort) => effort,
        Err(_) => {
            tracing::warn!(
                effort = %raw,
                "unknown PETARD_REASONING_EFFORT; using the provider default"
            );
            default_reasoning_effort(label)
        }
    }
}

fn parse_reasoning_effort(raw: &str) -> Result<String, String> {
    let effort = raw.trim().to_ascii_lowercase();
    match effort.as_str() {
        "low" | "medium" | "high" | "extra-high" => Ok(effort),
        // Gemini's wire name for the same top level. Stored as extra-high so the UI stays one list.
        "xhigh" => Ok("extra-high".into()),
        "" => Err("reasoning_effort is empty".into()),
        _ => Err("reasoning_effort must be low, medium, high, or extra-high".into()),
    }
}

pub(crate) fn check_model_id(raw: &str) -> Result<String, String> {
    parse_model_id(raw, "model")
}

pub(crate) fn check_reasoning_effort(raw: &str) -> Result<String, String> {
    parse_reasoning_effort(raw)
}

pub(crate) fn check_context_window_tokens(raw: &Value) -> Result<Option<u32>, String> {
    match raw {
        Value::Null => Ok(None),
        Value::Number(n) => {
            let v = n
                .as_u64()
                .ok_or_else(|| "context_window_tokens must be a positive integer".to_string())?;
            let cw = u32::try_from(v)
                .ok()
                .filter(|&cw| cw > 0)
                .ok_or_else(|| "context_window_tokens must be a positive integer".to_string())?;
            Ok(Some(cw))
        }
        _ => Err("context_window_tokens must be a positive integer".into()),
    }
}

fn parse_model_id(raw: &str, field: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(format!("{field} is empty"));
    }
    if s.chars().count() > 200 {
        return Err(format!("{field} is too long"));
    }
    if s.chars().any(char::is_control) {
        return Err(format!("{field} has unsupported characters"));
    }
    Ok(s.to_string())
}

/// Set or clear the in-memory API key. The key is removed from `body` before this returns.
pub fn apply_key_body(model: &mut ModelConfig, body: &mut Value) -> (u16, Value) {
    if !body.is_object() {
        return (400, json!({ "ok": false, "error": "JSON object required" }));
    }
    let clear = body.get("clear").and_then(Value::as_bool).unwrap_or(false);
    let has_key = body.get("api_key").is_some();
    if clear && has_key {
        wipe_api_key(body);
        return (
            400,
            json!({ "ok": false, "error": "send either api_key or clear" }),
        );
    }
    if clear {
        model.api_key = None;
        model.key_source = KeySource::None;
        return (200, model.public_json());
    }
    let key = match body.get("api_key") {
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            wipe_api_key(body);
            return (
                400,
                json!({ "ok": false, "error": "api_key must be a string" }),
            );
        }
        None => {
            return (
                400,
                json!({ "ok": false, "error": "api_key or clear is required" }),
            );
        }
    };
    wipe_api_key(body);
    let key = key.trim();
    if key.is_empty() {
        return (
            400,
            json!({ "ok": false, "error": "api_key is empty; use clear to remove it" }),
        );
    }
    if key.len() > 512 || key.chars().any(char::is_control) {
        return (400, json!({ "ok": false, "error": "api_key is not valid" }));
    }
    model.api_key = Some(key.to_string());
    model.key_source = KeySource::Settings;
    (200, model.public_json())
}

fn wipe_api_key(body: &mut Value) {
    if let Some(obj) = body.as_object_mut() {
        if let Some(Value::String(s)) = obj.get_mut("api_key") {
            let mut taken = std::mem::take(s);
            taken.clear();
            taken.shrink_to_fit();
        }
        obj.remove("api_key");
    }
}

impl ModelConfig {
    /// Live chat completions path is usable (provider selected + key present, or scripted).
    pub fn ready(&self) -> bool {
        match self.kind {
            ProviderKind::Stub => false,
            ProviderKind::OpenaiCompatible => self.api_key.is_some(),
            ProviderKind::Scripted => true,
        }
    }

    pub fn wants_live(&self) -> bool {
        matches!(
            self.kind,
            ProviderKind::OpenaiCompatible | ProviderKind::Scripted
        )
    }

    /// Whether `/test/script` answers: set only from the environment at startup (#983).
    pub fn scripted_enabled(&self) -> bool {
        self.scripted_opt_in
    }

    pub fn pending_script_steps(&self) -> usize {
        self.script_queue.lock().map(|q| q.len()).unwrap_or(0)
    }

    /// Clone config with the fast model selected (mechanical promote/golden/project).
    pub fn with_mechanical_model(&self) -> Self {
        let mut c = self.clone();
        if !self.fast_model.is_empty() {
            c.model = self.fast_model.clone();
        }
        c
    }

    pub fn uses_distinct_fast_model(&self) -> bool {
        !self.fast_model.is_empty() && self.fast_model != self.model
    }

    /// Whether this config targets Gemini's OpenAI-compatible chat completions endpoint.
    /// Whether the configured model takes images. `PETARD_MODEL_VISION=1|0` overrides the
    /// guess from the model id; the stub never does, the scripted test provider always does.
    pub fn supports_vision(&self) -> bool {
        if let Ok(v) = std::env::var("PETARD_MODEL_VISION") {
            match v.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "on" | "yes" => return true,
                "0" | "false" | "off" | "no" => return false,
                _ => {}
            }
        }
        match self.kind {
            ProviderKind::Stub => false,
            ProviderKind::Scripted => true,
            ProviderKind::OpenaiCompatible => model_has_vision(&self.model),
        }
    }

    pub fn uses_gemini_thinking_config(&self) -> bool {
        self.label == "gemini"
            || self
                .base_url
                .to_ascii_lowercase()
                .contains("generativelanguage.googleapis.com")
    }

    /// Gemini `extra_body.google.thinking_config` payload requesting thought summaries.
    ///
    /// On Gemini's OpenAI-compatible endpoint, top-level `reasoning_effort` enables internal
    /// thinking without returning thought summaries (`include_thoughts` defaults to `false`),
    /// and Google's API rejects sending both `reasoning_effort` and `thinking_config` together.
    /// Gemini 2.5 uses `thinking_budget`; Gemini 3/4 use `thinking_level`.
    pub fn gemini_thinking_config(&self) -> Option<Value> {
        if !self.uses_gemini_thinking_config() {
            return None;
        }
        let lower = self.model.trim().to_ascii_lowercase();
        let bare = lower.rsplit('/').next().unwrap_or(&lower);
        if bare.starts_with("gemini-1.") || bare.starts_with("gemini-2.0") {
            return None;
        }
        let effort = self.reasoning_effort_for_request();
        let mut tc = serde_json::Map::new();
        tc.insert("include_thoughts".into(), json!(true));
        if bare.starts_with("gemini-2.5") {
            if let Some(level) = effort.as_deref() {
                let budget: u32 = match level {
                    "low" => 1024,
                    "medium" => 8192,
                    _ => 24576,
                };
                tc.insert("thinking_budget".into(), json!(budget));
            }
        } else if let Some(level) = effort.as_deref() {
            let wire_level = if bare.starts_with("gemini-3") && level == "xhigh" {
                "high"
            } else {
                level
            };
            tc.insert("thinking_level".into(), json!(wire_level));
        }
        Some(json!({
            "google": {
                "thinking_config": Value::Object(tc),
            }
        }))
    }

    /// Reasoning effort for the model this config will call.
    /// xAI omits it for a non-reasoning model and whenever this call uses the fast model.
    /// Gemini omits it for legacy 1.x/2.0 models and maps `extra-high` to `xhigh` (sent via
    /// `extra_body.google.thinking_config` with `include_thoughts: true`).
    pub fn reasoning_effort_for_request(&self) -> Option<String> {
        match self.label.as_str() {
            "xai" => {
                if self.omits_reasoning_effort() {
                    return None;
                }
                let effort = if self.reasoning_effort.is_empty() {
                    DEFAULT_XAI_REASONING_EFFORT
                } else {
                    self.reasoning_effort.as_str()
                };
                Some(effort.to_string())
            }
            "gemini" => {
                let lower = self.model.trim().to_ascii_lowercase();
                let bare = lower.rsplit('/').next().unwrap_or(&lower);
                if bare.starts_with("gemini-1.") || bare.starts_with("gemini-2.0") {
                    return None;
                }
                let effort = if self.reasoning_effort.is_empty() {
                    DEFAULT_GEMINI_REASONING_EFFORT
                } else {
                    self.reasoning_effort.as_str()
                };
                let wire = if effort == "extra-high" {
                    "xhigh"
                } else {
                    effort
                };
                Some(wire.to_string())
            }
            _ => None,
        }
    }

    /// Fast and non-reasoning models reject `reasoning_effort` (xAI 400 invalid-argument).
    fn omits_reasoning_effort(&self) -> bool {
        let model = self.model.trim();
        if model.contains("non-reasoning") {
            return true;
        }
        let fast = self.fast_model.trim();
        !fast.is_empty() && model == fast
    }
}

/// An image sent to a vision model with a user message (issue #173).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImagePart {
    pub media_type: String,
    pub data_base64: String,
}

impl ImagePart {
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.data_base64)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMsg {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Images for a user message. Not part of the plain serde form: [`wire_messages`] turns
    /// a message with images into OpenAI content parts.
    #[serde(skip)]
    pub images: Vec<ImagePart>,
}

impl ChatMsg {
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: Some(text.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            images: Vec::new(),
        }
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: Some(text.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            images: Vec::new(),
        }
    }

    pub fn assistant_text(text: impl Into<String>) -> Self {
        Self {
            role: "assistant".into(),
            content: Some(text.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            images: Vec::new(),
        }
    }

    /// A user message with images attached (sent as content parts to vision models).
    pub fn user_with_images(text: impl Into<String>, images: Vec<ImagePart>) -> Self {
        let mut m = Self::user(text);
        m.images = images;
        m
    }

    pub fn tool_result(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".into(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: Some(call_id.into()),
            name: None,
            images: Vec::new(),
        }
    }
}

/// Convert MCP `tools/list` entries into OpenAI `tools` array items.
pub fn mcp_tools_to_openai(tools: &Value) -> Vec<Value> {
    let arr = tools
        .get("tools")
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default();
    arr.into_iter()
        .filter_map(|t| {
            let name = t.get("name")?.as_str()?.to_string();
            let description = t
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("")
                .to_string();
            let parameters = t
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            Some(json!({
                "type": "function",
                "function": {
                    "name": name,
                    "description": description,
                    "parameters": parameters,
                }
            }))
        })
        .collect()
}

#[derive(Debug)]
pub struct CompletionOutcome {
    pub message: ChatMsg,
    pub finish_reason: String,
    pub reasoning: Option<String>,
    pub usage: Option<TokenUsage>,
}

/// Extract leading `<thought>...</thought>` blocks emitted by Gemini's OpenAI-compatible
/// endpoint when `include_thoughts: true` is requested.
///
/// Only matched leading blocks are extracted so literal `<thought>` mentions in prose or
/// code blocks (or unclosed truncated tags) are left untouched.
fn split_leading_thought_tags(raw: &str) -> (Option<String>, Option<String>) {
    let mut thoughts = Vec::new();
    let mut rest = raw;
    loop {
        let trimmed = rest.trim_start();
        let Some(after_open) = trimmed.strip_prefix("<thought>") else {
            break;
        };
        let Some(close_idx) = after_open.find("</thought>") else {
            break;
        };
        let thought = after_open[..close_idx].trim();
        if !thought.is_empty() {
            thoughts.push(thought.to_string());
        }
        rest = &after_open[close_idx + "</thought>".len()..];
    }
    if thoughts.is_empty() && rest.len() == raw.len() {
        return (Some(raw.to_string()), None);
    }
    let remaining = rest.trim_start_matches(['\r', '\n']);
    let content = if remaining.trim().is_empty() {
        None
    } else {
        Some(remaining.to_string())
    };
    let reasoning = (!thoughts.is_empty()).then(|| thoughts.join("\n\n"));
    (content, reasoning)
}

fn extract_content_and_thoughts(message: &Value) -> (Option<String>, Option<String>) {
    match message.get("content") {
        Some(Value::String(s)) => split_leading_thought_tags(s),
        Some(Value::Array(parts)) => {
            let mut text_parts = Vec::new();
            let mut thoughts = Vec::new();
            for part in parts {
                let is_thought = part.get("thought").and_then(Value::as_bool) == Some(true)
                    || matches!(
                        part.get("type").and_then(Value::as_str),
                        Some("thought" | "reasoning")
                    );
                let text = part
                    .get("text")
                    .or_else(|| part.get("thinking"))
                    .and_then(Value::as_str);
                if let Some(t) = text {
                    if is_thought {
                        let trimmed = t.trim();
                        if !trimmed.is_empty() {
                            thoughts.push(trimmed.to_string());
                        }
                    } else if !t.is_empty() {
                        text_parts.push(t.to_string());
                    }
                }
            }
            let content = (!text_parts.is_empty()).then(|| text_parts.join(""));
            let reasoning = (!thoughts.is_empty()).then(|| thoughts.join("\n\n"));
            (content, reasoning)
        }
        _ => (None, None),
    }
}

fn combine_reasoning(primary: Option<String>, secondary: Option<String>) -> Option<String> {
    match (primary, secondary) {
        (Some(a), Some(b)) => {
            if a.trim() == b.trim() {
                Some(a)
            } else {
                Some(format!("{a}\n\n{b}"))
            }
        }
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

pub fn parse_completion_response(parsed: &Value) -> Result<CompletionOutcome> {
    let choice = parsed
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .ok_or_else(|| anyhow!("completions response missing choices"))?;
    let message = choice
        .get("message")
        .cloned()
        .ok_or_else(|| anyhow!("completions choice missing message"))?;
    let finish_reason = choice
        .get("finish_reason")
        .and_then(|v| v.as_str())
        .unwrap_or("stop")
        .to_string();

    let role = message
        .get("role")
        .and_then(|r| r.as_str())
        .unwrap_or("assistant")
        .to_string();
    let (content, content_thoughts) = extract_content_and_thoughts(&message);
    let explicit_reasoning = message
        .get("reasoning_content")
        .or_else(|| message.get("reasoning"))
        .or_else(|| message.pointer("/extra_content/google/thought"))
        .and_then(|r| r.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let reasoning = combine_reasoning(explicit_reasoning, content_thoughts);
    let tool_calls = message.get("tool_calls").cloned().filter(|v| !v.is_null());
    let usage = parsed.get("usage").and_then(TokenUsage::from_wire);

    Ok(CompletionOutcome {
        message: ChatMsg {
            role,
            content,
            tool_calls,
            tool_call_id: None,
            name: None,
            images: Vec::new(),
        },
        finish_reason,
        reasoning,
        usage,
    })
}

/// Chat completions request body. `tools` and `tool_choice` are left out when there are
/// no tools: OpenAI-compatible APIs reject `tool_choice` without `tools`.
/// Known image-capable model families (OpenAI, Anthropic via OpenRouter, Gemini, Grok 4,
/// open VL models). Unknown models are treated as text-only.
pub fn model_has_vision(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    [
        "gpt-4o", "gpt-4.1", "gpt-4.5", "gpt-5", "o3", "o4", "claude", "gemini", "grok-4",
        "vision", "-vl", "llava", "pixtral", "llama-4",
    ]
    .iter()
    .any(|k| m.contains(k))
}

/// Messages as sent to an OpenAI-compatible endpoint. A message with images becomes
/// `content: [{ "type": "text", ... }, { "type": "image_url", "image_url": { "url": "data:..." } }]`;
/// every other message keeps its plain form.
pub fn wire_messages(messages: &[ChatMsg]) -> Vec<Value> {
    messages
        .iter()
        .map(|m| {
            let mut v = serde_json::to_value(m).unwrap_or_else(|_| json!({ "role": m.role }));
            if !m.images.is_empty() {
                let mut parts = vec![json!({
                    "type": "text",
                    "text": m.content.clone().unwrap_or_default(),
                })];
                parts.extend(m.images.iter().map(
                    |img| json!({ "type": "image_url", "image_url": { "url": img.data_url() } }),
                ));
                v["content"] = Value::Array(parts);
            }
            v
        })
        .collect()
}

pub fn completion_request_body(
    model: &str,
    messages: &[ChatMsg],
    tools: &[Value],
    reasoning_effort: Option<&str>,
) -> Value {
    let mut body = json!({
        "model": model,
        "messages": wire_messages(messages),
    });
    if let Some(effort) = reasoning_effort.filter(|s| !s.is_empty()) {
        body["reasoning_effort"] = json!(effort);
    }
    if !tools.is_empty() {
        body["tools"] = json!(tools);
        body["tool_choice"] = json!("auto");
    }
    body
}

/// Provider-aware chat completions request body.
///
/// For Gemini thinking models this sends `extra_body.google.thinking_config` with
/// `include_thoughts: true` and omits top-level `reasoning_effort` (Google rejects
/// specifying both together). Other providers use top-level `reasoning_effort`.
pub fn completion_request_body_for_config(
    cfg: &ModelConfig,
    messages: &[ChatMsg],
    tools: &[Value],
) -> Value {
    if let Some(extra_body) = cfg.gemini_thinking_config() {
        let mut body = completion_request_body(&cfg.model, messages, tools, None);
        body["extra_body"] = extra_body;
        body
    } else {
        completion_request_body(
            &cfg.model,
            messages,
            tools,
            cfg.reasoning_effort_for_request().as_deref(),
        )
    }
}

pub async fn chat_completions(
    cfg: &ModelConfig,
    messages: &[ChatMsg],
    tools: &[Value],
) -> Result<CompletionOutcome> {
    chat_completions_with_choice(cfg, messages, tools, None).await
}

/// A text-only answer that still sends `tools` (with `tool_choice: "none"`). The tool list is
/// part of the cached prompt prefix, so keeping it lets a one-shot call (chat summarize)
/// reuse the cache the conversation's last turn built.
pub async fn chat_completions_text_only(
    cfg: &ModelConfig,
    messages: &[ChatMsg],
    tools: &[Value],
) -> Result<CompletionOutcome> {
    chat_completions_with_choice(cfg, messages, tools, Some("none")).await
}

async fn chat_completions_with_choice(
    cfg: &ModelConfig,
    messages: &[ChatMsg],
    tools: &[Value],
    tool_choice: Option<&str>,
) -> Result<CompletionOutcome> {
    if cfg.kind == ProviderKind::Scripted {
        // The tools the model may call: none under `tool_choice: "none"`.
        let offered: Vec<String> = if tool_choice == Some("none") {
            Vec::new()
        } else {
            tools
                .iter()
                .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
                .collect()
        };
        if let Ok(mut log) = cfg.script_log.lock() {
            log.push(messages.to_vec());
        }
        if let Ok(mut log) = cfg.script_tools.lock() {
            log.push(offered.clone());
        }
        let agent = cfg
            .script_agent
            .as_deref()
            .unwrap_or(crate::script::PRIMARY);
        cfg.script_ctl.record(agent, messages, offered);
        // A barrier step stays queued until its event comes: a turn stopped or timed out
        // while it waits leaves the step for the next round (#983).
        let next = cfg.script_ctl.take_step(agent, &cfg.script_queue).await?;
        if let Some(ms) = next.as_ref().and_then(|s| s.delay_ms) {
            let capped = ms.min(MAX_SCRIPT_DELAY_MS);
            if capped > 0 {
                tokio::time::sleep(Duration::from_millis(capped)).await;
            }
        }
        if let Some(step) = next.as_ref().filter(|s| s.fault.is_some()) {
            return scripted_fault(step, messages.len()).await;
        }
        return match next {
            Some(step) if !step.tool_calls.is_empty() => {
                let calls = script_calls(&step, messages.len());
                Ok(CompletionOutcome {
                    message: ChatMsg {
                        role: "assistant".into(),
                        content: step.text,
                        tool_calls: Some(Value::Array(calls)),
                        tool_call_id: None,
                        name: None,
                        images: Vec::new(),
                    },
                    finish_reason: "tool_calls".into(),
                    reasoning: step.thinking.filter(|s| !s.trim().is_empty()),
                    usage: step.usage,
                })
            }
            Some(step) => Ok(CompletionOutcome {
                message: ChatMsg::assistant_text(
                    step.text
                        .unwrap_or_else(|| "scripted provider: step complete".into()),
                ),
                finish_reason: "stop".into(),
                reasoning: step.thinking.filter(|s| !s.trim().is_empty()),
                usage: step.usage,
            }),
            None => Ok(CompletionOutcome {
                message: ChatMsg::assistant_text("scripted provider: script complete"),
                finish_reason: "stop".into(),
                reasoning: None,
                usage: None,
            }),
        };
    }

    let key = cfg
        .api_key
        .as_deref()
        .ok_or_else(|| {
            anyhow!(
                "no API key for this provider: set it in Settings, or the provider's own variable (OPENAI_API_KEY / XAI_API_KEY / OPENROUTER_API_KEY / GEMINI_API_KEY, or PETARD_MODEL_API_KEY for PETARD_MODEL_PROVIDER)"
            )
        })?;
    let url = chat_completions_url(&cfg.base_url);
    let mut body = completion_request_body_for_config(cfg, messages, tools);
    if let Some(choice) = tool_choice.filter(|_| !tools.is_empty()) {
        body["tool_choice"] = json!(choice);
    }

    post_chat_completion(
        &url,
        key,
        &body,
        CHAT_COMPLETIONS_TIMEOUT,
        CHAT_COMPLETION_ATTEMPTS,
    )
    .await
}

/// Chat-completions URL for a provider base.
///
/// A base that already ends in `/chat/completions` is used as-is. Gemini's Interactions
/// API (`.../v1beta/interactions`) and the bare `.../v1beta` root are not that path, so
/// those are rewritten to `.../v1beta/openai/chat/completions`.
pub fn chat_completions_url(base: &str) -> String {
    let mut base = base.trim().trim_end_matches('/').to_string();
    if base.ends_with("/chat/completions") {
        return base;
    }
    let lower = base.to_ascii_lowercase();
    if lower.contains("generativelanguage.googleapis.com") {
        if let Some(stripped) = lower.strip_suffix("/interactions") {
            base.truncate(stripped.len());
            base = base.trim_end_matches('/').to_string();
        }
        if !base.to_ascii_lowercase().ends_with("/openai") {
            base.push_str("/openai");
        }
    }
    format!("{base}/chat/completions")
}

/// How long Settings > Test waits for the provider (the UI's own request gives up at 10 s).
const MODEL_TEST_TIMEOUT: Duration = Duration::from_secs(8);

/// The provider's model-list URL, next to its chat-completions URL.
pub fn models_url(base: &str) -> String {
    let url = chat_completions_url(base);
    let root = url.strip_suffix("/chat/completions").unwrap_or(&url);
    format!("{root}/models")
}

impl ModelConfig {
    /// What Settings > Test calls (#168): the model-list URL, key and model id, for a live
    /// provider with a key. `None` when there is nothing to call.
    pub fn live_test_target(&self) -> Option<(String, String, String)> {
        match (self.kind, &self.api_key) {
            (ProviderKind::OpenaiCompatible, Some(key)) => {
                Some((models_url(&self.base_url), key.clone(), self.model.clone()))
            }
            _ => None,
        }
    }
}

/// Settings > Test for a live provider: one authenticated model-list call, so a rejected
/// key, a billing block or an unreachable base URL shows before the next turn (#168).
/// `view` is [`ModelConfig::test_report`]; `ok`, `message` and `http_status` are replaced.
pub async fn live_test_report(mut view: Value, url: &str, key: &str, model: &str) -> Value {
    let (ok, message, status) = probe_models(url, key, model, MODEL_TEST_TIMEOUT).await;
    let mut message = message.replace(key, "[REDACTED]");
    if let Some(shown) = url_without_userinfo(url) {
        message = message.replace(url, &shown);
    }
    view["ok"] = json!(ok);
    view["message"] = json!(message);
    view["http_status"] = json!(status);
    view
}

/// `url` with any `user:password@` removed, or `None` when it has none.
fn url_without_userinfo(url: &str) -> Option<String> {
    let mut parsed = reqwest::Url::parse(url).ok()?;
    if parsed.username().is_empty() && parsed.password().is_none() {
        return None;
    }
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    Some(parsed.to_string())
}

async fn probe_models(
    url: &str,
    key: &str,
    model: &str,
    timeout: Duration,
) -> (bool, String, Option<u16>) {
    let client = match completion_client(timeout) {
        Ok(c) => c,
        Err(e) => return (false, format!("Could not build an HTTP client: {e}"), None),
    };
    let resp = match client.get(url).bearer_auth(key).send().await {
        Ok(r) => r,
        Err(e) if e.is_timeout() => {
            return (
                false,
                format!("No answer from {url} within {} s.", timeout.as_secs()),
                None,
            )
        }
        Err(e) => return (false, format!("Could not reach {url}: {e}"), None),
    };
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if (200..300).contains(&status) {
        // A web page or other JSON at the base URL also answers 2xx: only a model list
        // shows this is the provider's API.
        let Some(ids) = listed_model_ids(&text) else {
            return (
                false,
                format!(
                    "{url} answered (HTTP {status}), but not with a model list. Check the base URL."
                ),
                Some(status),
            );
        };
        let message = if ids.is_empty() {
            "The provider accepted the key.".to_string()
        } else if ids
            .iter()
            .any(|id| id == model || id.ends_with(&format!("/{model}")))
        {
            format!("The provider accepted the key and lists {model}.")
        } else {
            format!("The provider accepted the key, but its model list has no {model}.")
        };
        return (true, message, Some(status));
    }
    let detail = provider_error_detail(&text);
    let why = match status {
        401 | 403 => "The provider rejected the key",
        402 => "The provider refused for billing or credits",
        429 => "The provider is rate limiting or out of quota",
        404 => "No model list at this base URL",
        _ => "The provider answered with an error",
    };
    let message = if detail.is_empty() {
        format!("{why} (HTTP {status}).")
    } else {
        format!("{why} (HTTP {status}): {detail}")
    };
    (false, message, Some(status))
}

/// Model ids from an OpenAI-style `{"data": [{"id": ...}]}` or Gemini-style
/// `{"models": [{"name": ...}]}` list. `None` when the body is not such a list.
fn listed_model_ids(text: &str) -> Option<Vec<String>> {
    let v = serde_json::from_str::<Value>(text).ok()?;
    let lists: Vec<&Vec<Value>> = ["data", "models"]
        .iter()
        .filter_map(|k| v.get(*k).and_then(Value::as_array))
        .collect();
    if lists.is_empty() {
        return None;
    }
    Some(
        lists
            .into_iter()
            .flatten()
            .filter_map(|m| {
                m.get("id")
                    .or_else(|| m.get("name"))
                    .and_then(Value::as_str)
            })
            .map(str::to_string)
            .collect(),
    )
}

/// The provider's own error text: `error.message`, `error`, `message` or `detail`, else the
/// start of the body. One line, at most 300 characters.
fn provider_error_detail(text: &str) -> String {
    let from_json = serde_json::from_str::<Value>(text).ok().and_then(|v| {
        let pick = |v: &Value| v.as_str().map(str::to_string);
        v.get("error")
            .and_then(|e| e.get("message").and_then(pick).or_else(|| pick(e)))
            .or_else(|| v.get("message").and_then(pick))
            .or_else(|| v.get("detail").and_then(pick))
    });
    let raw = from_json.unwrap_or_else(|| text.to_string());
    let line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() > 300 {
        format!("{}...", line.chars().take(300).collect::<String>())
    } else {
        line
    }
}

fn completion_client(timeout: Duration) -> Result<reqwest::Client> {
    let connect = Duration::from_secs(20).min(timeout);
    crate::env_source::http_client_builder()
        .connect_timeout(connect)
        .timeout(timeout)
        .build()
        .context("build HTTP client")
}

/// POST one completion. A call that ends with no HTTP status is tried `attempts` times.
/// The error names the URL and the timeout. It does not include the key or the request body.
/// A scripted step's tool calls as a provider sends them.
fn script_calls(step: &ScriptStep, round_len: usize) -> Vec<Value> {
    step.tool_calls
        .iter()
        .enumerate()
        .map(|(idx, tc)| {
            let id = tc
                .id
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("script_call_{round_len}_{idx}"));
            let args_str = serde_json::to_string(&tc.arguments).unwrap_or_else(|_| "{}".into());
            json!({
                "id": id,
                "type": "function",
                "function": {
                    "name": tc.name,
                    "arguments": args_str,
                }
            })
        })
        .collect()
}

/// A scripted fault (#983), through the same handling a live reply gets.
async fn scripted_fault(step: &ScriptStep, round_len: usize) -> Result<CompletionOutcome> {
    use crate::script::{malform_arguments, step_reply_json, ScriptFault};
    const URL: &str = "scripted://chat/completions";
    let mut calls = script_calls(step, round_len);
    let finish = if calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    match step.fault.clone().unwrap_or(ScriptFault::Truncated) {
        ScriptFault::Http { status, body } => {
            completion_from_http(status, body.as_deref().unwrap_or(""), URL)
        }
        ScriptFault::Timeout { after_ms } => {
            // Every attempt times out, through the live path's retries and message.
            let ms = after_ms.unwrap_or(0).min(MAX_SCRIPT_DELAY_MS);
            retry_without_status(URL, CHAT_COMPLETION_ATTEMPTS, || async move {
                if ms > 0 {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                }
                Err(NoStatus::Retry {
                    timed_out: true,
                    error: anyhow!("operation timed out"),
                })
            })
            .await
        }
        ScriptFault::Truncated => {
            let full = step_reply_json(step, &calls, finish).to_string();
            let mut cut = full.len() / 2;
            while !full.is_char_boundary(cut) {
                cut -= 1;
            }
            completion_from_http(200, &full[..cut], URL)
        }
        ScriptFault::Length => parse_completion_response(&step_reply_json(step, &calls, "length")),
        ScriptFault::MalformedArgs => {
            malform_arguments(&mut calls);
            parse_completion_response(&step_reply_json(step, &calls, finish))
        }
    }
}

/// A completions reply with HTTP `status` and body `text`, as the live path reads it.
fn completion_from_http(status: u16, text: &str, url: &str) -> Result<CompletionOutcome> {
    if !(200..300).contains(&status) {
        let status = reqwest::StatusCode::from_u16(status)
            .map(|s| s.to_string())
            .unwrap_or_else(|_| status.to_string());
        let snippet: String = text.chars().take(400).collect();
        return Err(anyhow!(
            "chat completions HTTP {status} for {url}: {snippet}"
        ));
    }
    let parsed: Value = serde_json::from_str(text).context("parse completions JSON")?;
    parse_completion_response(&parsed)
}

async fn post_chat_completion(
    url: &str,
    key: &str,
    body: &Value,
    timeout: Duration,
    attempts: u32,
) -> Result<CompletionOutcome> {
    let client = completion_client(timeout)?;
    retry_without_status(url, attempts, || async {
        match client
            .post(url)
            .bearer_auth(key)
            .header("Content-Type", "application/json")
            .json(body)
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                // A body that fails after the status is not retried.
                match resp.text().await.context("read completions body") {
                    Ok(text) => Ok((status.as_u16(), text)),
                    Err(e) => Err(NoStatus::Fatal(e)),
                }
            }
            Err(err) => Err(NoStatus::Retry {
                timed_out: err.is_timeout(),
                error: anyhow::Error::new(err),
            }),
        }
    })
    .await
}

/// How one attempt ended without a status to read.
enum NoStatus {
    /// No HTTP status at all (a timeout, a refused connection): tried again.
    Retry {
        timed_out: bool,
        error: anyhow::Error,
    },
    /// A failure that is not retried.
    Fatal(anyhow::Error),
}

/// Runs `send` up to `attempts` times while it ends with no status (a timeout, a refused
/// connection), [`CHAT_COMPLETION_RETRY_GAP`] apart; a status ends it through
/// [`completion_from_http`]. Shared by the live provider and the scripted timeout fault.
async fn retry_without_status<F, Fut>(
    url: &str,
    attempts: u32,
    mut send: F,
) -> Result<CompletionOutcome>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::result::Result<(u16, String), NoStatus>>,
{
    let attempts = attempts.max(1);
    let mut attempt = 1u32;
    loop {
        match send().await {
            Ok((status, text)) => return completion_from_http(status, &text, url),
            Err(NoStatus::Fatal(e)) => return Err(e),
            Err(NoStatus::Retry { .. }) if attempt < attempts => {
                tracing::warn!(
                    attempt,
                    attempts,
                    "chat completions got no status; retrying"
                );
                attempt += 1;
                tokio::time::sleep(CHAT_COMPLETION_RETRY_GAP).await;
            }
            Err(NoStatus::Retry { timed_out, error }) => {
                let why = if timed_out {
                    "timed out"
                } else {
                    "failed before a status"
                };
                return Err(error).context(format!("POST {url} {why} after {attempts} attempts"));
            }
        }
    }
}

pub fn workspace_tool_schemas() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "workspace_list",
                "description": "List files/dirs under the active project workspace. path is relative (use \".\" for root).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "default": "." }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "workspace_read",
                "description": "Read a UTF-8 file under the active project workspace (relative path). For large files, pass optional 1-indexed start_line and max_lines (capped at 400) to read exact slices; returns total_lines, start_line, end_line, and truncated metadata.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "start_line": { "type": "integer", "minimum": 1, "description": "Optional 1-indexed starting line (default 1)" },
                        "max_lines": { "type": "integer", "minimum": 1, "maximum": 400, "description": "Optional max lines to return (capped at 400)" }
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "workspace_write",
                "description": "Write a full UTF-8 file under the active project workspace (relative path). Creates parent dirs. Prefer workspace_patch when editing existing files (especially large files) so you do not overwrite unrelated lines. For wrong live values / traps: call write_memory and verify under the debugger BEFORE promoting.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" },
                        "rationale": { "type": "string", "description": "Optional one-line reason, shown to the human reviewer with the live diff" }
                    },
                    "required": ["path", "content"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "workspace_patch",
                "description": "Replace an exact substring in an existing UTF-8 file under the active project workspace. Prefer this over workspace_write for existing files. Fails if old_string matches 0 times or (when replace_all is false) more than 1 time.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "old_string": { "type": "string", "description": "Exact non-empty substring to find" },
                        "new_string": { "type": "string", "description": "Replacement text (must differ from old_string)" },
                        "replace_all": { "type": "boolean", "default": false, "description": "Replace every occurrence instead of requiring a unique match" },
                        "rationale": { "type": "string", "description": "Optional one-line reason, shown to the human reviewer with the live diff" }
                    },
                    "required": ["path", "old_string", "new_string"]
                }
            }
        }),
    ]
}

pub fn is_workspace_write_tool(name: &str) -> bool {
    matches!(name, "workspace_write" | "workspace_patch")
}

pub fn is_workspace_tool(name: &str) -> bool {
    matches!(
        name,
        "workspace_list" | "workspace_read" | "workspace_write" | "workspace_patch"
    )
}

pub fn is_host_local_tool(name: &str) -> bool {
    is_workspace_tool(name)
        || matches!(
            name,
            "exec_build"
                | "exec_test"
                | "run_binary"
                | "facts_read"
                | "web_fetch"
                | "github_read"
                | "terminal"
                | "terminal_input"
                | "sweep"
                | "update_todos"
                | "ask_user"
        )
}

pub fn facts_read_tool_schema() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "facts_read",
            "description": "Load one project guideline, rule, skill or command from Facts by its id (listed under \"Available on request\" in the Project guidelines (Facts) section, or named in a [Facts - ... available] note). Use it for agent-requested rules and skills that fit the task, and for guidelines left out of the prompt budget. Only enabled items can be read.",
            "parameters": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Facts id, for example rule:cursor:.cursor/rules/solid.mdc" }
                },
                "required": ["id"]
            }
        }
    })
}

pub fn host_local_tool_schemas() -> Vec<Value> {
    let mut tools = workspace_tool_schemas();
    tools.extend(vec![
        json!({
            "type": "function",
            "function": {
                "name": "exec_build",
                "description": "Allowlisted build for the project toolchain (c-gnu: gcc single or multi-TU via sources[]; python3: py_compile; node22: node --check; rust-stable: rustc/cargo; go-stable: go build -gcflags='all=-N -l'). No raw shell.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "source": { "type": "string", "description": "Relative source path (default bugsum.c / main.py / main.js / main.rs / main.go without go.mod)" },
                        "sources": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "c-gnu only: multiple relative .c files to link together (preferred over source when >1 TU)"
                        },
                        "output": { "type": "string", "description": "Relative output binary name for c-gnu/rustc/go-stable" },
                        "package": { "type": "string", "description": "rust-stable with Cargo.toml: cargo -p <package>; go-stable with go.mod: the package to build, . (default) or ./path" },
                        "lib": { "type": "boolean", "description": "rust-stable with Cargo.toml: build only the library (--lib)" },
                        "locked": { "type": "boolean", "description": "cargo --locked" },
                        "release": { "type": "boolean", "description": "cargo --release" },
                        "features": { "type": "array", "items": { "type": "string" }, "description": "cargo --features (max 16)" },
                        "timeout_secs": { "type": "integer", "description": "Override the build timeout (default PETARD_BUILD_TIMEOUT_SECS=600, max 3600)" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "exec_test",
                "description": "Allowlisted verify step, no raw shell. rust-stable: kind=test (cargo test), fmt (cargo fmt --check), clippy (cargo clippy -- -D warnings), check (cargo check); without Cargo.toml a single .rs file runs via rustc --test. python3: kind=test (python3 -m unittest). node22: kind=test (node --test). Returns ok, exit_code, passed/failed/ignored, summary, first_failure. Every run is recorded as a Test in Human Review.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "kind": { "type": "string", "enum": ["test", "fmt", "clippy", "check"], "description": "Default test" },
                        "package": { "type": "string", "description": "cargo -p <package>" },
                        "lib": { "type": "boolean", "description": "--lib (pick at most one of lib, bins, all_targets)" },
                        "bins": { "type": "boolean", "description": "--bins" },
                        "all_targets": { "type": "boolean", "description": "--all-targets" },
                        "filter": { "type": "string", "description": "kind=test: test name filter (python3: unittest name; node22: --test-name-pattern)" },
                        "skip": { "type": "array", "items": { "type": "string" }, "description": "kind=test: libtest --skip names (max 16)" },
                        "nocapture": { "type": "boolean", "description": "kind=test: --nocapture" },
                        "features": { "type": "array", "items": { "type": "string" }, "description": "cargo --features (max 16)" },
                        "no_default_features": { "type": "boolean" },
                        "locked": { "type": "boolean" },
                        "deny_warnings": { "type": "boolean", "description": "kind=clippy: -D warnings (default true)" },
                        "source": { "type": "string", "description": "rust-stable without Cargo.toml: the .rs file (default main.rs)" },
                        "timeout_secs": { "type": "integer", "description": "Override the test timeout (default PETARD_TEST_TIMEOUT_SECS=900, max 3600)" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "run_binary",
                "description": "Run an allowlisted project-relative binary/script, or /usr/local/bin/hello. Captures stdout/stderr.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "args": { "type": "array", "items": { "type": "string" } }
                    },
                    "required": ["path"]
                }
            }
        }),
        facts_read_tool_schema(),
        crate::terminal::tool_schema(),
        crate::terminal_session::input_tool_schema(),
        crate::sweep::tool_schema(),
        crate::todos::schema(),
        crate::ask_user::schema(),
    ]);
    if crate::web_fetch::is_enabled() {
        tools.push(crate::web_fetch::tool_schema());
    }
    if crate::github::is_enabled() {
        tools.push(crate::github::tool_schema());
    }
    tools
}

/// Model system playbook for petard-host chat turns.
///
/// Identity + mission + tool loop live here so the model knows it owns a live
/// ptrace/control session, not a general coding chat or file-only editor.
pub fn system_prompt(
    workspace_path: Option<&str>,
    project_name: Option<&str>,
    toolchain: Option<&str>,
) -> String {
    let mut s = String::from(
        "You are the petard host agent: an agent-native debugger IDE host. \
         You own a live process in the sandbox through ptrace and petard-control (MCP tools). \
         You are not a general coding chatbot and not a file-only editor.\n\
         \n\
         Mission: find and fix bugs by inspecting and changing live state. \
         The human reviews each proposed revision (source diff and evidence) in Human \
         Review and approves or rejects it. Propose it with `project`.\n\
         \n\
         Capabilities:\n\
         - Build, run and test: exec_build, run_binary, exec_test (cargo test, fmt, clippy, check); \
         launch, attach or reset a target\n\
         - Control: set_breakpoint (an address, symbol, symbol+off or file:line; \
         kind=watch_write or watch_rw for data watchpoints), continue, step, step_over, stop. \
         continue waits at most timeout_ms (default 30000, 30 s), then stops the target and \
         returns kind=timeout; pass a larger timeout_ms to wait longer. A timeout with \
         idle=true needs the target driven (input, a signal) before continuing again; with \
         wakes_by_itself=true a timed wait (sleep, timed poll) ends by itself. To drive \
         the target as it resumes, pass continue {trigger: {command, timeout_secs}}: the \
         command (a client request, a stats-socket command) starts in the sandbox right \
         after every thread runs, in the same call, and its exit_code and output come back \
         with stop_reason (running=true and a log_path when the target stopped first). A \
         trigger you start yourself with terminal before continue must tolerate a stopped \
         target (retry for long or forever, no short receive timeout) and run in the \
         background with its output in a file (`client > out.log 2>&1 &`)\n\
         - State: get_regs and set_regs, read_memory and write_memory, force_return (make the \
         current function return now with a chosen value, for example an allocator returning NULL), \
         maps, evaluate, \
         backtrace, lookup_symbol (symbol to address and back, PIE base applied), addr_info \
         (what an address is: section and symbol, heap, which thread's stack, guard page), disassemble \
         (instructions with bytes, symbol+off and source lines), read_output \
         (the launched target's stdout and stderr)\n\
         - Workspace: workspace_list, workspace_read, workspace_write (paths relative to the project root)\n\
         - Web: web_fetch (read public HTTP and HTTPS URLs)\n\
         - GitHub: github_read (read public or private GitHub issues, PRs, comments and repo metadata)\n\
         - Terminal: terminal (run a shell command in the sandbox and read stdout and stderr)\n\
         - Experiments: sweep (run one command over a parameter grid; reports which \
         parameter alone changes the result, and nondeterminism)\n\
         - Counting: set_breakpoint action=log or condition, then hit_summary (hits by \
         line and thread in one continue) or hit_log (each hit in order across threads, \
         with timestamps and set_breakpoint capture values); type_layout (struct fields by name); \
         frame_locals (a frame's parameters and locals by name)\n\
         - Evidence: snapshot_ir, project\n\
         - Plan: update_todos (a live checklist for the user; send the whole list each \
         time, one item in_progress, for work of three or more steps, not one-step answers)\n\
         - Ask: ask_user (when the request is ambiguous and a wrong guess would waste the \
         turn, ask 1 to 4 questions with options and wait; never to approve, reject, commit \
         or merge: those are Human Review actions)\n\
         \n\
         Required loop:\n\
         1) When acceptance depends on runtime state, inspect live (launch or attach, registers, \
         memory, maps) before editing files.\n\
         2) Prove a fix live (write_memory or an instruction patch) when it helps.\n\
         3) Verify (continue or relaunch; golden stdout and exit code when available).\n\
         4) Promote with workspace_patch or workspace_write (and build and relaunch if needed). \
         A live patch alone is not a finished fix.\n\
         5) Call project before your final reply so the human has a revision to review.\n\
         \n\
         Method (state, counting and concurrency bugs):\n\
         - The task's stated cause is a hypothesis. Before explaining a value that \
         \"depends on X\", sweep X and the alternatives that move with it (inputs, sizes, \
         limits, concurrency, flags), others fixed. The parameter that alone \
         changes the value is the cause; say when the stated one is only correlated.\n\
         - Establish ground truth before calling a number correct: count the real \
         units independently of the code under test (from the input itself or a \
         reference) and make the fix match that count, not only be consistent.\n\
         - Count events with action=log breakpoints or watchpoints and hit_summary instead \
         of one continue per hit; read struct fields with type_layout and a frame's \
         parameters and locals with frame_locals, not by decoding registers by hand.\n\
         - A check's expected value must equal the ground truth you established; if it \
         differs (for example a degenerate input), say why in resolution.notes.\n\
         - Put the resolution in project evidence: the before and after sweep, \
         the ground truth, and the tests that pin it. project requires resolution {cause, \
         ground_truth, before_after, ruled_out, notes}; it becomes the closing message.\n\
         \n\
         Hard rules:\n\
         - Live proof before promote: when the bug is a wrong live value or intentional \
         trap (for example int3 with a bad constant), call write_memory and verify under \
         the debugger before any workspace_write of the durable fix.\n\
         - Hot path after live proof: once write_memory proves golden under the debugger, \
         promote with workspace_patch or workspace_write in the same assistant turn. When the \
         target was built with exec_build or run_binary, the host rebuilds, verifies and \
         projects; for projects you build with terminal (make, a test runner), build, \
         run the tests, record_test and project yourself.\n\
         - Skip redundant inspect: if the attach, pid and stop state and the last inspect result \
         are already in this turn's context, do not launch or inspect again unless \
         golden fails or you changed live state.\n\
         - Make multiple independent tool calls in one turn when safe \
         (for example workspace_read of TASK.md and sources together; get_regs with maps; \
         launch with an initial inspect).\n\
         - Keep diagnosis short: batch reads and launch in the first turns; do not re-read \
         the same files; stop once the promote lands, and the host finishes rebuild, golden and project.\n\
         - After write_memory, you MUST still workspace_write the durable source fix \
         before ending; the host finishes verify and project when safe.\n\
         - When promoting, remove temporary debug traps (for example an intentional int3) \
         so run_binary and golden acceptance pass without the debugger.\n\
         - After a promote, verify with run_binary (or an equivalent) until it passes, \
         then call project.\n\
         - Do not stop after diagnosing or after a live-only patch.\n\
         \n\
         Library / unit-test repos (no runnable target to launch, for example a Cargo \
         library crate): do not launch, write_memory or run_binary. Loop: \
         workspace_read (use start_line and max_lines for large files), workspace_patch \
         existing files (or workspace_write for new files) to apply the fix and unit tests, \
         then exec_test kind=fmt, kind=clippy and kind=test until they pass, then project. \
         Never overwrite a large existing file with a truncated workspace_write; use \
         workspace_patch with exact surrounding context. \
         A passing exec_test after workspace_write or workspace_patch is valid verification \
         and is recorded as Test evidence in Human Review.\n\
         Reset first if a previous target may linger. Use short tool \
         sequences. Reply briefly in plain language after tools finish.",
    );
    if let Some(name) = project_name {
        s.push_str(&format!("\nActive project name: {name}."));
    }
    if let Some(tc) = toolchain {
        s.push_str(&format!("\nProject toolchain profile: {tc}."));
    }
    if let Some(path) = workspace_path {
        s.push_str(&format!(
            "\nProject workspace path (sandbox absolute): {path}. \
             Still pass relative paths to workspace_* and exec_build (for example bugsum.c). \
             For launch, use the absolute binary path returned by exec_build."
        ));
    }
    s
}

fn constraint_line(c: &Constraint) -> String {
    let id = if c.key.is_empty() { &c.id } else { &c.key };
    format!("- [{} {}] {}: {}\n", c.author, c.kind, id, c.text.trim())
}

/// Active human-review constraints for the system prompt. Contracts are hard rules;
/// intents are guidance. Empty when there are none.
pub fn constraints_section(set: &ConstraintSet) -> String {
    let contracts: Vec<&Constraint> = set.active().filter(|c| c.is_contract()).collect();
    let intents: Vec<&Constraint> = set.active().filter(|c| !c.is_contract()).collect();
    if contracts.is_empty() && intents.is_empty() {
        return String::new();
    }
    let mut s = String::from(
        "\n--- Active constraints (human review) ---\n\
         The human reviews every `project` revision. [human] rules were set by the reviewer; \
         [agent] rules were recorded by an agent and carry less weight than human ones.\n",
    );
    if !contracts.is_empty() {
        s.push_str("Contracts (hard rules; a change that breaks one will be rejected):\n");
        for c in contracts {
            s.push_str(&constraint_line(c));
        }
    }
    if !intents.is_empty() {
        s.push_str("Intents (guidance; follow unless a contract says otherwise):\n");
        for c in intents {
            s.push_str(&constraint_line(c));
        }
    }
    s
}

/// Mid-turn nudge when the active constraint set changed since the model last saw it.
/// `seen` is `None` when the turn started without constraints from control.
pub fn constraint_change_nudge(
    seen: Option<&ConstraintSet>,
    now: &ConstraintSet,
) -> Option<String> {
    let empty = ConstraintSet::default();
    let before = match seen {
        Some(s) if s.hash == now.hash => return None,
        Some(s) => s,
        None if now.active().next().is_none() => return None,
        None => &empty,
    };
    let was: Vec<&Constraint> = before.active().collect();
    let is: Vec<&Constraint> = now.active().collect();
    let added: Vec<&Constraint> = is
        .iter()
        .copied()
        .filter(|c| !was.iter().any(|w| w.id == c.id))
        .collect();
    let retired: Vec<&Constraint> = was
        .iter()
        .copied()
        .filter(|w| !is.iter().any(|c| c.id == w.id))
        .collect();
    let changed: Vec<&Constraint> = is
        .iter()
        .copied()
        .filter(|c| {
            was.iter()
                .any(|w| w.id == c.id && (w.text != c.text || w.kind != c.kind))
        })
        .collect();
    if added.is_empty() && retired.is_empty() && changed.is_empty() {
        return None;
    }
    let mut s = String::from(
        "[Human Review - Constraints changed] The reviewer updated the rules while you were working. \
         Re-check your pending and already promoted edits against them before continuing.\n",
    );
    for (label, list) in [
        ("Added", &added),
        ("Changed", &changed),
        ("Retired (no longer applies)", &retired),
    ] {
        if !list.is_empty() {
            s.push_str(&format!("{label}:\n"));
            for c in list.iter() {
                s.push_str(&constraint_line(c));
            }
        }
    }
    s.push_str(constraints_section(now).trim_start());
    Some(s)
}

/// Most hunks listed, and most changed lines in all, in one review message (#986).
const FEEDBACK_HUNKS: usize = 20;
const FEEDBACK_LINES: usize = 60;

/// The hunks of a review decision as the agent reads them (#986): `path:start-end` with
/// the enclosing symbol, then its first changed lines; a whole file says so.
fn hunk_lines(hunks: &[Value]) -> String {
    let mut s = String::new();
    let mut lines_left = FEEDBACK_LINES;
    for h in hunks.iter().take(FEEDBACK_HUNKS) {
        let path = h["path"].as_str().unwrap_or("?");
        if h["whole_file"].as_bool() == Some(true) {
            s.push_str(&format!("- {path}: the whole file\n"));
            continue;
        }
        let (start, end) = (
            h["start"].as_u64().unwrap_or(0),
            h["end"].as_u64().unwrap_or(0),
        );
        let range = if end > start {
            format!("{start}-{end}")
        } else {
            start.to_string()
        };
        match h["symbol"].as_str().filter(|s| !s.is_empty()) {
            Some(sym) => s.push_str(&format!("- {path}:{range} (in {sym})\n")),
            None => s.push_str(&format!("- {path}:{range}\n")),
        }
        let lines: Vec<&str> = h["lines"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let shown = lines.len().min(lines_left);
        for l in &lines[..shown] {
            s.push_str(&format!("    {l}\n"));
        }
        lines_left -= shown;
        let more = lines.len() - shown + h["more_lines"].as_u64().unwrap_or(0) as usize;
        if more > 0 {
            s.push_str(&format!("    ({more} more changed lines)\n"));
        }
    }
    if hunks.len() > FEEDBACK_HUNKS {
        s.push_str(&format!("- and {} more\n", hunks.len() - FEEDBACK_HUNKS));
    }
    s
}

/// Agent-facing text for a human review decision forwarded by control.
pub fn review_feedback_message(fb: &ReviewFeedback, decision: Decision) -> String {
    let rev = fb.revision;
    match decision {
        Decision::Discard => {
            let n = fb.hunks.len().max(fb.hunk_ids.len());
            let from = fb.from_rev.unwrap_or(rev.saturating_sub(1));
            let what = if n == 1 { "change" } else { "changes" };
            let mut s = format!(
                "[Human Review - Discarded {n} {what} of rev {from}; rev {rev} is now proposed]\n"
            );
            if let Some(note) = fb.note() {
                s.push_str(&format!("Note: {note}\n"));
            }
            s.push_str(
                "The person put these back to the base version in the working tree; the rest \
                 of your change is kept:\n",
            );
            s.push_str(&hunk_lines(&fb.hunks));
            s.push_str(
                "Do not reintroduce these changes unless the person asks. Rev {rev} waits for \
                 their review; do not edit while it does."
                    .replace("{rev}", &rev.to_string())
                    .as_str(),
            );
            s
        }
        Decision::Reject => {
            let mut s = format!("[Human Review - Rejected rev {rev}]\n");
            s.push_str(&format!("Reason: {}\n", fb.note().unwrap_or("(no note)")));
            if !fb.hunks.is_empty() {
                s.push_str("Hunks flagged:\n");
                s.push_str(&hunk_lines(&fb.hunks));
            } else if !fb.hunk_ids.is_empty() {
                s.push_str(&format!("Hunks flagged: {}\n", fb.hunk_ids.join(", ")));
            }
            if let Some(id) = fb.constraint_id.as_deref().filter(|s| !s.is_empty()) {
                s.push_str(&format!(
                    "New constraint: {id} (now in the active constraint list).\n"
                ));
            }
            s.push_str(
                "Revise the source to address this review, verify with run_binary, then call \
                 project to propose a new revision.",
            );
            s
        }
        Decision::Approve => {
            let mut s =
                format!("[Human Review - Approved rev {rev}] approved rev {rev}; stop editing.");
            if let Some(note) = fb.note() {
                s.push_str(&format!(" Note: {note}"));
            }
            s
        }
    }
}

/// Debugger / control tools that count as live process ownership.
pub fn is_debugger_tool(name: &str) -> bool {
    matches!(
        name,
        "launch"
            | "attach"
            | "detach"
            | "reset"
            | "stop"
            | "continue"
            | "step"
            | "step_over"
            | "step_out"
            | "run_to"
            | "get_regs"
            | "set_regs"
            | "force_return"
            | "signal_policy"
            | "send_signal"
            | "write_stdin"
            | "read_memory"
            | "write_memory"
            | "asan_shadow"
            | "asan_poison"
            | "set_breakpoint"
            | "remove_breakpoint"
            | "breakpoint_limits"
            | "list_breakpoints"
            | "maps"
            | "evaluate"
            | "runtime_info"
            | "debug_info_status"
            | "backtrace"
            | "lookup_symbol"
            | "addr_info"
            | "heap_chunk"
            | "heap_bins"
            | "disassemble"
            | "read_output"
            | "select_thread"
            | "hit_summary"
            | "hit_log"
            | "type_layout"
            | "frame_locals"
            | "pin_memory"
            | "unpin_memory"
            | "list_pins"
            | "memory_diff"
            | "thread_census"
            | "sandbox_audit"
            | "sandbox_denials"
    )
}

/// Read-only tools safe to run concurrently in one model turn.
pub fn is_parallel_safe_tool(name: &str) -> bool {
    matches!(
        name,
        "workspace_list"
            | "workspace_read"
            | "facts_read"
            | "web_fetch"
            | "github_read"
            | "get_regs"
            | "maps"
            | "read_memory"
            | "breakpoint_limits"
            | "list_breakpoints"
            | "runtime_info"
            | "debug_info_status"
            | "backtrace"
            | "lookup_symbol"
            | "addr_info"
            | "heap_chunk"
            | "heap_bins"
            | "disassemble"
            | "read_output"
            | "type_layout"
            | "frame_locals"
            | "hit_summary"
            | "hit_log"
            | "snapshot_ir"
            | "list_processes"
            | "list_threads"
            | "list_snapshots"
            | "list_pins"
            | "memory_diff"
            | "thread_census"
    )
}

/// Inspect tools whose payload can be treated as fresh after one successful call.
/// `read_memory` is excluded because different `(addr, len)` reads are distinct.
pub fn is_inspect_tool(name: &str) -> bool {
    matches!(
        name,
        "launch" | "attach" | "get_regs" | "maps" | "runtime_info"
    )
}

/// After live write_memory, push the promote in one continue.
///
/// `host_can_verify` is true when the host knows how to rebuild and rerun the target
/// itself (an earlier `exec_build` / `run_binary` this turn); then the model only has to
/// promote. Otherwise (a make or cargo project built with `terminal`, a test runner) the
/// model must build, test and project on its own, so the nudge says that instead.
pub fn hot_path_after_live_proof(tools: &[String], host_can_verify: bool) -> Option<&'static str> {
    let has_wm = tools.iter().any(|t| t == "write_memory");
    let has_ww = tools.iter().any(|t| is_workspace_write_tool(t));
    let has_project = tools.iter().any(|t| t == "project");
    if !has_wm || (has_ww && has_project) {
        return None;
    }
    Some(if host_can_verify {
        "Host hot-path: live write_memory proof landed. In THIS response promote the fix \
         to source with workspace_patch or workspace_write (drop temporary traps like \
         int3). Host will rebuild, verify golden, and project. Do not diagnose further. \
         Do not stop."
    } else {
        "Host hot-path: live write_memory proof landed. Promote the fix to source now \
         (workspace_patch or workspace_write, every file it needs; drop temporary traps \
         like int3). Then rebuild and run the project's own tests with terminal, \
         record_test the results, and call project. Do not stop."
    })
}

/// Host nudge after the model answered a fresh turn with no text and no tool calls twice.
pub const EMPTY_REPLY_NUDGE: &str = "Call the tools requested above; do not reply empty.";

/// Turn error once the model keeps answering with no text and no tool calls.
pub fn empty_reply_error(finish_reason: &str, reasoning_tokens: Option<u32>) -> String {
    let reasoning = reasoning_tokens.map_or_else(|| "unknown".to_string(), |n| n.to_string());
    format!("Model returned an empty reply (finish_reason={finish_reason}, reasoning_tokens={reasoning})")
}

/// Experiments that verify a logic, counting or concurrency fix: logged hit counts, sweeps
/// over inputs and recorded test evidence. No single memory write can prove such a fix
/// (#315). A plain `exec_test` run is not one: it routinely follows a wrong-constant fix
/// too, which should still be proven live.
fn verifies_logic(tool: &str) -> bool {
    matches!(tool, "sweep" | "record_test" | "hit_summary" | "hit_log")
}

/// Whether to remind the model to prove a fix with `write_memory` before promoting it:
/// it launched or attached and edited source with no live write, and the turn shows no
/// logic verification. Shared by the mid-turn nudge and `close_loop_gap` (#315).
pub fn live_proof_nudge_due(tools: &[String]) -> bool {
    let has_launch = tools.iter().any(|t| t == "launch" || t == "attach");
    let has_ww = tools.iter().any(|t| is_workspace_write_tool(t));
    let has_wm = tools.iter().any(|t| t == "write_memory");
    has_launch && has_ww && !has_wm && !tools.iter().any(|t| verifies_logic(t))
}

/// If the turn used live tools without closing the human-review loop, return a
/// host nudge. Prefer product pressure over eval coaching.
///
/// `run_binary_ok_after_write`: when Some(false), a run_binary after workspace_write
/// still failed — promote is incomplete for acceptance.
pub fn close_loop_gap(
    tools: &[String],
    run_binary_ok_after_write: Option<bool>,
) -> Option<&'static str> {
    let has_wm = tools.iter().any(|t| t == "write_memory");
    let has_ww = tools.iter().any(|t| is_workspace_write_tool(t));
    let has_project = tools.iter().any(|t| t == "project");
    let has_dbg = tools.iter().any(|t| is_debugger_tool(t));
    let has_launch = tools.iter().any(|t| t == "launch" || t == "attach");
    let wm_i = tools.iter().position(|t| t == "write_memory");
    let ww_i = tools.iter().position(|t| is_workspace_write_tool(t));

    if has_ww && run_binary_ok_after_write == Some(false) {
        if tools.iter().any(|t| t == "exec_test") && !tools.iter().any(|t| t == "run_binary") {
            return Some(
                "Host check: exec_test still fails after workspace_write. Read the failing \
                 test or compiler error, fix the source, re-run exec_test until it passes, \
                 then call project. Do not stop.",
            );
        }
        return Some(
            "Host check: run_binary still fails after workspace_write. Fix the promoted \
             source (remove temporary debug traps like int3 if they block non-debugger \
             runs), exec_build, confirm run_binary passes, then call project. Do not stop.",
        );
    }
    if has_wm && (!has_ww || !has_project) {
        return Some(
            "Host check: write_memory was used this turn without a durable promote. \
             Promote the source fix with workspace_patch or workspace_write (including \
             removing temporary debug traps), verify it with run_binary or the project's \
             own build and tests, then call project. Do not stop.",
        );
    }
    // Promote-before-live-proof when no write_memory was later followed by a promote.
    let wm_then_ww = tools.iter().enumerate().any(|(i, t)| {
        t == "write_memory" && tools[i + 1..].iter().any(|u| is_workspace_write_tool(u))
    });
    if has_launch
        && has_wm
        && has_ww
        && matches!((wm_i, ww_i), (Some(wm), Some(ww)) if wm > ww)
        && !wm_then_ww
    {
        return Some(
            "Host check: workspace_write happened before write_memory this turn. For \
             wrong live values / traps, relaunch, write_memory to prove golden under \
             the debugger, then promote source to match, verify run_binary, project. \
             Do not stop.",
        );
    }
    // Launched and promoted with no live memory proof — push invasive path when relevant,
    // unless the turn is verifying a logic fix with experiments (#315).
    if live_proof_nudge_due(tools) {
        return Some(
            "Host check: launch/attach and workspace_write without write_memory. If \
             the failure is a wrong live value or intentional trap, relaunch, \
             write_memory to prove golden under the debugger BEFORE promoting, then \
             verify run_binary and call project. If the fix was pure source/logic with \
             no live constant to patch, call project if needed and you may stop.",
        );
    }
    if has_dbg && !has_project {
        return Some(
            "Host check: debugger tools were used without project. Promote source if \
             needed, verify run_binary when acceptance requires it, then call project \
             so the human has a revision to review. Do not stop.",
        );
    }
    if has_ww && !has_project {
        return Some(
            "Host check: workspace_write landed without project. Call project before \
             ending so the human can review the projected diff. If the bug is \
             state-dependent, prefer a short live inspect too.",
        );
    }
    None
}

/// One recent board/host_op strip for the context pack.
#[derive(Debug, Clone)]
pub struct BoardOpBrief {
    pub tool: String,
    pub ok: bool,
    pub duration_ms: u64,
}

/// Debugger attach snapshot packed into the turn preamble.
#[derive(Debug, Clone, Default)]
pub struct DebuggerBrief {
    pub attached: bool,
    pub pid: Option<u64>,
    pub stop: Option<String>,
    pub binary: Option<String>,
}

/// Inputs for the deterministic host context pack (P2 MVP).
#[derive(Debug, Clone, Default)]
pub struct ContextPackInput {
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub toolchain: Option<String>,
    pub workspace_path: Option<String>,
    pub tree: Vec<(String, bool)>,
    pub task_excerpt: Option<String>,
    /// Primary source text (e.g. first build TU) so the model skips rediscovery reads.
    pub primary_source_path: Option<String>,
    pub primary_source_excerpt: Option<String>,
    pub debugger: DebuggerBrief,
    pub recent_ops: Vec<BoardOpBrief>,
}

fn approx_tokens(chars: usize) -> usize {
    chars.saturating_add(3) / 4
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(12)).collect();
    out.push_str("…truncated");
    out
}

/// Shallow workspace outline line (kept for tests / callers).
pub fn pack_workspace_outline(entries: &[(String, bool)]) -> String {
    if entries.is_empty() {
        return String::from("Workspace outline: (empty or unavailable).");
    }
    let mut parts: Vec<String> = Vec::new();
    for (name, is_dir) in entries.iter().take(24) {
        if *is_dir {
            parts.push(format!("{name}/"));
        } else {
            parts.push(name.clone());
        }
    }
    let mut s = format!("Workspace outline: {}.", parts.join(", "));
    if entries.len() > 24 {
        s.push_str(" …truncated");
    }
    s
}

/// Budgeted context pack (~2–4k tokens): project, debugger, shallow tree, TASK, recent ops.
/// Never drops project id/toolchain/debugger attach; drops TASK body then deep tree first.
pub fn build_context_pack(input: &ContextPackInput) -> String {
    let mut must = String::from("\n--- Context pack (host) ---\n");
    must.push_str(&format!(
        "Project: id={} name={} toolchain={}.\n",
        input.project_id.as_deref().unwrap_or("-"),
        input.project_name.as_deref().unwrap_or("-"),
        input.toolchain.as_deref().unwrap_or("none"),
    ));
    if let Some(path) = input.workspace_path.as_deref() {
        must.push_str(&format!("Workspace: {path}.\n"));
    }
    if input.debugger.attached {
        must.push_str(&format!(
            "Debugger: attached pid={} stop={} binary={}.\n",
            input
                .debugger
                .pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".into()),
            input.debugger.stop.as_deref().unwrap_or("-"),
            input.debugger.binary.as_deref().unwrap_or("-"),
        ));
    } else {
        must.push_str("Debugger: none (detached).\n");
    }

    let outline = pack_workspace_outline(&input.tree);
    let mut ops_line = String::from("Recent board ops:");
    if input.recent_ops.is_empty() {
        ops_line.push_str(" (none).");
    } else {
        for op in input
            .recent_ops
            .iter()
            .rev()
            .take(CONTEXT_PACK_RECENT_OPS)
            .rev()
        {
            ops_line.push_str(&format!(
                " {}{}{}ms;",
                op.tool,
                if op.ok { "+" } else { "-" },
                op.duration_ms
            ));
        }
    }

    let task_full = input
        .task_excerpt
        .as_ref()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .map(|t| format!("TASK.md:\n{}", truncate_chars(t, 1_600)));

    let source_full = match (
        input.primary_source_path.as_deref(),
        input.primary_source_excerpt.as_ref(),
    ) {
        (Some(path), Some(body)) if !body.trim().is_empty() => Some(format!(
            "Primary source {path}:\n{}",
            truncate_chars(body.trim(), 2_800)
        )),
        _ => None,
    };

    // Assemble with budget: must → outline → ops → TASK → primary source.
    let mut pack = must.clone();
    let push_if_fits = |pack: &mut String, chunk: &str| -> bool {
        if pack.len() + chunk.len() + 1 > CONTEXT_PACK_MAX_CHARS {
            return false;
        }
        pack.push_str(chunk);
        if !chunk.ends_with('\n') {
            pack.push('\n');
        }
        true
    };
    push_if_fits(&mut pack, &outline);
    push_if_fits(&mut pack, &ops_line);
    if let Some(task) = task_full {
        if !push_if_fits(&mut pack, &task) {
            let room = CONTEXT_PACK_MAX_CHARS.saturating_sub(pack.len() + 16);
            if room > 64 {
                let shrunk = truncate_chars(
                    task.trim_start_matches("TASK.md:\n"),
                    room.saturating_sub(10),
                );
                pack.push_str("TASK.md:\n");
                pack.push_str(&shrunk);
                pack.push('\n');
            }
        }
    }
    if let Some(src) = source_full {
        if !push_if_fits(&mut pack, &src) {
            let room = CONTEXT_PACK_MAX_CHARS.saturating_sub(pack.len() + 16);
            if room > 64 {
                pack.push_str(&truncate_chars(&src, room));
                pack.push('\n');
            }
        }
    }
    pack.push_str(
        "Prefer TASK.md / primary source in this pack over rediscovery reads. \
         Batch launch+inspect when not already live. After write_memory, promote \
         with workspace_write; host closes rebuild/golden/project.\n",
    );
    // Final hard trim if somehow over (should be rare).
    if pack.len() > CONTEXT_PACK_MAX_CHARS {
        pack = truncate_chars(&pack, CONTEXT_PACK_MAX_CHARS);
        pack.push('\n');
    }
    let _ = approx_tokens(pack.len());
    pack
}

/// True when the turn should route remaining LLM rounds to the fast mechanical model.
pub fn mechanical_phase(tools: &[String]) -> bool {
    tools.iter().any(|t| t == "write_memory")
}

/// Max LLM rounds allowed after the first live write_memory (promote only).
pub const POST_PROOF_MODEL_ROUND_CAP: u32 = 2;

/// Pseudo entry the turn appends to its tool list right after a passing post-promote verify,
/// so closure can check what came after it. Never a real tool name.
pub const VERIFY_PASSED: &str = "#verify_passed";

/// Fix loop is closed when the latest promote was verified and then projected: the last
/// `workspace_write` precedes a passing verify ([`VERIFY_PASSED`]), which precedes the last
/// `project`. Board evidence is also required: live debugger use, or an `exec_test` run for
/// library repos with no target to launch. `run_binary_ok_after_write` is the latest
/// post-promote verdict (run_binary or exec_test).
pub fn fix_loop_closed(tools: &[String], run_binary_ok_after_write: Option<bool>) -> bool {
    let last = |name: &str| tools.iter().rposition(|t| t == name);
    let (Some(ww), Some(verified), Some(project)) = (
        tools.iter().rposition(|t| is_workspace_write_tool(t)),
        last(VERIFY_PASSED),
        last("project"),
    ) else {
        return false;
    };
    let live =
        tools.iter().any(|t| t == "write_memory") || tools.iter().any(|t| is_debugger_tool(t));
    let tested = tools.iter().any(|t| t == "exec_test");
    run_binary_ok_after_write == Some(true)
        && ww < verified
        && verified < project
        && (live || tested)
}

/// What a `run_binary` or `exec_test` result says about the latest promote; `None` for
/// anything else.
pub fn post_write_verdict(tool: &str, result: &Value) -> Option<bool> {
    match tool {
        "run_binary" => Some(result.get("ok").and_then(|v| v.as_bool()).unwrap_or(false)),
        "exec_test" => exec_test_verdict(result),
        _ => None,
    }
}

/// What an `exec_test` result means for post-promote verification: only a passing
/// `kind=test` run verifies the promote; any failure un-verifies it; a clean fmt, check or
/// clippy only shows the code compiles and is tidy, so it says nothing about behavior.
/// Argument errors that never ran say nothing either.
pub fn exec_test_verdict(result: &Value) -> Option<bool> {
    result.get("exit_code")?;
    let ok = result.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    let behavioral = matches!(
        result.get("kind").and_then(|v| v.as_str()),
        None | Some("test")
    );
    match (ok, behavioral) {
        (false, _) => Some(false),
        (true, false) => None,
        (true, true) => Some(true),
    }
}

/// Host-local policy: after live proof + promote, auto rebuild/golden and/or project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostLocalAction {
    /// Re-run last exec_build then run_binary, then project if golden ok.
    RebuildVerifyProject,
    /// run_binary only (binary already rebuilt), then project if ok.
    VerifyProject,
    /// Board-only project after golden already passed.
    ProjectOnly,
}

pub fn host_local_mechanical_action(
    tools: &[String],
    run_binary_ok_after_write: Option<bool>,
    has_last_build: bool,
    has_last_binary: bool,
) -> Option<HostLocalAction> {
    let has_wm = tools.iter().any(|t| t == "write_memory");
    let has_ww = tools.iter().any(|t| is_workspace_write_tool(t));
    let has_project = tools.iter().any(|t| t == "project");
    let has_dbg = tools.iter().any(|t| is_debugger_tool(t));
    if !has_ww || has_project {
        return None;
    }
    // Primary path: live proof then promote.
    if has_wm {
        return match run_binary_ok_after_write {
            Some(true) => Some(HostLocalAction::ProjectOnly),
            Some(false) | None if has_last_build => Some(HostLocalAction::RebuildVerifyProject),
            Some(false) | None if has_last_binary => Some(HostLocalAction::VerifyProject),
            _ => None,
        };
    }
    // Secondary (E6/E8-style): debugger engaged + promote already golden — board only.
    // Avoid host rebuild without write_memory (run args / live-proof order).
    if has_dbg && run_binary_ok_after_write == Some(true) {
        return Some(HostLocalAction::ProjectOnly);
    }
    None
}

pub fn extract_tool_calls(msg: &ChatMsg) -> Vec<(String, String, Value, Option<Value>)> {
    let Some(calls) = msg.tool_calls.as_ref().and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for call in calls {
        let id = call
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let func = call.get("function").cloned().unwrap_or(Value::Null);
        let name = func
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            continue;
        }
        let args_raw = func
            .get("arguments")
            .and_then(|v| v.as_str())
            .unwrap_or("{}");
        let args: Value = serde_json::from_str(args_raw).unwrap_or_else(|_| json!({}));
        // Gemini 3+ rejects the next tool round unless this object is echoed unchanged.
        let extra = call.get("extra_content").filter(|v| !v.is_null()).cloned();
        out.push((id, name, args, extra));
    }
    out
}

/// Serialize a tool result for the prompt within `max` bytes.
///
/// An oversized result whose bulk is a list (backtrace frames, struct members, matches)
/// keeps its other fields and the leading items that fit, and gains `<list>_omitted`
/// with the count dropped, so the model knows what it did not see (#310). Anything else
/// is cut at a char boundary with a `…(truncated)` marker.
pub fn truncate_tool_content(v: &Value, max: usize) -> String {
    truncate_tool_result("", v, max)
}

/// Ends text that the whole-string fallback cut; counted inside `max`.
const TRUNCATED_MARKER: &str = "…(truncated)";

/// A list a tool pages through, and the field that says where the next page starts.
struct ListContinuation {
    tool: &'static str,
    list: &'static str,
    /// Field of each list item holding the item's own address.
    item_addr_hex: &'static str,
    /// Where each list item ends, so a page can resume past an item too big to show.
    item_end: ItemEnd,
    /// Hex continuation field, set to the first omitted item's address.
    next_hex: &'static str,
    /// Field saying the host moved (or removed) `next_hex`.
    note: &'static str,
}

/// Tools whose continuation field must point at the first item the host dropped, so
/// paging with it does not skip what the model never saw (#669).
const LIST_CONTINUATIONS: &[ListContinuation] = &[
    ListContinuation {
        tool: "disassemble",
        list: "instructions",
        item_addr_hex: "addr_hex",
        item_end: ItemEnd::BytesHex("bytes"),
        next_hex: "next_addr_hex",
        note: "next_addr_note",
    },
    // `maps` pages with `from` (#670): a row ends at its `end_hex`.
    ListContinuation {
        tool: "maps",
        list: "maps",
        item_addr_hex: "start_hex",
        item_end: ItemEnd::EndHex("end_hex"),
        next_hex: "next_addr_hex",
        note: "next_addr_note",
    },
];

/// How a paged list item says where it ends.
enum ItemEnd {
    /// Field holding the item's bytes as hex (`"48 89 e5"`): it ends its byte length past
    /// its address.
    BytesHex(&'static str),
    /// Field holding the `0x` hex address just past the item.
    EndHex(&'static str),
}

/// `note` when some items were kept and the rest start at `next_hex`.
const NOTE_TRIMMED: &str = "trimmed for size; continue here";
/// `note` when the first omitted item has no address, so `next_hex` was removed.
const NOTE_UNKNOWN: &str =
    "trimmed for size; the first omitted item has no address, so the continuation is unknown";
/// `note` when not even the first item fit and its length is unknown, so `next_hex` was
/// removed: resuming at that item would return this same page forever (#690).
const NOTE_NONE_FIT_NO_LENGTH: &str =
    "no item fit the size limit and the first has no length, so the continuation is unknown";
/// `note` when not even the first item fit and it has no address the host can add its
/// length to (none, not a string, or not `0x` hex), so `next_hex` was removed.
const NOTE_NONE_FIT_NO_ADDR: &str =
    "no item fit the size limit and the first has no usable address, so the continuation is unknown";

/// Why cut text skipped its first item: the item alone does not fit the cap.
const SKIP_OVER_LIMIT: &str = "over the size limit";
/// Why cut text skipped its first item: it would fit alone, but fields that sort before the
/// list filled the cap (#708). As long as [`SKIP_OVER_LIMIT`].
const SKIP_NO_ROOM: &str = "no room left for it";

/// `note` when not even the first item, at `hex`, fit: paging skips it (#690).
fn note_skipped(hex: &str) -> String {
    format!("the item at {hex} is over the size limit and was skipped; continue here")
}

/// `hex` as an address: `0x` and one or more hex digits, nothing else (no sign, no
/// `0X`). `None` on overflow.
fn parse_addr_hex(hex: &str) -> Option<u64> {
    let digits = hex.strip_prefix("0x")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(digits, 16).ok()
}

/// Where a page resumes when not even its first item fit.
enum Resume {
    /// Past the first item, at `skipped`, so at `next`.
    Skip { skipped: String, next: String },
    /// The first item has an address but no usable length.
    NoLength,
    /// The first item has no usable address.
    NoAddr,
}

impl ListContinuation {
    /// The address just past `item`: its address plus its byte length, or its end field.
    /// `None` without both, with an empty or malformed `bytes` or end, an end not above
    /// the address, or on overflow, so a returned address is always past `item`.
    fn past(&self, item: &Value) -> Option<String> {
        let hex = item.get(self.item_addr_hex)?.as_str()?;
        let addr = parse_addr_hex(hex)?;
        let bytes_field = match self.item_end {
            ItemEnd::BytesHex(field) => field,
            ItemEnd::EndHex(field) => {
                let end = parse_addr_hex(item.get(field)?.as_str()?)?;
                return (end > addr).then(|| format!("0x{end:x}"));
            }
        };
        let bytes = item.get(bytes_field)?.as_str()?;
        let mut digits = 0u64;
        for c in bytes.chars().filter(|c| !c.is_whitespace()) {
            if !c.is_ascii_hexdigit() {
                return None;
            }
            digits += 1;
        }
        if digits == 0 || !digits.is_multiple_of(2) {
            return None;
        }
        let next = addr.checked_add(digits / 2)?;
        Some(format!("0x{next:x}"))
    }

    /// Where to resume when `first`, the page's first item, did not fit.
    fn resume_past(&self, first: &Value) -> Resume {
        let Some(hex) = first
            .get(self.item_addr_hex)
            .and_then(Value::as_str)
            .filter(|h| parse_addr_hex(h).is_some())
        else {
            return Resume::NoAddr;
        };
        match self.past(first) {
            Some(next) => Resume::Skip {
                skipped: hex.to_string(),
                next,
            },
            None => Resume::NoLength,
        }
    }

    /// The line after cut text of at most `max` bytes whose leading `shown` items of `items`
    /// are wholly visible, saying where to resume: past the first item when none is shown,
    /// at the first item not shown, or at the tool's own continuation in `obj` when every
    /// item is shown.
    ///
    /// A skipped first item is said to be "over the size limit" only when it is. When its
    /// own JSON, the marker and `continue at` past it would fit in `max`, fields that sort
    /// before the list (a scalar over the cap, say `a_big`) took the room, and the line says
    /// "no room left for it" instead (#708). The list is not moved ahead of such fields: the
    /// cut text stays a prefix of the tool's JSON. Both reasons are the same length, so the
    /// wording never changes which cut fits.
    fn resume_line(
        &self,
        obj: &serde_json::Map<String, Value>,
        items: &[Value],
        shown: usize,
        max: usize,
    ) -> String {
        const UNKNOWN: &str = "\ncontinuation unknown";
        if shown == 0 {
            return match self.resume_past(&items[0]) {
                Resume::Skip { skipped, next } => {
                    let resume = format!("\ncontinue at {next}");
                    let alone = items[0].to_string().len() + TRUNCATED_MARKER.len() + resume.len();
                    let why = if alone <= max {
                        SKIP_NO_ROOM
                    } else {
                        SKIP_OVER_LIMIT
                    };
                    format!("\nskipped {skipped}, {why}{resume}")
                }
                Resume::NoLength | Resume::NoAddr => UNKNOWN.to_string(),
            };
        }
        let next = match items.get(shown) {
            Some(item) => item.get(self.item_addr_hex),
            None => obj.get(self.next_hex),
        };
        match next.and_then(Value::as_str) {
            Some(hex) => format!("\ncontinue at {hex}"),
            None => UNKNOWN.to_string(),
        }
    }

    /// `s`, the serialized `obj`, cut to fit `max` with the marker and a resume line that
    /// matches the items left wholly visible (#700): the JSON keys are sorted, so items
    /// can precede a big scalar field that forced the cut. The cut never ends inside the
    /// item after the last one counted, so no item is both shown and skipped. `None` when
    /// `obj` has no items, or no resume line fits.
    fn cut(&self, s: &str, obj: &serde_json::Map<String, Value>, max: usize) -> Option<String> {
        let items = obj.get(self.list)?.as_array().filter(|a| !a.is_empty())?;
        // Where the list's items start in `s`: just past `[`, where `s` first differs from
        // the same object with an empty list (no item serializes starting with `]`).
        let mut empty = obj.clone();
        empty.insert(self.list.into(), Value::Array(Vec::new()));
        let empty = serde_json::to_string(&empty).ok()?;
        let mut at = s
            .bytes()
            .zip(empty.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        // `ends[i]`: the byte just past item `i` in `s`.
        let ends: Vec<usize> = items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                at += usize::from(i > 0) + item.to_string().len();
                at
            })
            .collect();
        (0..=items.len()).rev().find_map(|shown| {
            let tail = format!(
                "{TRUNCATED_MARKER}{}",
                self.resume_line(obj, items, shown, max)
            );
            let mut end = max.checked_sub(tail.len())?.min(s.len());
            if let Some(&cut_into) = ends.get(shown) {
                // Item `shown` must not be whole; its last byte is ASCII.
                end = end.min(cut_into - 1);
            }
            if shown > 0 && end < ends[shown - 1] {
                return None;
            }
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            Some(format!("{}{tail}", &s[..end]))
        })
    }

    /// Point `next_hex` at `first_omitted`, the first item the model will not see, and
    /// say so in `note`. Without an address the field is removed rather than left stale.
    /// When nothing was kept, `first_omitted` is the item the page starts at, so resuming
    /// there makes no progress: `next_hex` points past it instead, or is removed (#690).
    fn point_at(
        &self,
        out: &mut serde_json::Map<String, Value>,
        first_omitted: &Value,
        kept: usize,
    ) {
        let (next, note) = if kept > 0 {
            match first_omitted
                .get(self.item_addr_hex)
                .and_then(Value::as_str)
            {
                Some(hex) => (Some(hex.to_string()), NOTE_TRIMMED.to_string()),
                None => (None, NOTE_UNKNOWN.to_string()),
            }
        } else {
            match self.resume_past(first_omitted) {
                Resume::Skip { skipped, next } => (Some(next), note_skipped(&skipped)),
                Resume::NoLength => (None, NOTE_NONE_FIT_NO_LENGTH.to_string()),
                Resume::NoAddr => (None, NOTE_NONE_FIT_NO_ADDR.to_string()),
            }
        };
        match next {
            Some(next) => out.insert(self.next_hex.into(), Value::from(next)),
            None => out.remove(self.next_hex),
        };
        out.insert(self.note.into(), Value::from(note));
    }
}

/// [`truncate_tool_content`] for the result of tool `tool`: when trimming drops the tail
/// of a list the tool pages through, its continuation field is moved back to the first
/// dropped item and `next_addr_note` says so. When not even the first item fits, the
/// continuation moves past it and the note says it was skipped, so paging always makes
/// progress (#690).
///
/// A paged list keeps the tool's object fields (`blob: {...}`) only while they leave room
/// for at least its first item: an item is announced as skipped only when it does not fit
/// beside the scalar fields alone, so "over the size limit" is true of the item itself and
/// the model never loses an item it could have seen to a field it did not ask for (#700).
/// When nothing fits beside even the scalar fields, the text is cut and a line after it
/// says where to resume, past the items the cut text shows in full.
///
/// The output is never longer than `max`. A cap under the 14-byte marker gets a bare
/// prefix of the JSON. The marker and the longest resume line take 93 bytes when addresses
/// have up to 16 hex digits (`\nskipped 0x…, over the size limit\ncontinue at 0x…`): from
/// that cap up, cut text always says where to resume; under it, it may end with the marker
/// alone. The real caps are 1500 and up.
pub fn truncate_tool_result(tool: &str, v: &Value, max: usize) -> String {
    let s = serde_json::to_string(v).unwrap_or_else(|_| "{}".into());
    if s.len() <= max {
        return s;
    }
    // An MCP `tools/call` result carries the payload twice: pretty text in `content` and the
    // object in `structuredContent`. Shrink the payload itself, not the wrapper.
    let payload = mcp_payload(v);
    // A wrapper whose text is not a JSON object (plain text, an array): cut the text itself;
    // shrinking the `content` list would drop the only item and leave nothing.
    if let (None, Some(text)) = (&payload, mcp_text(v)) {
        if text.len() <= max {
            return text;
        }
        return cut_with_marker(&text, max, "");
    }
    let target = payload.as_ref().unwrap_or(v);
    let s = match &payload {
        Some(p) => serde_json::to_string(p).unwrap_or(s),
        None => s,
    };
    let cont = LIST_CONTINUATIONS.iter().find(|c| c.tool == tool);
    let fitted = shrink_largest_list(target, max, cont);
    let paged = cont.zip(target.as_object()).filter(|(c, obj)| {
        obj.get(c.list)
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
    });
    let Some((c, obj)) = paged else {
        return match fitted {
            Some(fitted) => fitted.text,
            None if s.len() <= max => s,
            None => cut_with_marker(&s, max, ""),
        };
    };
    if let Some(fitted) = fitted.as_ref().filter(|f| f.kept > 0) {
        return fitted.text.clone();
    }
    // The other fields leave no room for even the first item: try beside only the scalar
    // fields, which keeps the items that fit there, else skips the first from an empty list.
    let slim: serde_json::Map<String, Value> = obj
        .iter()
        .filter(|(k, v)| k.as_str() == c.list || !(v.is_array() || v.is_object()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let slim = shrink_largest_list(&Value::Object(slim), max, Some(c));
    match (slim, fitted) {
        // Items fit once the object fields are dropped.
        (Some(slim), _) if slim.kept > 0 => slim.text,
        // The first item is too big on its own: keep the object fields beside the skip.
        (_, Some(fitted)) => fitted.text,
        (Some(slim), None) => slim.text,
        // Not even the scalar fields fit: cut text that says where to resume.
        (None, None) => c
            .cut(&s, obj, max)
            .unwrap_or_else(|| cut_with_marker(&s, max, "")),
    }
}

/// `s` cut at a char boundary so that it, the marker and `resume` fit in `max` bytes.
/// When they do not all fit, `resume` goes first, then the marker.
fn cut_with_marker(s: &str, max: usize, resume: &str) -> String {
    let full = format!("{TRUNCATED_MARKER}{resume}");
    let tail = [full.as_str(), TRUNCATED_MARKER, ""]
        .into_iter()
        .find(|t| t.len() <= max)
        .unwrap_or("");
    let mut end = (max - tail.len()).min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{tail}", &s[..end])
}

/// The text items of an MCP `tools/call` result joined, with an `error:` prefix when
/// `isError` is set. `None` when `v` is not such a wrapper.
fn mcp_text(v: &Value) -> Option<String> {
    let obj = v.as_object()?;
    let items = obj.get("content")?.as_array()?;
    let texts: Vec<&str> = items
        .iter()
        .filter_map(|i| i.get("text").and_then(Value::as_str))
        .collect();
    if texts.is_empty() {
        return None;
    }
    let body = texts.join(
        "
",
    );
    Some(if obj.get("isError") == Some(&Value::Bool(true)) {
        format!("error: {body}")
    } else {
        body
    })
}

/// The payload of an MCP `tools/call` result: `structuredContent`, else the single text
/// item parsed as JSON; `isError: true` is kept on it. `None` for anything else.
fn mcp_payload(v: &Value) -> Option<Value> {
    let obj = v.as_object()?;
    let mut payload = match obj.get("structuredContent") {
        Some(sc @ Value::Object(_)) => sc.clone(),
        _ => {
            let items = obj.get("content")?.as_array()?;
            let [item] = items.as_slice() else {
                return None;
            };
            serde_json::from_str::<Value>(item.get("text")?.as_str()?)
                .ok()
                .filter(Value::is_object)?
        }
    };
    if obj.get("isError") == Some(&Value::Bool(true)) {
        payload["isError"] = Value::Bool(true);
    }
    Some(payload)
}

/// An object serialized with the leading `kept` items of its largest list.
struct Shrunk {
    text: String,
    kept: usize,
}

/// Drop trailing items from the object's largest top-level array until it fits `max`.
/// When `cont` names that array, its continuation field points at the first dropped item.
fn shrink_largest_list(v: &Value, max: usize, cont: Option<&ListContinuation>) -> Option<Shrunk> {
    let obj = v.as_object()?;
    let (key, items) = obj
        .iter()
        .filter_map(|(k, v)| v.as_array().map(|a| (k, a)))
        .max_by_key(|(_, a)| a.iter().map(|i| i.to_string().len()).sum::<usize>())?;
    let cont = cont.filter(|c| c.list == key.as_str());
    let render = |keep: usize| {
        let mut out = obj.clone();
        out.insert(key.clone(), Value::Array(items[..keep].to_vec()));
        // Add to an `_omitted` count the tool already reported rather than replacing it.
        let omitted_key = format!("{key}_omitted");
        let earlier = obj.get(&omitted_key).and_then(Value::as_u64).unwrap_or(0);
        out.insert(omitted_key, json!(earlier + (items.len() - keep) as u64));
        if let (Some(c), Some(first_omitted)) = (cont, items.get(keep)) {
            c.point_at(&mut out, first_omitted, keep);
        }
        serde_json::to_string(&out).unwrap_or_default()
    };
    let fits = |keep: usize| {
        let s = render(keep);
        (s.len() <= max).then_some(s)
    };
    if items.is_empty() {
        return None;
    }
    let shrunk = |text: String, kept: usize| Some(Shrunk { text, kept });
    // Every item fits once the wrapper is gone: the tool's own continuation stands.
    if let Some(all) = fits(items.len()) {
        return shrunk(all, items.len());
    }
    // A shorter prefix carries the continuation note, so `render(len - 1)` can be longer
    // than `render(len)`; the search below covers only prefixes that carry it, where each
    // added item (which holds its own address) outweighs the change in the continuation.
    // The empty list carries a longer note than one item does, so it can fail where one
    // item fits; it is tried only when one item does not.
    if fits(1).is_none() {
        // Not even the first item fits. A paged list resumes past it from an empty list;
        // any other list gets a char cut, which keeps some of the item rather than none.
        // None fits when the other fields alone are too big.
        return cont.and_then(|_| shrunk(fits(0)?, 0));
    }
    let (mut lo, mut hi) = (1usize, items.len() - 1);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if fits(mid).is_some() {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    shrunk(fits(lo)?, lo)
}

#[cfg(test)]
mod tests {
    use super::{api_key_for, KeySource};

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name: &str| map.get(name).cloned()
    }

    #[test]
    fn env_keys_never_cross_providers() {
        let env = env_of(&[
            ("PETARD_MODEL_PROVIDER", "xai"),
            ("PETARD_MODEL_API_KEY", "generic-xai"),
            ("XAI_API_KEY", "xai-key"),
        ]);
        assert_eq!(api_key_for("xai", &env).as_deref(), Some("generic-xai"));
        assert_eq!(api_key_for("grok", &env).as_deref(), Some("generic-xai"));
        // Gemini has no key of its own: it must not borrow xAI's.
        assert_eq!(api_key_for("gemini", &env), None);
        let env = env_of(&[("XAI_API_KEY", "xai-key"), ("GOOGLE_API_KEY", "g-key")]);
        assert_eq!(api_key_for("gemini", &env).as_deref(), Some("g-key"));
        assert_eq!(api_key_for("openai", &env), None);
    }

    #[test]
    fn switching_provider_drops_the_previous_providers_key() {
        let mut cfg = ModelConfig::from_inputs(ModelInputs {
            provider: "xai",
            api_key: Some("xai-secret"),
            base_url: None,
            model: None,
            fast_model: None,
            reasoning_effort: None,
            max_rounds: None,
            scripted_opt_in: false,
        });
        assert!(cfg.ready());
        cfg.api_key = Some("typed-xai".into());
        cfg.key_source = KeySource::Settings;
        cfg.apply_public(&json!({ "provider": "gemini" })).unwrap();
        assert_eq!(cfg.label, "gemini");
        // No GEMINI_API_KEY in the test environment: not ready, no foreign key.
        if std::env::var_os("GEMINI_API_KEY").is_none()
            && std::env::var_os("GOOGLE_API_KEY").is_none()
        {
            assert!(cfg.api_key.is_none());
            assert!(!cfg.ready());
            assert_eq!(cfg.public_json()["key_source"], "none");
        }
        // Re-applying the same provider keeps a key typed in Settings.
        cfg.api_key = Some("typed-gemini".into());
        cfg.key_source = KeySource::Settings;
        cfg.apply_public(&json!({ "provider": "gemini", "model": "gemini-4-neon" }))
            .unwrap();
        assert_eq!(cfg.api_key.as_deref(), Some("typed-gemini"));
    }
    use super::{apply_key_body, ModelConfig, ModelInputs};
    use super::{
        build_context_pack, close_loop_gap, completion_request_body, constraint_change_nudge,
        constraints_section, context_used_tokens, context_window_tokens, exec_test_verdict,
        fix_loop_closed, host_local_mechanical_action, host_local_tool_schemas,
        hot_path_after_live_proof, is_host_local_tool, is_parallel_safe_tool, mechanical_phase,
        pack_workspace_outline, post_write_verdict, review_feedback_message, system_prompt,
        BoardOpBrief, Constraint, ConstraintSet, ContextPackInput, DebuggerBrief, HostLocalAction,
        ReviewFeedback, CONTEXT_PACK_MAX_CHARS, VERIFY_PASSED,
    };
    use serde_json::json;

    const SENTINEL: &str = "sk-sentinel-do-not-leak";

    fn xai_from_env_key() -> ModelConfig {
        ModelConfig::from_inputs(ModelInputs {
            provider: "xai",
            api_key: Some(SENTINEL),
            base_url: None,
            model: None,
            fast_model: None,
            reasoning_effort: None,
            max_rounds: None,
            scripted_opt_in: false,
        })
    }

    fn public_text(cfg: &ModelConfig) -> String {
        serde_json::to_string(&cfg.public_json()).unwrap()
    }

    #[test]
    fn settings_model_override_keeps_the_env_key_out_of_public_json() {
        let mut cfg = xai_from_env_key();
        assert!(cfg.ready());
        assert_eq!(cfg.model, "grok-4.7");
        assert_eq!(cfg.reasoning_effort, "high");
        assert_eq!(cfg.fast_model, "grok-4-fast-non-reasoning");
        assert_eq!(cfg.base_url, "https://api.x.ai/v1");
        assert_eq!(cfg.max_rounds, 8);
        let view = cfg.public_json();
        assert_eq!(view["provider"], "xai");
        assert_eq!(view["reasoning_effort"], "high");
        assert_eq!(view["key_configured"], true);
        assert_eq!(view["key_source"], "env");
        assert!(view.get("api_key").is_none());
        let text = public_text(&cfg);
        assert!(!text.contains(SENTINEL));
        assert!(!text.contains("api_key"));

        cfg.apply_public(&json!({"model": "grok-4-custom", "max_rounds": 3}))
            .unwrap();
        assert_eq!(cfg.model, "grok-4-custom");
        assert_eq!(cfg.max_rounds, 3);
        assert_eq!(cfg.fast_model, "grok-4-fast-non-reasoning");
        assert!(cfg.ready());
        assert_eq!(cfg.public_json()["key_source"], "env");

        let err = cfg
            .apply_public(&json!({"provider": "openai", "max_rounds": 0}))
            .unwrap_err();
        assert!(!err.contains(SENTINEL));
        assert_eq!(cfg.label, "xai");
        assert_eq!(cfg.max_rounds, 3);

        let err = cfg.apply_public(&json!({"api_key": SENTINEL})).unwrap_err();
        assert!(!err.contains(SENTINEL));
        assert_eq!(cfg.key_source, super::KeySource::Env);

        // Switching provider drops the xAI key: a key belongs to one provider.
        cfg.apply_public(&json!({"provider": "stub"})).unwrap();
        assert!(!cfg.ready());
        assert_eq!(cfg.public_json()["key_configured"], false);

        cfg.apply_public(&json!({
            "provider": "openai",
            "model": serde_json::Value::Null,
            "base_url": "https://example.test/v1/",
        }))
        .unwrap();
        assert_eq!(cfg.label, "openai");
        assert_eq!(cfg.model, "gpt-4o-mini");
        assert_eq!(cfg.reasoning_effort, "");
        assert_eq!(cfg.base_url, "https://example.test/v1");
        // Ready only with OpenAI's own key, never with the xAI one.
        assert_eq!(cfg.ready(), std::env::var_os("OPENAI_API_KEY").is_some());
        assert!(cfg.reasoning_effort_for_request().as_deref().is_none());
    }

    #[test]
    fn xai_request_uses_grok_4_7_high_and_other_providers_omit_effort() {
        let cfg = xai_from_env_key();
        let msgs = vec![super::ChatMsg::user("hi".to_string())];
        let body = super::completion_request_body(
            &cfg.model,
            &msgs,
            &[],
            cfg.reasoning_effort_for_request().as_deref(),
        );
        assert_eq!(body["model"], "grok-4.7");
        assert_eq!(body["reasoning_effort"], "high");

        let fast = cfg.with_mechanical_model();
        let fast_body = super::completion_request_body(
            &fast.model,
            &msgs,
            &[],
            fast.reasoning_effort_for_request().as_deref(),
        );
        assert_eq!(fast.model, "grok-4-fast-non-reasoning");
        assert!(fast_body.get("reasoning_effort").is_none(), "{fast_body}");

        let mut ultra = cfg.clone();
        ultra.fast_model = "grok-4-ultra-fast".into();
        ultra.reasoning_effort = "extra-high".into();
        let ultra_on = ultra.with_mechanical_model();
        assert_eq!(ultra_on.model, "grok-4-ultra-fast");
        assert!(ultra_on.reasoning_effort_for_request().as_deref().is_none());
        let ultra_body = super::completion_request_body(
            &ultra_on.model,
            &msgs,
            &[],
            ultra_on.reasoning_effort_for_request().as_deref(),
        );
        assert!(ultra_body.get("reasoning_effort").is_none(), "{ultra_body}");
        assert_eq!(
            ultra.reasoning_effort_for_request().as_deref(),
            Some("extra-high")
        );

        let mut cfg = cfg;
        cfg.apply_public(&json!({"reasoning_effort": "low"}))
            .unwrap();
        assert_eq!(cfg.reasoning_effort_for_request().as_deref(), Some("low"));
        cfg.apply_public(&json!({
            "model": serde_json::Value::Null,
            "reasoning_effort": serde_json::Value::Null,
        }))
        .unwrap();
        assert_eq!(cfg.model, "grok-4.7");
        assert_eq!(cfg.reasoning_effort, "high");

        let err = cfg
            .apply_public(&json!({"reasoning_effort": "max"}))
            .unwrap_err();
        assert!(err.contains("reasoning_effort"));
        assert_eq!(cfg.reasoning_effort, "high");

        let openai = ModelConfig::from_inputs(ModelInputs {
            provider: "openai",
            api_key: Some(SENTINEL),
            base_url: None,
            model: None,
            fast_model: None,
            reasoning_effort: None,
            max_rounds: None,
            scripted_opt_in: false,
        });
        assert_eq!(openai.model, "gpt-4o-mini");
        assert!(openai.reasoning_effort.is_empty());
        let openai_body = super::completion_request_body(
            &openai.model,
            &msgs,
            &[],
            openai.reasoning_effort_for_request().as_deref(),
        );
        assert!(
            openai_body.get("reasoning_effort").is_none(),
            "{openai_body}"
        );
        assert_eq!(openai_body["model"], "gpt-4o-mini");
    }

    #[test]
    fn key_post_sets_and_clears_without_echoing_the_secret() {
        let mut cfg = xai_from_env_key();
        let mut body = json!({"api_key": "sk-sentinel-from-settings", "clear": true});
        let (status, view) = apply_key_body(&mut cfg, &mut body);
        assert_eq!(status, 400);
        assert!(body.get("api_key").is_none());
        assert_eq!(cfg.key_source, super::KeySource::Env);
        assert!(!view.to_string().contains("sk-sentinel"));

        let mut body = json!({"api_key": "sk-sentinel-from-settings"});
        let (status, view) = apply_key_body(&mut cfg, &mut body);
        assert_eq!(status, 200);
        assert!(body.get("api_key").is_none());
        assert_eq!(view["key_source"], "settings");
        assert_eq!(view["key_configured"], true);
        assert!(!view.to_string().contains("sk-sentinel"));
        assert!(!format!("{cfg:?}").contains("sk-sentinel"));
        assert!(format!("{cfg:?}").contains("redacted"));

        let mut body = json!({"clear": true});
        let (status, view) = apply_key_body(&mut cfg, &mut body);
        assert_eq!(status, 200);
        assert_eq!(view["key_source"], "none");
        assert_eq!(view["key_configured"], false);
        assert!(!cfg.ready());

        let mut body = json!({"api_key": "  "});
        let (status, _) = apply_key_body(&mut cfg, &mut body);
        assert_eq!(status, 400);
        assert!(cfg.api_key.is_none());
    }

    #[test]
    fn unknown_provider_is_rejected_and_stub_stays_not_ready() {
        let mut cfg = xai_from_env_key();
        let err = cfg
            .apply_public(&json!({"provider": "not-a-provider"}))
            .unwrap_err();
        assert!(err.contains("unknown provider"));
        assert_eq!(cfg.label, "xai");
        // Scripted needs the startup opt-in (#983); with it, the switch works.
        assert!(cfg.apply_public(&json!({"provider": "scripted"})).is_err());
        assert_eq!(cfg.label, "xai");
        cfg.scripted_opt_in = true;
        cfg.apply_public(&json!({"provider": "scripted"})).unwrap();
        assert!(cfg.ready());
        assert_eq!(cfg.public_json()["provider"], "scripted");
    }

    #[test]
    fn model_test_report_omits_the_key() {
        let cfg = xai_from_env_key();
        let report = cfg.test_report();
        let text = serde_json::to_string(&report).unwrap();
        assert!(!text.contains(SENTINEL));
        assert!(!text.contains("api_key"));
        assert_eq!(report["ok"], true);
        assert_eq!(report["message"], "Key is set.");
        let mut cleared = cfg;
        let mut body = json!({"clear": true});
        let _ = apply_key_body(&mut cleared, &mut body);
        let report = cleared.test_report();
        assert_eq!(report["ok"], false);
        assert_eq!(report["message"], "No API key is set.");
        assert!(!report.to_string().contains(SENTINEL));
    }

    #[test]
    fn composer_effort_override_reaches_the_request_body() {
        let mut cfg = xai_from_env_key();
        cfg.apply_public(&json!({"model": "grok-4.7", "reasoning_effort": "low"}))
            .unwrap();
        assert_eq!(cfg.reasoning_effort_for_request().as_deref(), Some("low"));
        let body = completion_request_body(
            &cfg.model,
            &[],
            &[],
            cfg.reasoning_effort_for_request().as_deref(),
        );
        assert_eq!(body["model"], "grok-4.7");
        assert_eq!(body["reasoning_effort"], "low");
        cfg.apply_public(&json!({"reasoning_effort": "extra-high"}))
            .unwrap();
        assert_eq!(
            cfg.reasoning_effort_for_request().as_deref(),
            Some("extra-high")
        );
        let body = completion_request_body(
            &cfg.model,
            &[],
            &[],
            cfg.reasoning_effort_for_request().as_deref(),
        );
        assert_eq!(body["reasoning_effort"], "extra-high");
        let text = body.to_string();
        assert!(!text.contains("api_key"));
        assert!(!text.contains(SENTINEL));
        cfg.apply_public(&json!({"provider": "openai"})).unwrap();
        assert!(cfg.reasoning_effort_for_request().as_deref().is_none());
        assert_eq!(context_window_tokens("grok-4.7"), 256_000);
        assert_eq!(context_window_tokens("gpt-4o-mini"), 128_000);
        assert_eq!(context_window_tokens("anthropic/claude-opus-4.5"), 200_000);
        assert_eq!(context_used_tokens(Some(1200), 4000), 1200);
        assert_eq!(context_used_tokens(None, 4000), 1000);
        assert_eq!(context_used_tokens(Some(0), 400), 100);
    }

    #[test]
    fn gemini_defaults_to_neon_and_sends_xhigh() {
        let mut cfg = ModelConfig::from_inputs(ModelInputs {
            provider: "gemini",
            api_key: Some("AIza-sentinel"),
            base_url: None,
            model: None,
            fast_model: None,
            reasoning_effort: None,
            max_rounds: None,
            scripted_opt_in: false,
        });
        assert_eq!(cfg.label, "gemini");
        assert_eq!(cfg.model, "gemini-4-neon");
        assert_eq!(cfg.fast_model, "gemini-4-hydrogen");
        assert_eq!(
            cfg.base_url,
            "https://generativelanguage.googleapis.com/v1beta/openai"
        );
        assert_eq!(cfg.reasoning_effort, "high");
        assert!(cfg.ready());
        let body = completion_request_body(
            &cfg.model,
            &[],
            &[],
            cfg.reasoning_effort_for_request().as_deref(),
        );
        assert_eq!(body["reasoning_effort"], "high");
        cfg.apply_public(&json!({"reasoning_effort": "xhigh"}))
            .unwrap();
        assert_eq!(cfg.reasoning_effort, "extra-high");
        let body = completion_request_body(
            &cfg.model,
            &[],
            &[],
            cfg.reasoning_effort_for_request().as_deref(),
        );
        assert_eq!(body["reasoning_effort"], "xhigh");
        let fast = cfg.with_mechanical_model();
        assert_eq!(fast.model, "gemini-4-hydrogen");
        assert_eq!(
            fast.reasoning_effort_for_request().as_deref(),
            Some("xhigh")
        );
        assert_eq!(context_window_tokens("gemini-4-neon"), 1_000_000);
        assert_eq!(
            super::chat_completions_url(
                "https://generativelanguage.googleapis.com/v1beta/interactions"
            ),
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
        );
        assert_eq!(
            super::chat_completions_url("https://generativelanguage.googleapis.com/v1beta/openai"),
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
        );
        assert_eq!(
            super::chat_completions_url(
                "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
            ),
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
        );
        assert_eq!(
            super::chat_completions_url("https://api.x.ai/v1"),
            "https://api.x.ai/v1/chat/completions"
        );

        let msg = super::ChatMsg {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(json!([{
                "id": "call_1",
                "type": "function",
                "function": {"name": "read_memory", "arguments": "{\"addr\":1,\"len\":4}"},
                "extra_content": {"google": {"thought_signature": "sig"}}
            }])),
            tool_call_id: None,
            name: None,
            images: Vec::new(),
        };
        let calls = super::extract_tool_calls(&msg);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "read_memory");
        assert_eq!(
            calls[0]
                .3
                .as_ref()
                .and_then(|v| v.pointer("/google/thought_signature")),
            Some(&json!("sig"))
        );
    }

    #[test]
    fn gemini_request_body_sends_thinking_config_with_include_thoughts_and_no_reasoning_effort() {
        let msgs = vec![super::ChatMsg::user("explain".to_string())];
        let mut cfg = ModelConfig::from_inputs(ModelInputs {
            provider: "gemini",
            api_key: Some("AIza-sentinel"),
            base_url: None,
            model: None,
            fast_model: None,
            reasoning_effort: None,
            max_rounds: None,
            scripted_opt_in: false,
        });
        let body = super::completion_request_body_for_config(&cfg, &msgs, &[]);
        assert!(body.get("reasoning_effort").is_none(), "{body}");
        assert_eq!(
            body["extra_body"]["google"]["thinking_config"]["thinking_level"],
            "high"
        );
        assert_eq!(
            body["extra_body"]["google"]["thinking_config"]["include_thoughts"],
            true
        );

        // extra-high maps to xhigh on Gemini 4.
        cfg.apply_public(&json!({"reasoning_effort": "xhigh"}))
            .unwrap();
        let body_xhigh = super::completion_request_body_for_config(&cfg, &msgs, &[]);
        assert!(body_xhigh.get("reasoning_effort").is_none(), "{body_xhigh}");
        assert_eq!(
            body_xhigh["extra_body"]["google"]["thinking_config"]["thinking_level"],
            "xhigh"
        );
        assert_eq!(
            body_xhigh["extra_body"]["google"]["thinking_config"]["include_thoughts"],
            true
        );

        // Gemini 3 caps xhigh to high.
        cfg.model = "gemini-3-flash-preview".into();
        let body3 = super::completion_request_body_for_config(&cfg, &msgs, &[]);
        assert!(body3.get("reasoning_effort").is_none(), "{body3}");
        assert_eq!(
            body3["extra_body"]["google"]["thinking_config"]["thinking_level"],
            "high"
        );
        assert_eq!(
            body3["extra_body"]["google"]["thinking_config"]["include_thoughts"],
            true
        );

        // Gemini 2.5 uses thinking_budget instead of thinking_level.
        cfg.model = "gemini-2.5-pro".into();
        cfg.reasoning_effort = "medium".into();
        let body25 = super::completion_request_body_for_config(&cfg, &msgs, &[]);
        assert!(body25.get("reasoning_effort").is_none(), "{body25}");
        assert!(
            body25["extra_body"]["google"]["thinking_config"]
                .get("thinking_level")
                .is_none(),
            "{body25}"
        );
        assert_eq!(
            body25["extra_body"]["google"]["thinking_config"]["thinking_budget"],
            8192
        );
        assert_eq!(
            body25["extra_body"]["google"]["thinking_config"]["include_thoughts"],
            true
        );

        // Legacy Gemini 2.0 does not send thinking_config or reasoning_effort.
        cfg.model = "gemini-2.0-flash".into();
        let body20 = super::completion_request_body_for_config(&cfg, &msgs, &[]);
        assert!(body20.get("reasoning_effort").is_none(), "{body20}");
        assert!(body20.get("extra_body").is_none(), "{body20}");

        // Non-Gemini (xAI) keeps top-level reasoning_effort with no extra_body.
        let xai = ModelConfig::from_inputs(ModelInputs {
            provider: "xai",
            api_key: Some("xai-sentinel"),
            base_url: None,
            model: None,
            fast_model: None,
            reasoning_effort: Some("high"),
            max_rounds: None,
            scripted_opt_in: false,
        });
        let xai_body = super::completion_request_body_for_config(&xai, &msgs, &[]);
        assert_eq!(xai_body["reasoning_effort"], "high");
        assert!(xai_body.get("extra_body").is_none(), "{xai_body}");
    }

    #[test]
    fn parse_completion_extracts_gemini_thought_tags_and_preserves_content() {
        let resp = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "<thought>Check provider.rs first.\nLook at extra_body.</thought>\n\nHere is the answer."
                }
            }],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "total_tokens": 150,
                "thoughts_token_count": 30
            }
        });
        let out = super::parse_completion_response(&resp).unwrap();
        assert_eq!(
            out.reasoning.as_deref(),
            Some("Check provider.rs first.\nLook at extra_body.")
        );
        assert_eq!(out.message.content.as_deref(), Some("Here is the answer."));
        assert_eq!(out.usage.unwrap().reasoning_tokens, Some(30));

        // Multiple leading thought blocks on a tool-call round with no prose body.
        let tool_resp = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "<thought>First step.</thought>\n<thought>Second step.</thought>",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "get_regs", "arguments": "{}" },
                        "extra_content": { "google": { "thought_signature": "sig-abc" } }
                    }]
                }
            }]
        });
        let tool_out = super::parse_completion_response(&tool_resp).unwrap();
        assert_eq!(
            tool_out.reasoning.as_deref(),
            Some("First step.\n\nSecond step.")
        );
        assert_eq!(tool_out.message.content, None);
        let calls = super::extract_tool_calls(&tool_out.message);
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0]
                .3
                .as_ref()
                .and_then(|v| v.pointer("/google/thought_signature")),
            Some(&json!("sig-abc"))
        );

        // Mid-prose <thought> mentions and unclosed tags are left intact.
        let literal = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Gemini wraps summaries in <thought>...</thought> tags."
                }
            }]
        });
        let lit_out = super::parse_completion_response(&literal).unwrap();
        assert_eq!(lit_out.reasoning, None);
        assert_eq!(
            lit_out.message.content.as_deref(),
            Some("Gemini wraps summaries in <thought>...</thought> tags.")
        );

        let unclosed = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "<thought>truncated reasoning without closing tag"
                }
            }]
        });
        let unclosed_out = super::parse_completion_response(&unclosed).unwrap();
        assert_eq!(unclosed_out.reasoning, None);
        assert_eq!(
            unclosed_out.message.content.as_deref(),
            Some("<thought>truncated reasoning without closing tag")
        );

        // Structured content parts with thought: true / type: "thought".
        let parts_resp = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": [
                        { "type": "thought", "text": "Inspecting memory map." },
                        { "type": "text", "text": "Done." }
                    ]
                }
            }]
        });
        let parts_out = super::parse_completion_response(&parts_resp).unwrap();
        assert_eq!(
            parts_out.reasoning.as_deref(),
            Some("Inspecting memory map.")
        );
        assert_eq!(parts_out.message.content.as_deref(), Some("Done."));
    }

    #[test]
    fn system_prompt_playbook_covers_identity_and_loop() {
        let p = system_prompt(
            Some("/workspace/projects/demo"),
            Some("demo"),
            Some("c-gnu"),
        );
        assert!(p.contains("agent-native debugger IDE host"));
        assert!(p.contains("not a general coding chatbot"));
        assert!(p.contains("write_memory"));
        assert!(p.contains("Required loop"));
        assert!(p.contains("continue waits at most timeout_ms (default 30000, 30 s)"));
        // #655: resume-then-trigger in one call, and triggers that outlast a stop.
        assert!(p.contains("continue {trigger: {command, timeout_secs}}"));
        assert!(p.contains("must tolerate a stopped"));
        assert!(p.contains("MUST still workspace_write"));
        assert!(p.contains("Do not stop after diagnosing"));
        assert!(p.contains("Active project name: demo."));
        assert!(p.contains("Project toolchain profile: c-gnu."));
        assert!(p.contains("/workspace/projects/demo"));
    }

    #[test]
    fn close_loop_gap_requires_promote_after_write_memory() {
        let tools = vec!["launch".into(), "write_memory".into(), "continue".into()];
        let gap = close_loop_gap(&tools, None).expect("gap");
        assert!(gap.contains("write_memory"));
        assert!(gap.contains("workspace_write"));
        assert!(gap.contains("project"));
    }

    #[test]
    fn close_loop_gap_clear_when_promoted_and_projected() {
        let tools = vec![
            "write_memory".into(),
            "workspace_write".into(),
            "project".into(),
        ];
        assert!(close_loop_gap(&tools, Some(true)).is_none());
    }

    #[test]
    fn close_loop_gap_live_proof_before_promote_order() {
        let tools = vec![
            "launch".into(),
            "workspace_write".into(),
            "write_memory".into(),
            "project".into(),
        ];
        let gap = close_loop_gap(&tools, Some(true)).expect("gap");
        assert!(gap.contains("before write_memory"));
    }

    #[test]
    fn close_loop_gap_launch_promote_without_write_memory() {
        let tools = vec!["launch".into(), "workspace_write".into(), "project".into()];
        let gap = close_loop_gap(&tools, Some(true)).expect("gap");
        assert!(gap.contains("without write_memory"));
    }

    #[test]
    fn system_prompt_requires_live_proof_before_promote() {
        let p = system_prompt(None, None, None);
        assert!(p.contains("Live proof before promote"));
        assert!(p.contains("Hot path after live proof"));
        assert!(p.contains("Skip redundant inspect"));
        assert!(p.contains("multiple independent tool calls"));
    }

    #[test]
    fn hot_path_after_write_memory_before_promote() {
        let tools = vec!["launch".into(), "write_memory".into(), "continue".into()];
        let n = hot_path_after_live_proof(&tools, true).expect("hot path");
        assert!(n.contains("workspace_patch or workspace_write"));
        assert!(n.contains("Host will"));
    }

    #[test]
    fn hot_path_without_a_host_build_asks_the_model_to_build_and_test() {
        let tools = vec!["launch".into(), "write_memory".into(), "terminal".into()];
        let n = hot_path_after_live_proof(&tools, false).expect("hot path");
        assert!(n.contains("workspace_patch or workspace_write"));
        assert!(n.contains("own tests"));
        assert!(n.contains("record_test"));
        assert!(!n.contains("Host will"), "{n}");
        assert!(!n.contains("Do not diagnose"), "{n}");
    }

    #[test]
    fn logic_fixes_verified_by_experiments_are_not_pushed_to_write_memory() {
        let tools: Vec<String> = vec!["launch".into(), "workspace_patch".into()];
        let gap = close_loop_gap(&tools, None).unwrap_or_default();
        assert!(gap.contains("without write_memory"), "{gap}");
        for verify in ["sweep", "record_test", "hit_summary"] {
            let tools: Vec<String> = vec!["launch".into(), verify.into(), "workspace_patch".into()];
            let gap = close_loop_gap(&tools, None).unwrap_or_default();
            assert!(!gap.contains("without write_memory"), "{verify}: {gap}");
            assert!(!super::live_proof_nudge_due(&tools), "{verify}");
        }
        // A test run alone does not exempt a wrong-constant fix from the live proof.
        let tools: Vec<String> = vec![
            "launch".into(),
            "workspace_patch".into(),
            "exec_test".into(),
            "project".into(),
        ];
        assert!(super::live_proof_nudge_due(&tools));
        // A live write already proved it: no reminder either.
        let tools: Vec<String> = vec![
            "attach".into(),
            "write_memory".into(),
            "workspace_patch".into(),
        ];
        assert!(!super::live_proof_nudge_due(&tools));
    }

    #[test]
    fn hot_path_clear_when_promoted_and_projected() {
        let tools = vec![
            "write_memory".into(),
            "workspace_write".into(),
            "project".into(),
        ];
        assert!(hot_path_after_live_proof(&tools, true).is_none());
        assert!(hot_path_after_live_proof(&tools, false).is_none());
    }

    #[test]
    fn parallel_safe_reads_only() {
        assert!(is_parallel_safe_tool("workspace_read"));
        assert!(is_parallel_safe_tool("get_regs"));
        assert!(is_parallel_safe_tool("debug_info_status"));
        assert!(!is_parallel_safe_tool("write_memory"));
        assert!(!is_parallel_safe_tool("workspace_write"));
        assert!(!is_parallel_safe_tool("launch"));
    }

    #[test]
    fn close_loop_gap_when_run_binary_fails_after_promote() {
        let tools = vec![
            "write_memory".into(),
            "workspace_write".into(),
            "exec_build".into(),
            "run_binary".into(),
            "project".into(),
        ];
        let gap = close_loop_gap(&tools, Some(false)).expect("gap");
        assert!(gap.contains("run_binary still fails"));
        assert!(gap.contains("int3"));
    }

    #[test]
    fn pack_workspace_outline_lists_entries() {
        let s = pack_workspace_outline(&[
            ("TASK.md".into(), false),
            ("tests".into(), true),
            ("main.c".into(), false),
        ]);
        assert!(s.contains("TASK.md"));
        assert!(s.contains("tests/"));
        assert!(s.contains("main.c"));
    }

    #[test]
    fn context_pack_keeps_must_slices_under_budget() {
        let mut tree = Vec::new();
        for i in 0..80 {
            tree.push((format!("file{i}.c"), false));
        }
        let long_task = "x".repeat(8_000);
        let pack = build_context_pack(&ContextPackInput {
            project_id: Some("proj-1".into()),
            project_name: Some("demo".into()),
            toolchain: Some("c-gnu".into()),
            workspace_path: Some("/workspace/projects/demo".into()),
            tree,
            task_excerpt: Some(long_task),
            primary_source_path: Some("heisen.c".into()),
            primary_source_excerpt: Some("int main(void) { return 0; }".into()),
            debugger: DebuggerBrief {
                attached: true,
                pid: Some(42),
                stop: Some("breakpoint".into()),
                binary: Some("/workspace/projects/demo/heisen".into()),
            },
            recent_ops: vec![
                BoardOpBrief {
                    tool: "exec_build".into(),
                    ok: true,
                    duration_ms: 120,
                },
                BoardOpBrief {
                    tool: "run_binary".into(),
                    ok: false,
                    duration_ms: 5,
                },
            ],
        });
        assert!(pack.contains("proj-1"));
        assert!(pack.contains("c-gnu"));
        assert!(pack.contains("pid=42"));
        assert!(pack.contains("Recent board ops:"));
        assert!(pack.contains("Primary source"));
        assert!(pack.len() <= CONTEXT_PACK_MAX_CHARS + 32);
        assert!(mechanical_phase(&["launch".into(), "write_memory".into()]));
        assert!(!mechanical_phase(&["launch".into(), "get_regs".into()]));
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn passing_exec_test_after_promote_closes_the_library_fix_loop() {
        let lib = names(&[
            "workspace_read",
            "workspace_write",
            "exec_test",
            VERIFY_PASSED,
            "project",
        ]);
        assert!(fix_loop_closed(&lib, Some(true)));
        assert!(!fix_loop_closed(&lib, Some(false)));
        assert!(!fix_loop_closed(&lib, None));
        assert!(!fix_loop_closed(
            &names(&["workspace_write", "exec_test", VERIFY_PASSED]),
            Some(true)
        ));
        // No exec_test and no live use: still not closed by the host.
        assert!(!fix_loop_closed(
            &names(&["workspace_write", "run_binary", VERIFY_PASSED, "project"]),
            Some(true)
        ));

        let failing = names(&["workspace_write", "exec_test"]);
        let gap = close_loop_gap(&failing, Some(false)).expect("gap");
        assert!(gap.contains("exec_test still fails"), "{gap}");
        let gap = close_loop_gap(&names(&["workspace_write", "exec_test"]), Some(true))
            .expect("project still missing");
        assert!(gap.contains("without project"), "{gap}");
        assert!(close_loop_gap(&lib, Some(true)).is_none());
    }

    #[test]
    fn fix_loop_closes_only_when_project_follows_a_fresh_passing_verify() {
        let closed = |seq: &[&str]| fix_loop_closed(&names(seq), Some(true));
        // Project before the verify: a mid-turn snapshot, not a verified revision.
        assert!(!closed(&[
            "workspace_write",
            "project",
            "exec_test",
            VERIFY_PASSED
        ]));
        // Project only covers an older promote: the latest workspace_write is unverified.
        assert!(!closed(&[
            "workspace_write",
            "exec_test",
            VERIFY_PASSED,
            "project",
            "workspace_write",
        ]));
        // The verify predates the latest promote.
        assert!(!closed(&[
            "workspace_write",
            "exec_test",
            VERIFY_PASSED,
            "workspace_write",
            "project",
        ]));
        // A baseline run before any promote is not a post-promote verify.
        assert!(!closed(&[
            "exec_test",
            VERIFY_PASSED,
            "workspace_write",
            "project"
        ]));
        // Promote, verify, project again after an earlier round: closed.
        assert!(closed(&[
            "workspace_write",
            "project",
            "workspace_write",
            "exec_test",
            VERIFY_PASSED,
            "project",
        ]));
        // Trailing checks after the project do not reopen it.
        assert!(closed(&[
            "workspace_write",
            "exec_test",
            VERIFY_PASSED,
            "project",
            "exec_test",
        ]));
    }

    #[test]
    fn check_and_clippy_passes_never_verify_a_promote() {
        let r = |ok: bool, kind: &str| json!({ "ok": ok, "kind": kind, "exit_code": 0 });
        for kind in ["check", "clippy", "fmt"] {
            assert_eq!(
                post_write_verdict("exec_test", &r(true, kind)),
                None,
                "{kind}"
            );
            assert_eq!(
                post_write_verdict("exec_test", &r(false, kind)),
                Some(false),
                "{kind}"
            );
        }
        assert_eq!(
            post_write_verdict("exec_test", &r(true, "test")),
            Some(true)
        );
        assert_eq!(
            post_write_verdict("exec_test", &json!({ "ok": true, "exit_code": 0 })),
            Some(true),
            "kind defaults to test"
        );
        assert_eq!(
            post_write_verdict("run_binary", &json!({ "ok": true })),
            Some(true)
        );
        assert_eq!(
            post_write_verdict("run_binary", &json!({ "ok": false })),
            Some(false)
        );
        assert_eq!(
            post_write_verdict("exec_build", &json!({ "ok": true })),
            None
        );
        // Without a VERIFY_PASSED mark, a passing check or clippy leaves the loop open.
        assert!(!fix_loop_closed(
            &names(&["workspace_write", "exec_test", "exec_test", "project"]),
            None
        ));
    }

    #[test]
    fn exec_test_verdicts() {
        let r = |ok: bool, kind: &str| json!({ "ok": ok, "kind": kind, "exit_code": 0 });
        assert_eq!(exec_test_verdict(&r(true, "test")), Some(true));
        assert_eq!(exec_test_verdict(&r(true, "clippy")), None);
        assert_eq!(exec_test_verdict(&r(true, "check")), None);
        assert_eq!(exec_test_verdict(&r(false, "clippy")), Some(false));
        assert_eq!(exec_test_verdict(&r(true, "fmt")), None);
        assert_eq!(exec_test_verdict(&r(false, "fmt")), Some(false));
        assert_eq!(exec_test_verdict(&r(false, "test")), Some(false));
        assert_eq!(
            exec_test_verdict(&json!({ "ok": false, "error": "filter must not start with '-'" })),
            None
        );
    }

    #[test]
    fn exec_test_is_a_host_local_tool_with_a_schema_and_prompt_guidance() {
        assert!(is_host_local_tool("exec_test"));
        let schema = host_local_tool_schemas()
            .into_iter()
            .find(|t| t["function"]["name"] == "exec_test")
            .expect("exec_test schema");
        let props = &schema["function"]["parameters"]["properties"];
        for key in [
            "kind",
            "lib",
            "package",
            "filter",
            "skip",
            "features",
            "timeout_secs",
        ] {
            assert!(props.get(key).is_some(), "{key} missing");
        }
        let build = host_local_tool_schemas()
            .into_iter()
            .find(|t| t["function"]["name"] == "exec_build")
            .unwrap();
        for key in [
            "package",
            "lib",
            "locked",
            "release",
            "features",
            "timeout_secs",
        ] {
            assert!(
                build["function"]["parameters"]["properties"]
                    .get(key)
                    .is_some(),
                "exec_build {key} missing"
            );
        }
        let prompt = system_prompt(None, None, Some("rust-stable"));
        assert!(prompt.contains("Library / unit-test repos"));
        assert!(prompt.contains("exec_test kind=fmt, kind=clippy and kind=test"));
    }

    #[test]
    fn host_local_actions_after_promote() {
        let tools = vec!["write_memory".into(), "workspace_write".into()];
        assert_eq!(
            host_local_mechanical_action(&tools, Some(true), true, true),
            Some(HostLocalAction::ProjectOnly)
        );
        assert_eq!(
            host_local_mechanical_action(&tools, None, true, true),
            Some(HostLocalAction::RebuildVerifyProject)
        );
        assert_eq!(
            host_local_mechanical_action(&tools, Some(false), false, true),
            Some(HostLocalAction::VerifyProject)
        );
        let done = vec![
            "write_memory".into(),
            "workspace_write".into(),
            "project".into(),
        ];
        assert!(host_local_mechanical_action(&done, Some(true), true, true).is_none());
        // E6-style: debugger + promote golden → project only (no write_memory).
        let e6 = vec![
            "launch".into(),
            "workspace_write".into(),
            "run_binary".into(),
        ];
        assert_eq!(
            host_local_mechanical_action(&e6, Some(true), true, true),
            Some(HostLocalAction::ProjectOnly)
        );
        // Without golden yet, do not host-rebuild without write_memory.
        assert!(host_local_mechanical_action(&e6, None, true, true).is_none());
        assert!(fix_loop_closed(
            &[
                "write_memory".into(),
                "workspace_write".into(),
                "run_binary".into(),
                VERIFY_PASSED.into(),
                "project".into()
            ],
            Some(true)
        ));
        assert!(!fix_loop_closed(
            &["write_memory".into(), "workspace_write".into()],
            Some(true)
        ));
    }

    fn constraint(id: &str, kind: &str, author: &str, text: &str) -> Constraint {
        Constraint {
            id: format!("{kind}:{id}"),
            key: id.into(),
            kind: kind.into(),
            text: text.into(),
            author: author.into(),
            active: true,
            memory: None,
        }
    }

    fn set(hash: &str, constraints: Vec<Constraint>) -> ConstraintSet {
        ConstraintSet {
            hash: hash.into(),
            constraints,
        }
    }

    #[test]
    fn constraints_section_splits_contracts_and_intents_with_authors() {
        assert_eq!(constraints_section(&ConstraintSet::default()), "");
        let mut retired = constraint("old", "contract", "human", "Old rule");
        retired.active = false;
        let s = constraints_section(&set(
            "h",
            vec![
                constraint("style", "intent", "agent", "Prefer early return"),
                constraint(
                    "public-api",
                    "contract",
                    "human",
                    "Keep sum_array signature",
                ),
                retired,
            ],
        ));
        let contracts = s.find("Contracts (hard rules").unwrap();
        let intents = s.find("Intents (guidance").unwrap();
        let api = s
            .find("- [human contract] public-api: Keep sum_array signature")
            .unwrap();
        let style = s
            .find("- [agent intent] style: Prefer early return")
            .unwrap();
        assert!(contracts < api && api < intents && intents < style, "{s}");
        assert!(!s.contains("Old rule"));
        assert!(!s.contains('\u{2026}') && !s.contains('\u{2014}'));

        let only_intent =
            constraints_section(&set("h", vec![constraint("a", "intent", "human", "x")]));
        assert!(only_intent.contains("Intents") && !only_intent.contains("Contracts"));
    }

    #[test]
    fn constraint_nudge_reports_added_changed_and_retired() {
        let api = constraint("api", "contract", "human", "Keep API");
        let style = constraint("style", "intent", "agent", "Early return");
        let before = set("h1", vec![api.clone(), style.clone()]);
        assert_eq!(
            constraint_change_nudge(Some(&before), &before.clone()),
            None
        );

        let guard = constraint("null-guard", "contract", "human", "Guard NULL before deref");
        let mut api2 = api.clone();
        api2.text = "Keep API and ABI".into();
        let after = set("h2", vec![api2, guard]);
        let nudge = constraint_change_nudge(Some(&before), &after).unwrap();
        assert!(nudge.starts_with("[Human Review - Constraints changed]"));
        let added = nudge.find("Added:\n- [human contract] null-guard").unwrap();
        let changed = nudge
            .find("Changed:\n- [human contract] api: Keep API and ABI")
            .unwrap();
        let retired = nudge
            .find("Retired (no longer applies):\n- [agent intent] style")
            .unwrap();
        assert!(added < changed && changed < retired);
        assert!(nudge.contains("Contracts (hard rules"));

        assert_eq!(
            constraint_change_nudge(None, &ConstraintSet::default()),
            None
        );
        let late = constraint_change_nudge(None, &before).unwrap();
        assert!(late.contains("Added:\n- [human contract] api"));
        let same_rules_new_hash = set("h3", before.constraints.clone());
        assert_eq!(
            constraint_change_nudge(Some(&before), &same_rules_new_hash),
            None
        );
    }

    #[test]
    fn review_feedback_messages_for_reject_and_approve() {
        let (fb, d) = ReviewFeedback::parse(&serde_json::json!({
            "decision": "reject", "revision": 3, "note": "Add NULL guard",
            "hunk_ids": ["a1b2c3d4e5f6", "0f0f0f0f0f0f"], "constraint_id": "contract:null-guard"
        }))
        .unwrap();
        assert_eq!(
            review_feedback_message(&fb, d),
            "[Human Review - Rejected rev 3]\nReason: Add NULL guard\n\
             Hunks flagged: a1b2c3d4e5f6, 0f0f0f0f0f0f\n\
             New constraint: contract:null-guard (now in the active constraint list).\n\
             Revise the source to address this review, verify with run_binary, then call \
             project to propose a new revision."
        );
        let (fb, d) = ReviewFeedback::parse(
            &serde_json::json!({ "decision": "approve", "revision": 4, "note": " ship it " }),
        )
        .unwrap();
        assert_eq!(
            review_feedback_message(&fb, d),
            "[Human Review - Approved rev 4] approved rev 4; stop editing. Note: ship it"
        );
    }

    /// #986: the agent reads flagged and discarded hunks as `path:range (in symbol)` with
    /// their first changed lines, never as bare ids, and a discard tells it not to put
    /// them back.
    #[test]
    fn review_feedback_names_hunks_by_path_and_lines() {
        let hunk = serde_json::json!({
            "id": "a1b2c3d4e5f6", "path": "src/sched.c", "start": 120, "end": 134,
            "symbol": "int pick_slot(int n)",
            "lines": ["-        if (busy) retry();", "+        if (busy) { backoff(); retry(); }"],
            "more_lines": 3,
        });
        let file = serde_json::json!({ "id": "f-0123456789ab", "path": "docs/notes.bin", "whole_file": true });
        let (fb, d) = ReviewFeedback::parse(&serde_json::json!({
            "decision": "discard", "revision": 5, "from_rev": 4, "note": "keep the old retry loop",
            "hunk_ids": ["a1b2c3d4e5f6", "f-0123456789ab"], "hunks": [hunk, file],
        }))
        .unwrap();
        assert_eq!(d, crate::review_client::Decision::Discard);
        let s = review_feedback_message(&fb, d);
        assert!(
            s.starts_with("[Human Review - Discarded 2 changes of rev 4; rev 5 is now proposed]\n"),
            "{s}"
        );
        for want in [
            "Note: keep the old retry loop\n",
            "- src/sched.c:120-134 (in int pick_slot(int n))\n",
            "    -        if (busy) retry();\n",
            "    +        if (busy) { backoff(); retry(); }\n",
            "    (3 more changed lines)\n",
            "- docs/notes.bin: the whole file\n",
            "Do not reintroduce these changes",
            "Rev 5 waits for their review",
        ] {
            assert!(s.contains(want), "{want:?} in {s}");
        }
        assert!(!s.contains("a1b2c3d4e5f6"), "no bare ids: {s}");

        let (fb, d) = ReviewFeedback::parse(&serde_json::json!({
            "decision": "reject", "revision": 3, "note": "Add NULL guard",
            "hunk_ids": ["a1b2c3d4e5f6"], "hunks": [hunk],
        }))
        .unwrap();
        let s = review_feedback_message(&fb, d);
        assert!(
            s.contains("Hunks flagged:\n- src/sched.c:120-134 (in int pick_slot(int n))\n"),
            "{s}"
        );
        assert!(!s.contains("a1b2c3d4e5f6"), "{s}");
    }

    #[test]
    fn parse_completion_reads_nested_reasoning_tokens_and_keeps_wire_shape() {
        let grok_empty = serde_json::json!({
            "choices": [{
                "finish_reason": "stop",
                "message": { "role": "assistant", "content": "" }
            }],
            "usage": {
                "prompt_tokens": 9986,
                "completion_tokens": 0,
                "total_tokens": 10013,
                "completion_tokens_details": { "reasoning_tokens": 27 }
            }
        });
        let out = super::parse_completion_response(&grok_empty).unwrap();
        let usage = out.usage.clone().unwrap();
        assert_eq!(usage.reasoning_tokens, Some(27));
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (9986, 0));
        assert_eq!(out.message.content.as_deref(), Some(""));
        assert_eq!(
            serde_json::to_value(&usage).unwrap()["reasoning_tokens"],
            serde_json::json!(27)
        );

        let plain = super::TokenUsage::from_wire(&serde_json::json!({
            "prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3
        }))
        .unwrap();
        assert_eq!(plain.reasoning_tokens, None);
        let wire = serde_json::to_value(&plain).unwrap();
        assert!(wire.get("reasoning_tokens").is_none(), "{wire}");

        let mut sum = plain.clone();
        sum.accumulate(&plain);
        assert_eq!(sum.reasoning_tokens, None);
        sum.accumulate(&usage);
        assert_eq!(sum.reasoning_tokens, Some(27));
        assert_eq!(sum.total_tokens, 3 + 3 + 10013);
    }

    #[test]
    fn request_body_omits_tools_and_tool_choice_without_tools() {
        let msgs = vec![super::ChatMsg::user("hi".to_string())];
        let bare = super::completion_request_body("grok-4", &msgs, &[], None);
        assert!(bare.get("tools").is_none(), "{bare}");
        assert!(bare.get("tool_choice").is_none(), "{bare}");
        assert!(bare.get("reasoning_effort").is_none(), "{bare}");
        assert_eq!(bare["model"], "grok-4");
        assert_eq!(bare["messages"].as_array().map(Vec::len), Some(1));

        let tool = serde_json::json!({ "type": "function", "function": { "name": "launch" } });
        let with = super::completion_request_body("grok-4", &msgs, &[tool], Some("high"));
        assert_eq!(with["tool_choice"], "auto");
        assert_eq!(with["tools"].as_array().map(Vec::len), Some(1));
        assert_eq!(with["reasoning_effort"], "high");
    }

    #[test]
    fn empty_reply_error_names_finish_reason_and_reasoning_tokens() {
        assert_eq!(
            super::empty_reply_error("stop", Some(27)),
            "Model returned an empty reply (finish_reason=stop, reasoning_tokens=27)"
        );
        assert_eq!(
            super::empty_reply_error("length", None),
            "Model returned an empty reply (finish_reason=length, reasoning_tokens=unknown)"
        );
        assert!(super::EMPTY_REPLY_NUDGE.is_ascii());
    }

    #[test]
    fn parse_completion_extracts_reasoning_content_fallback_and_usage() {
        let with_reasoning_content = serde_json::json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "role": "assistant",
                    "content": "fixed the loop",
                    "reasoning_content": "checked bounds first"
                }
            }],
            "usage": {
                "prompt_tokens": 120,
                "completion_tokens": 45,
                "total_tokens": 165
            }
        });
        let out = super::parse_completion_response(&with_reasoning_content).unwrap();
        assert_eq!(out.message.content.as_deref(), Some("fixed the loop"));
        assert_eq!(out.reasoning.as_deref(), Some("checked bounds first"));
        assert_eq!(
            out.usage,
            Some(super::TokenUsage {
                prompt_tokens: 120,
                completion_tokens: 45,
                total_tokens: 165,
                reasoning_tokens: None,
                cached_tokens: None,
            })
        );

        let with_reasoning_alias = serde_json::json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "role": "assistant",
                    "content": "done",
                    "reasoning": "fallback field"
                }
            }]
        });
        let out2 = super::parse_completion_response(&with_reasoning_alias).unwrap();
        assert_eq!(out2.reasoning.as_deref(), Some("fallback field"));
        assert_eq!(out2.usage, None);

        let legacy_step: super::ScriptStep =
            serde_json::from_value(serde_json::json!({ "text": "hello" })).unwrap();
        assert_eq!(legacy_step.text.as_deref(), Some("hello"));
        assert_eq!(legacy_step.thinking, None);
        assert_eq!(legacy_step.delay_ms, None);
        assert_eq!(legacy_step.usage, None);
    }

    #[test]
    fn workspace_patch_is_classified_as_workspace_write_in_provider_policy() {
        assert!(super::is_workspace_tool("workspace_patch"));
        assert!(super::is_workspace_write_tool("workspace_patch"));
        assert!(super::is_workspace_write_tool("workspace_write"));
        assert!(!super::is_workspace_write_tool("workspace_read"));
        assert!(!super::is_parallel_safe_tool("workspace_patch"));

        let closed: Vec<String> = [
            "workspace_read",
            "workspace_patch",
            "exec_test",
            super::VERIFY_PASSED,
            "project",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert!(super::fix_loop_closed(&closed, Some(true)));
        assert_eq!(super::close_loop_gap(&closed, Some(true)), None);

        // Without VERIFY_PASSED after workspace_patch, loop is NOT closed.
        let unverified: Vec<String> = ["workspace_read", "workspace_patch", "exec_test", "project"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(!super::fix_loop_closed(&unverified, Some(true)));

        // A later workspace_patch after VERIFY_PASSED re-opens the loop.
        let patched_after_verify: Vec<String> = [
            "workspace_patch",
            "exec_test",
            super::VERIFY_PASSED,
            "workspace_patch",
            "project",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert!(!super::fix_loop_closed(&patched_after_verify, Some(true)));

        let no_project: Vec<String> = ["workspace_patch", "exec_test"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(super::close_loop_gap(&no_project, Some(true)).is_some());
    }

    #[test]
    fn oversized_list_result_keeps_whole_items_and_counts_the_rest() {
        let frames: Vec<String> = (0..32)
            .map(|i| format!("#{i} 0x55d0c0de{i:04x} array_construct+0x101 (py/objarray.c:164)"))
            .collect();
        let payload = serde_json::json!({ "pid": 7, "frames": frames, "end": "max_frames" });
        let out = super::truncate_tool_content(&payload, 1_500);
        assert!(out.len() <= 1_500, "{out}");
        let back: serde_json::Value = serde_json::from_str(&out).expect("still valid JSON");
        let kept = back["frames"].as_array().unwrap().len();
        assert!(kept > 0 && kept < 32, "{out}");
        assert_eq!(back["frames_omitted"], 32 - kept);
        assert_eq!(back["end"], "max_frames");
    }

    #[test]
    fn real_mcp_wrappers_shrink_their_payload_list() {
        // The shape control's mcp.rs returns: pretty text plus structuredContent.
        let frames: Vec<String> = (0..64)
            .map(|i| format!("#{i} 0x55d0c0de{i:04x} array_construct+0x101 (py/objarray.c:164)"))
            .collect();
        let body = serde_json::json!({ "pid": 7, "frames": frames, "end": "max_frames" });
        let wrapped = serde_json::json!({
            "content": [{ "type": "text", "text": serde_json::to_string_pretty(&body).unwrap() }],
            "structuredContent": body,
            "isError": false,
        });
        for max in [1_500, 2_000, 4_000] {
            let out = super::truncate_tool_content(&wrapped, max);
            assert!(out.len() <= max, "{out}");
            let back: serde_json::Value = serde_json::from_str(&out).expect("valid JSON");
            let kept = back["frames"].as_array().unwrap().len();
            assert!(kept > 0, "{out}");
            assert_eq!(back["frames_omitted"], 64 - kept);
            assert_eq!(back["pid"], 7);
            assert!(
                back.get("content").is_none(),
                "duplicate text dropped: {out}"
            );
        }
        // Text-only wrappers parse their text; isError survives.
        let text_only = serde_json::json!({
            "content": [{ "type": "text", "text": serde_json::to_string(&body).unwrap() }],
            "isError": true,
        });
        let back: serde_json::Value =
            serde_json::from_str(&super::truncate_tool_content(&text_only, 2_000)).unwrap();
        assert_eq!(back["isError"], true);
        assert!(back["frames_omitted"].as_u64().unwrap() > 0);
        // Plain-text and array results keep their (cut) text instead of an empty list.
        let plain = serde_json::json!({
            "content": [{ "type": "text", "text": "line of build output
        ".repeat(400) }],
            "isError": false,
        });
        let out = super::truncate_tool_content(&plain, 1_500);
        assert!(out.starts_with("line of build output"), "{out}");
        assert!(out.ends_with("…(truncated)") && out.len() < 1_600, "{out}");
        let array = serde_json::json!({
            "content": [{ "type": "text", "text": serde_json::to_string(&frames).unwrap() }],
        });
        let out = super::truncate_tool_content(&array, 1_500);
        assert!(out.starts_with("[\"#0 0x55d0c0de"), "{out}");
        // A tool's own `_omitted` count is added to, not replaced.
        let pre = serde_json::json!({ "frames": frames, "frames_omitted": 10 });
        let back: serde_json::Value =
            serde_json::from_str(&super::truncate_tool_content(&pre, 1_500)).unwrap();
        let kept = back["frames"].as_array().unwrap().len() as u64;
        assert_eq!(back["frames_omitted"].as_u64(), Some(10 + 64 - kept));
    }

    /// A `disassemble` result shaped like control's (symbols_view.rs): every instruction in
    /// `[addr, addr + bytes)`, `next_addr_hex` at the end of the decoded range (#669).
    fn fake_disassemble(addr: u64, bytes: u64) -> serde_json::Value {
        // Variable-length instructions, 1..=7 bytes, starting at 0x1000.
        let mut rows = Vec::new();
        let (mut a, mut n) = (0x1000u64, 0u64);
        while a < 0x1000 + 4_000 {
            let len = 1 + n % 7;
            if a >= addr && a < addr + bytes {
                rows.push(serde_json::json!({
                    "addr_hex": format!("0x{a:x}"),
                    "bytes": "90".repeat(len as usize),
                    "text": format!("mov rax, qword ptr [rbp - 0x{n:x}]"),
                    "at": format!("Builtins_InterpreterEntryTrampoline+0x{:x}", a - 0x1000),
                }));
            }
            a += len;
            n += 1;
        }
        let next = rows
            .last()
            .map(|r| {
                let a = u64::from_str_radix(&r["addr_hex"].as_str().unwrap()[2..], 16).unwrap();
                a + r["bytes"].as_str().unwrap().len() as u64 / 2
            })
            .unwrap_or(addr);
        let body = serde_json::json!({
            "pid": 42,
            "addr_hex": format!("0x{addr:x}"),
            "count": rows.len(),
            "instructions": rows,
            "next_addr_hex": format!("0x{next:x}"),
            "masked_breakpoints": 0,
            "truncated_at_unreadable": false,
            "note": "Breakpoint bytes are shown as the original instruction.",
        });
        serde_json::json!({
            "content": [{ "type": "text", "text": serde_json::to_string_pretty(&body).unwrap() }],
            "structuredContent": body,
            "isError": false,
        })
    }

    /// The payload the model reads: `structuredContent` when the wrapper fit whole.
    fn model_view(out: &str) -> serde_json::Value {
        let v: serde_json::Value = serde_json::from_str(out).unwrap();
        v.get("structuredContent").cloned().unwrap_or(v)
    }

    #[test]
    fn trimmed_disassemble_pages_from_the_first_omitted_instruction() {
        let all: Vec<String> = fake_disassemble(0x1000, 4_000)["structuredContent"]["instructions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["addr_hex"].as_str().unwrap().to_string())
            .collect();
        for cap in [
            super::TOOL_RESULT_MAX_CHARS_MECHANICAL,
            super::TOOL_RESULT_MAX_CHARS_DIAGNOSE,
        ] {
            assert_eq!(super::tool_result_max_chars("disassemble", false), 4_000);
            let (mut addr, mut seen, mut trimmed_pages) = (0x1000u64, Vec::new(), 0);
            while addr < 0x1000 + 4_000 {
                let raw = fake_disassemble(addr, 512);
                let out = super::truncate_tool_result("disassemble", &raw, cap);
                assert!(out.len() <= cap, "{out}");
                let page = model_view(&out);
                let rows = page["instructions"].as_array().unwrap();
                assert!(!rows.is_empty(), "{out}");
                seen.extend(
                    rows.iter()
                        .map(|r| r["addr_hex"].as_str().unwrap().to_string()),
                );
                if page["instructions_omitted"].as_u64().unwrap_or(0) > 0 {
                    trimmed_pages += 1;
                    assert_eq!(page["next_addr_note"], "trimmed for size; continue here");
                } else {
                    assert!(page.get("next_addr_note").is_none(), "{out}");
                }
                let next = page["next_addr_hex"].as_str().unwrap();
                addr = u64::from_str_radix(&next[2..], 16).unwrap();
            }
            assert!(trimmed_pages > 0, "512 bytes must exceed the {cap} cap");
            assert_eq!(seen, all, "every instruction exactly once at cap {cap}");
        }
    }

    #[test]
    fn trimmed_continuation_is_rewritten_only_for_its_tool() {
        let raw = fake_disassemble(0x1000, 512);
        let page: serde_json::Value =
            serde_json::from_str(&super::truncate_tool_result("disassemble", &raw, 1_500)).unwrap();
        let kept = page["instructions"].as_array().unwrap().len();
        let first_omitted = &raw["structuredContent"]["instructions"][kept]["addr_hex"];
        assert_eq!(&page["next_addr_hex"], first_omitted);
        assert!(page.get("next_addr").is_none(), "no numeric twin: {page}");
        // Another tool, or no tool name, keeps the field the tool reported.
        for tool in ["", "read_memory"] {
            let other: serde_json::Value =
                serde_json::from_str(&super::truncate_tool_result(tool, &raw, 1_500)).unwrap();
            assert_eq!(
                other["next_addr_hex"],
                raw["structuredContent"]["next_addr_hex"]
            );
            assert!(other.get("next_addr_note").is_none());
        }
        // Nothing trimmed: the tool's own continuation stands.
        let small = fake_disassemble(0x1000, 16);
        let page = model_view(&super::truncate_tool_result("disassemble", &small, 4_000));
        assert_eq!(
            page["next_addr_hex"],
            small["structuredContent"]["next_addr_hex"]
        );
        assert!(page.get("next_addr_note").is_none());
    }

    #[test]
    fn truncation_never_splits_a_multibyte_char() {
        let payload = serde_json::json!({ "text": "é".repeat(100) });
        for max in 1..60 {
            let out = super::truncate_tool_content(&payload, max);
            assert!(out.len() <= max, "{max}: {out}");
            if max >= super::TRUNCATED_MARKER.len() {
                assert!(out.ends_with(super::TRUNCATED_MARKER), "{out}");
            }
        }
    }

    #[test]
    fn whole_string_cut_keeps_its_marker_inside_max() {
        let payload = serde_json::json!({ "text": "x".repeat(5_000) });
        let wrapped = serde_json::json!({
            "content": [{ "type": "text", "text": "y".repeat(5_000) }],
            "isError": false,
        });
        for v in [&payload, &wrapped] {
            for max in [0, 1, 13, 14, 15, 100, 4_000] {
                let out = super::truncate_tool_content(v, max);
                assert!(out.len() <= max, "{max}: {} bytes", out.len());
                if max >= super::TRUNCATED_MARKER.len() {
                    assert!(out.ends_with(super::TRUNCATED_MARKER), "{out}");
                }
            }
        }
        // Exactly at the limit, nothing is cut.
        let exact = serde_json::to_string(&payload).unwrap();
        assert_eq!(
            super::truncate_tool_content(&payload, exact.len()),
            exact.as_str()
        );
    }

    /// A `disassemble` MCP result over `rows` (each `{addr_hex, text}`), with `extra` fields.
    fn disassemble_of(
        rows: &[serde_json::Value],
        next: &str,
        extra: serde_json::Value,
    ) -> serde_json::Value {
        let mut body = serde_json::json!({
            "pid": 42,
            "count": rows.len(),
            "instructions": rows,
            "next_addr_hex": next,
        });
        for (k, v) in extra.as_object().unwrap() {
            body[k] = v.clone();
        }
        serde_json::json!({
            "content": [{ "type": "text", "text": serde_json::to_string_pretty(&body).unwrap() }],
            "structuredContent": body,
            "isError": false,
        })
    }

    /// A 4-byte instruction row at `addr` with `text_len` bytes of text.
    fn row(addr: u64, text_len: usize) -> serde_json::Value {
        serde_json::json!({
            "addr_hex": format!("0x{addr:x}"),
            "bytes": "0f 1f 40 00",
            "text": "x".repeat(text_len),
        })
    }

    #[test]
    fn oversized_first_row_pages_past_it() {
        // #690: five rows at 0x1000, the first with a 5 KB `source`, at the 1500 cap.
        let mut rows: Vec<_> = (0..5u64)
            .map(|i| {
                serde_json::json!({
                    "addr_hex": format!("0x{:x}", 0x1000 + 3 * i),
                    "bytes": "48 89 e5",
                    "text": "mov rbp, rsp",
                })
            })
            .collect();
        rows[0]["source"] = serde_json::json!("s".repeat(5_000));
        let raw = disassemble_of(&rows, "0x100f", serde_json::json!({}));
        let out = super::truncate_tool_result("disassemble", &raw, 1_500);
        assert!(out.len() <= 1_500);
        let page: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(page["instructions"], serde_json::json!([]));
        assert_eq!(page["instructions_omitted"], 5);
        // Past the row just asked for, not back at it, and the note says it was skipped.
        assert_eq!(page["next_addr_hex"], "0x1003", "{page}");
        assert_eq!(page["next_addr_note"], super::note_skipped("0x1000"));
        // The next page starts there and shows the rest.
        let raw = disassemble_of(&rows[1..], "0x100f", serde_json::json!({}));
        let page = model_view(&super::truncate_tool_result("disassemble", &raw, 1_500));
        assert_eq!(page["instructions"].as_array().unwrap().len(), 4);
        assert_eq!(page["next_addr_hex"], "0x100f");
    }

    #[test]
    fn oversized_first_row_still_says_where_to_resume() {
        let rows = [row(0x1000, 3_000), row(0x1004, 10), row(0x1008, 10)];
        let skipped = super::note_skipped("0x1000");
        // The other fields fit: an empty list that resumes past the first row.
        let raw = disassemble_of(&rows, "0x100c", serde_json::json!({}));
        let out = super::truncate_tool_result("disassemble", &raw, 1_500);
        assert!(out.len() <= 1_500);
        let page: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(page["instructions"], serde_json::json!([]));
        assert_eq!(page["instructions_omitted"], 3);
        assert_eq!(page["next_addr_hex"], "0x1004");
        assert_eq!(page["next_addr_note"], skipped);
        assert_eq!(page["pid"], 42);

        // A big non-list field too: only the scalar fields stay, and the continuation.
        let blob = serde_json::json!({ "blob": { "data": "z".repeat(3_000) }, "isError": false });
        let raw = disassemble_of(&rows, "0x100c", blob.clone());
        let out = super::truncate_tool_result("disassemble", &raw, 1_500);
        assert!(out.len() <= 1_500);
        let page: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(page.get("blob").is_none(), "{page}");
        assert_eq!(page["instructions"], serde_json::json!([]));
        assert_eq!(page["instructions_omitted"], 3);
        assert_eq!(page["next_addr_hex"], "0x1004");
        assert_eq!(page["next_addr_note"], skipped);
        assert_eq!(page["count"], 3);

        // Beside only the scalar fields, the rows that fit are kept, not skipped.
        let small = [row(0x1000, 10), row(0x1004, 10), row(0x1008, 3_000)];
        let raw = disassemble_of(&small, "0x100c", blob);
        let page: serde_json::Value =
            serde_json::from_str(&super::truncate_tool_result("disassemble", &raw, 1_500)).unwrap();
        assert!(page.get("blob").is_none(), "{page}");
        assert_eq!(page["instructions"].as_array().unwrap().len(), 2, "{page}");
        assert_eq!(page["next_addr_hex"], "0x1008");
        assert_eq!(page["next_addr_note"], super::NOTE_TRIMMED);

        // A scalar field over the cap as well: cut text ending with the resume line.
        let big = serde_json::json!({ "note": "n".repeat(3_000) });
        let raw = disassemble_of(&rows, "0x100c", big);
        let tail = "…(truncated)\nskipped 0x1000, over the size limit\ncontinue at 0x1004";
        for max in [1_500, tail.len() + 7, tail.len()] {
            let out = super::truncate_tool_result("disassemble", &raw, max);
            assert!(out.len() <= max, "{max}: {out}");
            assert!(out.ends_with(tail), "{out}");
        }
        // Too small for the resume line: the marker alone, still within `max`.
        let out = super::truncate_tool_result("disassemble", &raw, tail.len() - 1);
        assert!(
            out.len() < tail.len() && out.ends_with(super::TRUNCATED_MARKER),
            "{out}"
        );
        let out = super::truncate_tool_result("disassemble", &raw, 20);
        assert!(
            out.len() <= 20 && out.ends_with(super::TRUNCATED_MARKER),
            "{out}"
        );
        // Other tools keep the plain char cut.
        let out = super::truncate_tool_result("read_memory", &raw, 1_500);
        assert!(
            out.len() <= 1_500 && out.ends_with(super::TRUNCATED_MARKER),
            "{out}"
        );
    }

    /// A `maps` row `[start, end)` with `path`, as the control plane writes it.
    fn map_row(start: u64, end: u64, path: &str) -> serde_json::Value {
        serde_json::json!({
            "start": start,
            "end": end,
            "start_hex": format!("0x{start:x}"),
            "end_hex": format!("0x{end:x}"),
            "perms": "rw-p",
            "path": path,
        })
    }

    /// A `maps` MCP result: the rows of `all` that end past `from`, as `maps {from}` returns
    /// them, with `total`, and `extra` fields.
    fn maps_from(
        all: &[serde_json::Value],
        from: u64,
        extra: serde_json::Value,
    ) -> serde_json::Value {
        let rows: Vec<_> = all
            .iter()
            .filter(|r| r["end"].as_u64().unwrap() > from)
            .cloned()
            .collect();
        let mut body = serde_json::json!({ "maps": rows, "total": all.len() });
        for (k, v) in extra.as_object().unwrap() {
            body[k] = v.clone();
        }
        serde_json::json!({
            "content": [{ "type": "text", "text": serde_json::to_string_pretty(&body).unwrap() }],
            "structuredContent": body,
            "isError": false,
        })
    }

    fn hex_addr(v: &serde_json::Value) -> u64 {
        super::parse_addr_hex(v.as_str().unwrap()).unwrap()
    }

    /// #670: a `maps` result over 2000 small regions, trimmed at either cap, pages on with
    /// `next_addr_hex` passed back as `from`: every row exactly once, in order.
    #[test]
    fn trimmed_maps_pages_from_the_first_omitted_row() {
        let all: Vec<_> = (0..2000u64)
            .map(|i| {
                let start = 0x7f00_0000_0000 + i * 0x2000;
                map_row(start, start + 0x1000, "")
            })
            .collect();
        assert_eq!(super::tool_result_max_chars("maps", false), 4_000);
        for cap in [
            super::TOOL_RESULT_MAX_CHARS_MECHANICAL,
            super::TOOL_RESULT_MAX_CHARS_DIAGNOSE,
        ] {
            let (mut from, mut seen, mut pages) = (0u64, Vec::new(), 0);
            loop {
                let out = super::truncate_tool_result(
                    "maps",
                    &maps_from(&all, from, serde_json::json!({})),
                    cap,
                );
                assert!(out.len() <= cap, "{out}");
                let page = model_view(&out);
                assert_eq!(page["total"], 2000, "{out}");
                let rows = page["maps"].as_array().unwrap();
                seen.extend(rows.iter().map(|r| r["start"].as_u64().unwrap()));
                pages += 1;
                let Some(next) = page.get("next_addr_hex") else {
                    // The last page lost only the MCP wrapper's duplicate, if anything.
                    assert_eq!(page["maps_omitted"].as_u64().unwrap_or(0), 0, "{out}");
                    break;
                };
                assert!(!rows.is_empty(), "{out}");
                assert_eq!(page["next_addr_note"], super::NOTE_TRIMMED, "{out}");
                assert_eq!(
                    page["maps_omitted"].as_u64().unwrap() as usize,
                    all.len() - seen.len(),
                    "{out}"
                );
                from = hex_addr(next);
            }
            let want: Vec<u64> = all.iter().map(|r| r["start"].as_u64().unwrap()).collect();
            assert_eq!(seen, want, "every row exactly once at cap {cap}");
            assert!(pages > 10, "2000 rows need many pages at cap {cap}");
        }
        // Another tool keeps no continuation of its own.
        let other = model_view(&super::truncate_tool_result(
            "read_memory",
            &maps_from(&all, 0, serde_json::json!({})),
            4_000,
        ));
        assert!(other.get("next_addr_hex").is_none(), "{other}");
    }

    /// #670 with #690: a `maps` row too big for the cap (a long path) is skipped, and the
    /// continuation points at its end, so paging makes progress.
    #[test]
    fn oversized_first_maps_row_pages_past_it() {
        let all = [
            map_row(0x1000, 0x3000, &"p".repeat(5_000)),
            map_row(0x3000, 0x4000, "/lib/a.so"),
            map_row(0x5000, 0x6000, "[heap]"),
        ];
        let out =
            super::truncate_tool_result("maps", &maps_from(&all, 0, serde_json::json!({})), 4_000);
        assert!(out.len() <= 4_000);
        let page = model_view(&out);
        assert_eq!(page["maps"], serde_json::json!([]), "{page}");
        assert_eq!(page["maps_omitted"], 3);
        assert_eq!(page["total"], 3);
        assert_eq!(page["next_addr_hex"], "0x3000", "{page}");
        assert_eq!(page["next_addr_note"], super::note_skipped("0x1000"));
        // From there the rest fit, with no continuation left.
        let next = maps_from(
            &all,
            hex_addr(&page["next_addr_hex"]),
            serde_json::json!({}),
        );
        let page = model_view(&super::truncate_tool_result("maps", &next, 4_000));
        assert_eq!(page["maps"].as_array().unwrap().len(), 2, "{page}");
        assert!(page.get("next_addr_hex").is_none(), "{page}");

        // A scalar field over the cap too: cut text says where to resume.
        let big = maps_from(&all, 0, serde_json::json!({ "note": "n".repeat(5_000) }));
        let out = super::truncate_tool_result("maps", &big, 1_500);
        assert!(out.len() <= 1_500, "{out}");
        assert!(
            out.ends_with("…(truncated)\nskipped 0x1000, over the size limit\ncontinue at 0x3000"),
            "{out}"
        );

        // An end not past the start gives no usable length: no continuation.
        let bad = [map_row(0x3000, 0x3000, &"p".repeat(5_000))];
        let page = model_view(&super::truncate_tool_result(
            "maps",
            &maps_from(&bad, 0, serde_json::json!({})),
            4_000,
        ));
        assert!(page.get("next_addr_hex").is_none(), "{page}");
        assert_eq!(page["next_addr_note"], super::NOTE_NONE_FIT_NO_LENGTH);
    }

    #[test]
    fn first_omitted_row_without_an_address_drops_the_continuation() {
        // Rows from the fourth on have no address.
        let mut rows: Vec<_> = (0..40u64).map(|i| row(0x1000 + 4 * i, 60)).collect();
        for r in &mut rows[3..] {
            r.as_object_mut().unwrap().remove("addr_hex");
        }
        let raw = disassemble_of(&rows, "0x10a0", serde_json::json!({}));
        let out = super::truncate_tool_result("disassemble", &raw, 1_000);
        assert!(out.len() <= 1_000);
        let page: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(
            page["instructions"].as_array().unwrap().len() >= 3,
            "{page}"
        );
        assert!(
            page.get("next_addr_hex").is_none(),
            "stale continuation: {page}"
        );
        assert_eq!(page["next_addr_note"], super::NOTE_UNKNOWN);

        // The skeleton and the cut text do the same when the first row has no address.
        let mut big = rows[3..].to_vec();
        big[0]["text"] = serde_json::json!("x".repeat(3_000));
        let raw = disassemble_of(&big, "0x10a0", serde_json::json!({}));
        let page: serde_json::Value =
            serde_json::from_str(&super::truncate_tool_result("disassemble", &raw, 1_500)).unwrap();
        assert!(
            page.get("next_addr_hex").is_none(),
            "stale continuation: {page}"
        );
        assert_eq!(page["next_addr_note"], super::NOTE_NONE_FIT_NO_ADDR);
        let raw = disassemble_of(
            &big,
            "0x10a0",
            serde_json::json!({ "note": "n".repeat(3_000) }),
        );
        let out = super::truncate_tool_result("disassemble", &raw, 1_500);
        assert!(out.len() <= 1_500);
        assert!(out.ends_with("…(truncated)\ncontinuation unknown"), "{out}");
    }

    #[test]
    fn oversized_first_row_without_a_length_drops_the_continuation() {
        // An address but no usable `bytes`: resuming at the row would repeat this page, and
        // there is no way past it, so the continuation is removed rather than kept (#690).
        for bytes in [None, Some(""), Some("zz"), Some("0f 1")] {
            let mut first = row(0x1000, 3_000);
            match bytes {
                Some(b) => first["bytes"] = serde_json::json!(b),
                None => {
                    first.as_object_mut().unwrap().remove("bytes");
                }
            }
            let rows = [first, row(0x1004, 10)];
            let raw = disassemble_of(&rows, "0x1008", serde_json::json!({}));
            let page: serde_json::Value =
                serde_json::from_str(&super::truncate_tool_result("disassemble", &raw, 1_500))
                    .unwrap();
            assert!(page.get("next_addr_hex").is_none(), "{bytes:?}: {page}");
            assert_eq!(page["next_addr_note"], super::NOTE_NONE_FIT_NO_LENGTH);
            let raw = disassemble_of(
                &rows,
                "0x1008",
                serde_json::json!({ "note": "n".repeat(3_000) }),
            );
            let out = super::truncate_tool_result("disassemble", &raw, 1_500);
            assert!(out.ends_with("…(truncated)\ncontinuation unknown"), "{out}");
        }
    }

    #[test]
    fn note_does_not_trim_rows_that_fit() {
        // Rows far smaller than the continuation note it would add.
        let rows: Vec<_> = (0..10u64)
            .map(|i| serde_json::json!({ "addr_hex": format!("0x{:x}", 0x10 + i) }))
            .collect();
        let raw = disassemble_of(&rows, "0x1a", serde_json::json!({}));
        let mut all = raw["structuredContent"].clone();
        all["instructions_omitted"] = serde_json::json!(0);
        let all = serde_json::to_string(&all).unwrap();
        assert!(serde_json::to_string(&raw).unwrap().len() > all.len());
        // Every row fits without the note, though one fewer row with it does not.
        let out = super::truncate_tool_result("disassemble", &raw, all.len());
        assert_eq!(out, all);
        // One byte less: the longest prefix whose note fits.
        let out = super::truncate_tool_result("disassemble", &raw, all.len() - 1);
        let page: serde_json::Value = serde_json::from_str(&out).unwrap();
        let kept = page["instructions"].as_array().unwrap().len();
        assert!(kept < 10 && out.len() < all.len(), "{out}");
        assert_eq!(page["next_addr_hex"], rows[kept]["addr_hex"]);
    }

    /// Where paging resumes past `r` when it is skipped: its address plus its length, when
    /// `bytes` is one or more space-separated two-digit hex bytes.
    fn skip_to(r: &serde_json::Value) -> Option<u64> {
        let addr = super::parse_addr_hex(r.get("addr_hex")?.as_str()?)?;
        let bytes: Vec<&str> = r.get("bytes")?.as_str()?.split(' ').collect();
        let ok = |b: &&str| b.len() == 2 && b.bytes().all(|c| c.is_ascii_hexdigit());
        (!bytes.is_empty() && bytes.iter().all(ok)).then(|| addr + bytes.len() as u64)
    }

    /// Cut text `out` of the `disassemble` payload `page`: how many leading rows it shows
    /// whole, and the line after the marker. Panics unless the text before the marker is a
    /// prefix of `page` serialized.
    fn cut_rows_shown(out: &str, page: &serde_json::Value) -> (usize, String) {
        let (prefix, resume) = out.rsplit_once(super::TRUNCATED_MARKER).expect(out);
        let full = serde_json::to_string(page).unwrap();
        assert!(full.starts_with(prefix), "not a prefix of the page: {out}");
        let shown = row_ends(page)
            .iter()
            .take_while(|&&end| end <= prefix.len())
            .count();
        (shown, resume.to_string())
    }

    /// The byte just past each row of `page` in its serialized JSON.
    fn row_ends(page: &serde_json::Value) -> Vec<usize> {
        let full = serde_json::to_string(page).unwrap();
        let list = "\"instructions\":[";
        let mut end = full.find(list).unwrap() + list.len();
        let rows = page["instructions"].as_array().unwrap().iter();
        rows.enumerate()
            .map(|(i, r)| {
                end += usize::from(i > 0) + r.to_string().len();
                end
            })
            .collect()
    }

    /// Cut text of `page` in `cap` bytes that shows its leading `shown` rows whole shows as
    /// many as fit: for every larger count, the rows up to it and the marker with its own
    /// resume line are over `cap` (#708, mutation M10).
    fn assert_cut_shows_most_rows(page: &serde_json::Value, shown: usize, cap: usize) {
        let ends = row_ends(page);
        for more in shown + 1..=ends.len() {
            let tail = super::TRUNCATED_MARKER.len() + expected_resume(page, more, cap).len();
            assert!(
                ends[more - 1] + tail > cap,
                "cut shows {shown} rows, but {more} fit in {cap}"
            );
        }
    }

    /// The line after cut text of `page` in `cap` bytes that shows its leading `shown` rows
    /// whole. A skipped first row that would fit alone, with the marker and the line past
    /// it, is "no room left for it" rather than "over the size limit" (#708).
    fn expected_resume(page: &serde_json::Value, shown: usize, cap: usize) -> String {
        let rows = page["instructions"].as_array().unwrap();
        let hex = |v: &serde_json::Value| v.as_str().map(|h| format!("\ncontinue at {h}"));
        let line = if shown == 0 {
            skip_to(&rows[0]).map(|next| {
                let resume = format!("\ncontinue at 0x{next:x}");
                let alone = rows[0].to_string().len() + super::TRUNCATED_MARKER.len();
                let why = if alone + resume.len() <= cap {
                    "no room left for it"
                } else {
                    "over the size limit"
                };
                format!(
                    "\nskipped {}, {why}{resume}",
                    rows[0]["addr_hex"].as_str().unwrap()
                )
            })
        } else {
            match rows.get(shown) {
                Some(r) => hex(&r["addr_hex"]),
                None => hex(&page["next_addr_hex"]),
            }
        };
        line.unwrap_or_else(|| "\ncontinuation unknown".into())
    }

    /// `page` with only its scalar fields and its leading `kept` rows, continuation set as
    /// the host sets it: the smallest page that could show those rows.
    fn skeleton(page: &serde_json::Value, kept: usize) -> String {
        use serde_json::{json, Value};
        let rows = page["instructions"].as_array().unwrap();
        let earlier = page["instructions_omitted"].as_u64().unwrap_or(0);
        let mut out: serde_json::Map<String, Value> = page
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, v)| !(v.is_array() || v.is_object()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        out.insert("instructions".into(), json!(rows[..kept]));
        out.insert(
            "instructions_omitted".into(),
            json!(earlier + (rows.len() - kept) as u64),
        );
        if kept < rows.len() {
            let (next, note) = match (kept, skip_to(&rows[0])) {
                (0, Some(next)) => (
                    Some(json!(format!("0x{next:x}"))),
                    super::note_skipped(rows[0]["addr_hex"].as_str().unwrap()),
                ),
                (0, None) => (None, super::NOTE_NONE_FIT_NO_LENGTH.to_string()),
                _ => (
                    Some(rows[kept]["addr_hex"].clone()),
                    super::NOTE_TRIMMED.to_string(),
                ),
            };
            match next {
                Some(next) => out.insert("next_addr_hex".into(), next),
                None => out.remove("next_addr_hex"),
            };
            out.insert("next_addr_note".into(), json!(note));
        }
        serde_json::to_string(&out).unwrap()
    }

    #[test]
    fn cut_text_resumes_past_the_rows_it_shows() {
        use serde_json::json;
        // #700: keys are sorted, so the rows come before a `note` over the cap and the cut
        // text shows them. They are not skipped, and paging resumes past them.
        let rows: Vec<_> = (0..3u64)
            .map(|i| json!({ "addr_hex": format!("0x{:x}", 0x1000 + i), "bytes": "90" }))
            .collect();
        let note = json!({ "note": "n".repeat(3_000) });
        let raw = disassemble_of(&rows, "0x1003", note.clone());
        let page = &raw["structuredContent"];
        let out = super::truncate_tool_result("disassemble", &raw, 1_500);
        assert!(out.len() <= 1_500);
        assert_eq!(
            cut_rows_shown(&out, page),
            (3, "\ncontinue at 0x1003".to_string())
        );
        assert!(!out.contains("skipped"), "{out}");

        // At every cap the line after the cut matches the rows the text shows whole.
        let rows: Vec<_> = (0..6u64).map(|i| row(0x1000 + 4 * i, 150)).collect();
        let raw = disassemble_of(&rows, "0x1018", note);
        let page = &raw["structuredContent"];
        let mut seen = std::collections::BTreeSet::new();
        for cap in (80..1_500).step_by(7) {
            let out = super::truncate_tool_result("disassemble", &raw, cap);
            assert!(out.len() <= cap, "{cap}: {out}");
            let (shown, resume) = cut_rows_shown(&out, page);
            assert_eq!(resume, expected_resume(page, shown, cap), "{cap}: {out}");
            assert_cut_shows_most_rows(page, shown, cap);
            seen.insert(shown);
        }
        assert_eq!(seen.len(), 7, "{seen:?}");
    }

    #[test]
    fn cut_never_shows_a_row_it_resumes_at() {
        use serde_json::json;
        // #708: where the next address is longer than the last shown row's, the line for
        // one more row is longer, so the cut can end just past a row it does not count. It
        // must end before that row: the line resumes at it, so showing it whole would page
        // it twice. Addresses cross a hex-digit boundary, or the tool's own continuation is
        // longer than the rows' addresses.
        let note = json!({ "note": "n".repeat(3_000) });
        let one_byte = |addr: u64| json!({ "addr_hex": format!("0x{addr:x}"), "bytes": "90" });
        let cases = [
            ([0xffe, 0xfff, 0x1000].map(one_byte).to_vec(), "0x1001"),
            ([0xfffe, 0xffff].map(one_byte).to_vec(), "0x10000"),
            ([0x1000, 0x1001].map(one_byte).to_vec(), "0x7ffff7a3c000"),
        ];
        for (rows, next) in cases {
            let raw = disassemble_of(&rows, next, note.clone());
            let page = &raw["structuredContent"];
            let ends = row_ends(page);
            let mut boundary = 0;
            for cap in super::TRUNCATED_MARKER.len()..ends[rows.len() - 1] + 40 {
                let out = super::truncate_tool_result("disassemble", &raw, cap);
                assert!(out.len() <= cap, "{cap}: {out}");
                let Some((prefix, _)) = out.rsplit_once(super::TRUNCATED_MARKER) else {
                    continue;
                };
                if !out.ends_with(super::TRUNCATED_MARKER) || cap >= RESUME_FITS {
                    let (shown, resume) = cut_rows_shown(&out, page);
                    assert_eq!(resume, expected_resume(page, shown, cap), "{cap}: {out}");
                    assert_cut_shows_most_rows(page, shown, cap);
                }
                // A cap where the cut stops one byte short of the next row because that
                // row's line is longer: the case the guard is for.
                let (shown, _) = cut_rows_shown(&out, page);
                if shown > 0
                    && shown < rows.len()
                    && prefix.len() + 1 == ends[shown]
                    && expected_resume(page, shown + 1, cap).len()
                        > expected_resume(page, shown, cap).len()
                {
                    boundary += 1;
                }
            }
            assert!(boundary > 0, "{next}: no cap ends one byte short of a row");
        }
    }

    #[test]
    fn small_first_row_behind_a_big_earlier_field_is_not_over_the_limit() {
        use serde_json::json;
        // #708: a scalar over the cap that sorts before the list keeps the cut text from
        // reaching the rows, so the first is skipped though it would fit alone. The line
        // says there was no room for it, not that it is over the size limit, and paging
        // still covers every row once.
        let rows: Vec<_> = (0..3u64).map(|i| row(0x1000 + 4 * i, 10)).collect();
        let big = json!({ "a_big": "a".repeat(3_000) });
        let (mut from, mut skipped) = (0, Vec::new());
        while from < rows.len() {
            let raw = disassemble_of(&rows[from..], "0x100c", big.clone());
            let out = super::truncate_tool_result("disassemble", &raw, 1_500);
            assert!(out.len() <= 1_500);
            let hex = rows[from]["addr_hex"].as_str().unwrap();
            let past = skip_to(&rows[from]).unwrap();
            let tail =
                format!("…(truncated)\nskipped {hex}, no room left for it\ncontinue at 0x{past:x}");
            assert!(out.ends_with(&tail), "{out}");
            skipped.push(hex.to_string());
            from += 1;
        }
        assert_eq!(skipped, ["0x1000", "0x1004", "0x1008"]);

        // A row too big for the cap on its own is still over the size limit.
        let rows = [row(0x1000, 3_000), row(0x1004, 10)];
        let raw = disassemble_of(&rows, "0x1008", big);
        let out = super::truncate_tool_result("disassemble", &raw, 1_500);
        assert!(
            out.ends_with("\nskipped 0x1000, over the size limit\ncontinue at 0x1004"),
            "{out}"
        );
        assert_eq!(super::SKIP_NO_ROOM.len(), super::SKIP_OVER_LIMIT.len());
    }

    #[test]
    fn resume_line_room_for_64_bit_addresses() {
        use serde_json::json;
        // #708: the longest resume line, with 16-digit addresses, and the marker take 93
        // bytes: from that cap up the cut text says where to resume, under it it may not.
        let first = json!({
            "addr_hex": "0xffffffffffffff00",
            "bytes": "90 90 90 90",
            "text": "x".repeat(3_000),
        });
        let rows = [first, row(0xffff_ffff_ffff_ff04, 10)];
        let raw = disassemble_of(
            &rows,
            "0xffffffffffffff08",
            json!({ "note": "n".repeat(3_000) }),
        );
        let tail = "…(truncated)\nskipped 0xffffffffffffff00, over the size limit\ncontinue at 0xffffffffffffff04";
        assert_eq!(tail.len(), RESUME_FITS);
        for cap in [RESUME_FITS, RESUME_FITS + 1, 1_500] {
            let out = super::truncate_tool_result("disassemble", &raw, cap);
            assert!(out.len() <= cap && out.ends_with(tail), "{cap}: {out}");
        }
        let out = super::truncate_tool_result("disassemble", &raw, RESUME_FITS - 1);
        assert!(
            out.len() < RESUME_FITS && out.ends_with(super::TRUNCATED_MARKER),
            "{out}"
        );
    }

    /// Every cap at or above this fits the marker and the longest resume line, for
    /// addresses of up to 16 hex digits (see [`super::truncate_tool_result`]).
    const RESUME_FITS: usize = 93;

    #[test]
    fn object_field_is_dropped_before_a_row_is_skipped() {
        use serde_json::json;
        // #700: a row that fits beside the scalar fields is shown, not skipped to keep an
        // object field it does not fit beside.
        let blob = json!({ "blob": { "d": "z".repeat(800) } });
        let rows = [row(0x1000, 600), row(0x1004, 1_000)];
        let raw = disassemble_of(&rows, "0x1008", blob.clone());
        let out = super::truncate_tool_result("disassemble", &raw, 1_500);
        assert!(out.len() <= 1_500);
        let page: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(page.get("blob").is_none(), "{page}");
        assert_eq!(page["instructions"], json!([rows[0]]), "{page}");
        assert_eq!(page["next_addr_hex"], "0x1004");
        assert_eq!(page["next_addr_note"], super::NOTE_TRIMMED);

        // A row over the cap on its own is skipped, and the object stays beside the skip.
        let rows = [row(0x1000, 3_000), row(0x1004, 10)];
        let raw = disassemble_of(&rows, "0x1008", blob.clone());
        let out = super::truncate_tool_result("disassemble", &raw, 1_500);
        assert!(out.len() <= 1_500);
        let page: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(page["blob"], blob["blob"], "{page}");
        assert_eq!(page["instructions"], json!([]));
        assert_eq!(page["next_addr_hex"], "0x1004");
        assert_eq!(page["next_addr_note"], super::note_skipped("0x1000"));
    }

    #[test]
    fn one_row_is_kept_where_the_skip_note_does_not_fit() {
        // The skip note is longer than these rows, so one row and the short note fit where
        // the empty list and the skip note do not: the row is shown, not cut away.
        let rows: Vec<_> = (0..10u64)
            .map(|i| serde_json::json!({ "addr_hex": format!("0x{:x}", 0x10 + i), "bytes": "90" }))
            .collect();
        let raw = disassemble_of(&rows, "0x1a", serde_json::json!({}));
        let page = &raw["structuredContent"];
        let one = skeleton(page, 1);
        assert!(skeleton(page, 0).len() > one.len());
        assert_eq!(
            super::truncate_tool_result("disassemble", &raw, one.len()),
            one
        );
    }

    #[test]
    fn oversized_first_row_without_a_usable_address_says_so() {
        use serde_json::json;
        // A fine length but no address to add it to: the note blames the address (#700).
        for addr in [
            Some(json!("0X1000")),
            Some(json!("1000")),
            Some(json!("0x+1000")),
            Some(json!("0x")),
            Some(json!(4096)),
            None,
        ] {
            let mut first = row(0x1000, 3_000);
            match &addr {
                Some(a) => first["addr_hex"] = a.clone(),
                None => {
                    first.as_object_mut().unwrap().remove("addr_hex");
                }
            }
            let rows = [first, row(0x1004, 10)];
            let raw = disassemble_of(&rows, "0x1008", json!({}));
            let page: serde_json::Value =
                serde_json::from_str(&super::truncate_tool_result("disassemble", &raw, 1_500))
                    .unwrap();
            assert!(page.get("next_addr_hex").is_none(), "{addr:?}: {page}");
            assert_eq!(
                page["next_addr_note"],
                super::NOTE_NONE_FIT_NO_ADDR,
                "{addr:?}"
            );
            let raw = disassemble_of(&rows, "0x1008", json!({ "note": "n".repeat(3_000) }));
            let out = super::truncate_tool_result("disassemble", &raw, 1_500);
            assert!(out.ends_with("…(truncated)\ncontinuation unknown"), "{out}");
        }
        assert_eq!(super::parse_addr_hex("0x1000"), Some(0x1000));
        assert_eq!(super::parse_addr_hex("0xffffffffffffffff"), Some(u64::MAX));
        for bad in [
            "0x+1000",
            "0x-1",
            "0X1000",
            "1000",
            "0x",
            "0x 10",
            "0x1_000",
            "0x10000000000000000",
        ] {
            assert_eq!(super::parse_addr_hex(bad), None, "{bad}");
        }
    }

    /// Tiny xorshift so the property test needs no extra dependency.
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n.max(1)
        }
    }

    #[test]
    fn truncation_property_fits_max_and_pages_every_row_once() {
        use serde_json::{json, Value};
        let addr_of =
            |r: &Value| u64::from_str_radix(&r["addr_hex"].as_str().unwrap()[2..], 16).unwrap();
        // Cut text of a page: no row fits beside even the scalar fields alone (#700), the
        // line after the marker resumes past the rows the text shows whole, and it shows
        // as many as fit (#708). Returns how many it shows.
        let check_cut = |out: &str, page: &Value, cap: usize| {
            // Each row past the first adds more than the continuation changes by, so a
            // page with more rows is only bigger: checking none and one covers them all.
            let rows = page["instructions"].as_array().unwrap().len();
            for kept in 0..=rows.min(1) {
                let fit = skeleton(page, kept);
                assert!(fit.len() > cap, "cut, but {kept} rows fit in {cap}: {fit}");
            }
            let (shown, resume) = cut_rows_shown(out, page);
            assert_eq!(resume, expected_resume(page, shown, cap), "{cap}: {out}");
            assert_cut_shows_most_rows(page, shown, cap);
            shown
        };
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let (mut trims, mut skips, mut cuts, mut cut_shows, mut unknown) = (0, 0, 0, 0, 0);
        let (mut cut_shows_all, mut no_room, mut long_addrs) = (0, 0, 0);
        for _ in 0..400 {
            // A listing of rows with random sizes and random extra fields, some text
            // multibyte, now and then a `source` too big for a small cap, and now and then
            // `bytes` that give no length: empty, an odd digit count, or not hex. It starts
            // at a short address, just under a hex-digit boundary, at a typical 64-bit
            // library address, or with 16 digits (#708).
            let n = rng.below(60) as usize;
            let start = match rng.below(5) {
                0 => 0x1000,
                1 => 0x1000 - rng.below(200),
                2 => 0x7fff_f7a3_c000 + rng.below(0x1000),
                3 => 0x1_0000_0000_0000 - rng.below(200),
                _ => 0xffff_ffff_ffff_0000 + rng.below(0x1000),
            };
            if start > 0xffff_ffff {
                long_addrs += 1;
            }
            let mut addr = start;
            let universe: Vec<Value> = (0..n)
                .map(|_| {
                    let unit = if rng.below(3) == 0 { "é" } else { "x" };
                    let len = 1 + rng.below(15);
                    let bytes = match rng.below(24) {
                        0 | 1 => String::new(),
                        2 => "9".into(),
                        3 => "zz".into(),
                        4 => "90 9".into(),
                        _ => vec!["90"; len as usize].join(" "),
                    };
                    let mut r = json!({
                        "addr_hex": format!("0x{addr:x}"),
                        "bytes": bytes,
                        "text": unit.repeat(rng.below(120) as usize),
                    });
                    if rng.below(2) == 0 {
                        r["at"] = json!(format!("f{}+0x{:x}", rng.below(1_000), rng.below(4_096)));
                    }
                    if rng.below(5) == 0 {
                        r["source"] = json!(unit.repeat(rng.below(3_000) as usize));
                    }
                    addr += len;
                    r
                })
                .collect();
            let end = addr;
            let per_page = 1 + rng.below(40) as usize;
            // The page the tool returns from `from`: at most `per_page` rows.
            let page_at = |from: u64, extra: &Value| {
                let start = universe
                    .iter()
                    .position(|r| addr_of(r) >= from)
                    .unwrap_or(n);
                let stop = (start + per_page).min(n);
                let next = universe.get(stop).map_or(end, addr_of);
                disassemble_of(
                    &universe[start..stop],
                    &format!("0x{next:x}"),
                    extra.clone(),
                )
            };
            let extra = match rng.below(6) {
                0 => json!({}),
                1 => json!({ "note": "é".repeat(rng.below(2_000) as usize) }),
                2 => json!({ "blob": { "d": "z".repeat(rng.below(2_000) as usize) } }),
                3 => json!({ "instructions_omitted": rng.below(5), "masked_breakpoints": 1 }),
                // Sorts before the list, so cut text can end before the first row (#708).
                4 => json!({ "a_big": "a".repeat(rng.below(2_000) as usize) }),
                _ => json!({ "note": "n".repeat(rng.below(200) as usize), "isError": false }),
            };

            // Any cap, any tool: never over `max`, and once the marker fits, valid JSON or
            // cut text ending with the marker; a paged list also says where to resume.
            let raw = page_at(start, &extra);
            let cap = rng.below(3_000) as usize;
            for tool in ["disassemble", "", "read_memory"] {
                let out = super::truncate_tool_result(tool, &raw, cap);
                assert!(out.len() <= cap, "{tool} {cap}: {} bytes", out.len());
                if serde_json::from_str::<Value>(&out).is_ok() {
                    continue;
                }
                let marker = out.ends_with(super::TRUNCATED_MARKER);
                if tool == "disassemble" && n > 0 && cap >= super::TRUNCATED_MARKER.len() {
                    // Under `RESUME_FITS` the resume line may not fit: the marker alone.
                    if cap >= RESUME_FITS || !marker {
                        check_cut(&out, &raw["structuredContent"], cap);
                    }
                } else if cap >= super::TRUNCATED_MARKER.len() {
                    assert!(marker, "{tool} {cap}: {out}");
                }
            }

            // Paging at any cap that fits the resume line, small enough that one row may
            // not fit: every row is shown or announced as skipped, exactly once, in order.
            // A row with no length that does not fit is announced as a dead end instead;
            // paging goes on from the row after it.
            let cap = if rng.below(3) == 0 {
                RESUME_FITS + rng.below(400) as usize
            } else {
                RESUME_FITS + rng.below(4_000) as usize
            };
            let earlier = extra["instructions_omitted"].as_u64().unwrap_or(0);
            let (mut from, mut pos, mut calls) = (start, 0usize, 0usize);
            while from < end {
                calls += 1;
                assert!(calls <= n, "paging made no progress at 0x{from:x}");
                let raw = page_at(from, &extra);
                let page = &raw["structuredContent"];
                let rows = (n - pos).min(per_page);
                let out = super::truncate_tool_result("disassemble", &raw, cap);
                assert!(out.len() <= cap, "{cap}: {} bytes", out.len());
                let first = &universe[pos];
                let next = match serde_json::from_str::<Value>(&out) {
                    Ok(v) => {
                        let shown_page = v.get("structuredContent").cloned().unwrap_or(v);
                        let shown = shown_page["instructions"].as_array().unwrap();
                        let k = shown.len();
                        assert_eq!(shown[..], universe[pos..pos + k], "{out}");
                        let next = shown_page["next_addr_hex"].as_str();
                        let next = next.map(|h| u64::from_str_radix(&h[2..], 16).unwrap());
                        let note = shown_page.get("next_addr_note");
                        // When every row fits beside the tool's fields, none is trimmed.
                        let mut all = page.clone();
                        all["instructions_omitted"] = json!(earlier);
                        if serde_json::to_string(&all).unwrap().len() <= cap {
                            assert_eq!(k, rows, "trimmed a page that fits: {out}");
                        }
                        if k == rows {
                            assert!(note.is_none(), "{out}");
                            assert_eq!(next, Some(universe.get(pos + k).map_or(end, addr_of)));
                            pos += k;
                            next
                        } else {
                            // The first row left out could not have fit: one more row adds
                            // its own length and a comma, and the continuation changes by
                            // a few bytes at most.
                            let omitted = &universe[pos + k];
                            let row_len = serde_json::to_string(omitted).unwrap().len();
                            assert!(out.len() + row_len + 1 + 8 > cap, "{cap}: {out}");
                            assert_eq!(
                                shown_page["instructions_omitted"].as_u64(),
                                Some(earlier + (rows - k) as u64),
                                "{out}"
                            );
                            if k == 0 {
                                // Not even beside the scalar fields alone (#700).
                                let one = skeleton(page, 1);
                                assert!(one.len() > cap, "skipped a row that fits: {one}");
                                let hex = first["addr_hex"].as_str().unwrap();
                                pos += 1;
                                match skip_to(first) {
                                    Some(past) => {
                                        skips += 1;
                                        let skipped = json!(super::note_skipped(hex));
                                        assert_eq!(note, Some(&skipped), "{out}");
                                        assert_eq!(next, Some(past), "{out}");
                                    }
                                    None => {
                                        unknown += 1;
                                        let dead = json!(super::NOTE_NONE_FIT_NO_LENGTH);
                                        assert_eq!(note, Some(&dead), "{out}");
                                        assert_eq!(next, None, "{out}");
                                    }
                                }
                                next
                            } else {
                                trims += 1;
                                assert_eq!(note, Some(&json!(super::NOTE_TRIMMED)));
                                assert_eq!(next, Some(addr_of(omitted)), "{out}");
                                pos += k;
                                next
                            }
                        }
                    }
                    Err(_) => {
                        // Not even the scalar fields fit: cut text, resuming past the rows
                        // it shows whole, or past the first row when it shows none.
                        cuts += 1;
                        let shown = check_cut(&out, page, cap);
                        if out.contains(
                            ", no room left for it
",
                        ) {
                            no_room += 1;
                        }
                        if shown == rows {
                            cut_shows_all += 1;
                        }
                        if shown == 0 {
                            pos += 1;
                            let past = skip_to(first);
                            if past.is_none() {
                                unknown += 1;
                            }
                            past
                        } else {
                            cut_shows += 1;
                            pos += shown;
                            Some(universe.get(pos).map_or(end, addr_of))
                        }
                    }
                };
                match next {
                    Some(next) => {
                        assert!(next > from, "no progress at 0x{from:x}");
                        assert_eq!(next, universe.get(pos).map_or(end, addr_of));
                        from = next;
                    }
                    // A dead end, said so: go on from the row after the one with no length.
                    None => from = universe.get(pos).map_or(end, addr_of),
                }
            }
            assert_eq!(pos, n, "per_page {per_page}, cap {cap}");
        }
        // The fallbacks are exercised, not just the plain trim.
        let counts = [
            trims,
            skips,
            cuts,
            cut_shows,
            unknown,
            cut_shows_all,
            no_room,
            long_addrs,
        ];
        assert!(counts.iter().all(|&c| c > 0), "{counts:?}");
    }

    #[test]
    fn ranged_workspace_read_is_not_truncated_at_4k_diagnose_cap() {
        let long_content = "x".repeat(12_000);
        let payload = serde_json::json!({
            "ok": true,
            "path": "src/large.rs",
            "start_line": 500,
            "end_line": 650,
            "total_lines": 1200,
            "truncated": true,
            "content": long_content,
        });
        let cap = super::tool_result_max_chars("workspace_read", false);
        assert!(cap > super::TOOL_RESULT_MAX_CHARS_DIAGNOSE);
        let serialized = super::truncate_tool_content(&payload, cap);
        assert!(serialized.len() > 12_000);
        assert!(!serialized.ends_with("(truncated)"));
    }

    #[test]
    fn chat_completions_timeout_covers_a_long_reasoning_round() {
        assert_eq!(
            super::CHAT_COMPLETIONS_TIMEOUT,
            std::time::Duration::from_secs(600)
        );
        assert_eq!(super::CHAT_COMPLETION_ATTEMPTS, 3);
    }

    /// Answers each connection with one canned response and records the request head.
    async fn canned_server(
        status: &'static str,
        body: &'static str,
    ) -> (String, std::sync::Arc<std::sync::Mutex<String>>) {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let seen = Arc::new(Mutex::new(String::new()));
        let log = Arc::clone(&seen);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                *log.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).into_owned();
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        (format!("http://{addr}/v1"), seen)
    }

    #[tokio::test]
    async fn model_test_calls_the_provider_and_shows_its_error() {
        let (base, seen) = canned_server(
            "200 OK",
            r#"{"data":[{"id":"grok-4.7"},{"id":"grok-3-mini"}]}"#,
        )
        .await;
        let url = super::models_url(&base);
        assert!(url.ends_with("/v1/models"), "{url}");
        let view = super::live_test_report(json!({}), &url, SENTINEL, "grok-4.7").await;
        assert_eq!(view["ok"], true, "{view}");
        assert_eq!(view["http_status"], 200);
        assert!(view["message"].as_str().unwrap().contains("lists grok-4.7"));
        let head = seen.lock().unwrap().clone();
        assert!(head.starts_with("GET /v1/models"), "{head}");
        assert!(
            head.contains(&format!("Bearer {SENTINEL}")),
            "the key is sent"
        );

        // Gemini lists `models/<id>`.
        let view = super::live_test_report(json!({}), &url, SENTINEL, "grok-3-mini").await;
        assert!(view["message"]
            .as_str()
            .unwrap()
            .contains("lists grok-3-mini"));
        let view = super::live_test_report(json!({}), &url, SENTINEL, "grok-9").await;
        assert_eq!(view["ok"], true);
        assert!(
            view["message"].as_str().unwrap().contains("has no grok-9"),
            "{view}"
        );

        let (base, _) = canned_server(
            "402 Payment Required",
            r#"{"code":"x","error":"personal-team-blocked:spending-limit"}"#,
        )
        .await;
        let view =
            super::live_test_report(json!({}), &super::models_url(&base), SENTINEL, "m").await;
        assert_eq!(view["ok"], false);
        assert_eq!(view["http_status"], 402);
        let msg = view["message"].as_str().unwrap();
        assert!(msg.contains("billing"), "{msg}");
        assert!(msg.contains("spending-limit"), "{msg}");

        // A website at the base URL answers 200, but not with a model list.
        let (base, _) = canned_server("200 OK", "<html><h1>Welcome to nginx!</h1></html>").await;
        let view =
            super::live_test_report(json!({}), &super::models_url(&base), SENTINEL, "m").await;
        assert_eq!(view["ok"], false, "{view}");
        assert!(view["message"]
            .as_str()
            .unwrap()
            .contains("not with a model list"));
        let (base, _) = canned_server("200 OK", r#"{"status":"ok"}"#).await;
        let view =
            super::live_test_report(json!({}), &super::models_url(&base), SENTINEL, "m").await;
        assert_eq!(view["ok"], false, "{view}");
        let (base, _) = canned_server(
            "200 OK",
            r#"{"models":[{"name":"models/gemini-2.5-flash"}]}"#,
        )
        .await;
        let view = super::live_test_report(
            json!({}),
            &super::models_url(&base),
            SENTINEL,
            "gemini-2.5-flash",
        )
        .await;
        assert!(
            view["message"]
                .as_str()
                .unwrap()
                .contains("lists gemini-2.5-flash"),
            "{view}"
        );

        // A password in the base URL never reaches the report.
        let view = super::live_test_report(
            json!({}),
            "http://user:hunter2pw@127.0.0.1:9/v1/models",
            SENTINEL,
            "m",
        )
        .await;
        assert_eq!(view["ok"], false);
        assert!(!view.to_string().contains("hunter2pw"), "{view}");

        // A provider that echoes the key never gets it into the report.
        let (base, _) = canned_server(
            "401 Unauthorized",
            r#"{"error":{"message":"Incorrect API key provided: sk-sentinel-do-not-leak"}}"#,
        )
        .await;
        let view =
            super::live_test_report(json!({}), &super::models_url(&base), SENTINEL, "m").await;
        assert_eq!(view["ok"], false);
        let msg = view["message"].as_str().unwrap();
        assert!(msg.contains("rejected the key"), "{msg}");
        assert!(!view.to_string().contains(SENTINEL), "{view}");
    }

    #[test]
    fn only_a_live_provider_with_a_key_is_called() {
        let cfg = xai_from_env_key();
        let (url, _, model) = cfg.live_test_target().unwrap();
        assert!(url.ends_with("/models"), "{url}");
        assert_eq!(model, cfg.model);
        let mut cleared = cfg;
        let _ = apply_key_body(&mut cleared, &mut json!({"clear": true}));
        assert!(cleared.live_test_target().is_none());
        // Stub and scripted make no call, even with a key set.
        for kind in [super::ProviderKind::Stub, super::ProviderKind::Scripted] {
            let mut keyed = xai_from_env_key();
            keyed.kind = kind;
            assert!(keyed.api_key.is_some());
            assert!(keyed.live_test_target().is_none(), "{kind:?}");
        }
        assert_eq!(
            super::models_url("https://generativelanguage.googleapis.com/v1beta"),
            "https://generativelanguage.googleapis.com/v1beta/openai/models"
        );
    }

    #[tokio::test]
    async fn chat_completions_retries_when_the_provider_sends_no_status() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&hits);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                seen.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    use tokio::io::AsyncReadExt;
                    let mut buf = [0u8; 2048];
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_millis(50),
                        sock.read(&mut buf),
                    )
                    .await;
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                });
            }
        });
        let url = format!("http://{addr}/chat/completions");
        let err = super::post_chat_completion(
            &url,
            SENTINEL,
            &json!({ "model": "grok-4.7" }),
            std::time::Duration::from_millis(200),
            3,
        )
        .await
        .expect_err("a silent server must fail");
        let text = format!("{err:#}");
        assert!(text.contains("timed out after 3 attempts"), "{text}");
        assert!(text.contains(&url), "{text}");
        assert!(!text.contains(SENTINEL), "{text}");
        assert_eq!(hits.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn chat_completions_does_not_retry_an_http_status() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&hits);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                seen.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let body = b"nope";
                    let head = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                });
            }
        });
        let url = format!("http://{addr}/chat/completions");
        let err = super::post_chat_completion(
            &url,
            SENTINEL,
            &json!({ "model": "grok-4.7" }),
            std::time::Duration::from_secs(2),
            3,
        )
        .await
        .expect_err("400 must fail");
        let text = format!("{err:#}");
        assert!(text.contains("HTTP 400"), "{text}");
        assert!(text.contains("nope"), "{text}");
        assert!(!text.contains(SENTINEL), "{text}");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }
}
