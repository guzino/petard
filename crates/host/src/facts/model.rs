// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Facts DTOs served on `GET /facts` (snake_case JSON, shared contract with the UI).

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FactKind {
    Guideline,
    Rule,
    Command,
    Skill,
    /// Project documentation (`README.md`, root `*.md`, `docs/**`): shown and offered to the
    /// agent on request, never injected in full.
    Doc,
}

impl FactKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Guideline => "guideline",
            Self::Rule => "rule",
            Self::Command => "command",
            Self::Skill => "skill",
            Self::Doc => "doc",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Agents,
    Claude,
    Cursor,
    CursorLegacy,
    Copilot,
    Windsurf,
    Cline,
    Gemini,
    Vscode,
    Petard,
    /// Repository documentation outside any agent tool's convention.
    Docs,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agents => "agents",
            Self::Claude => "claude",
            Self::Cursor => "cursor",
            Self::CursorLegacy => "cursor_legacy",
            Self::Copilot => "copilot",
            Self::Windsurf => "windsurf",
            Self::Cline => "cline",
            Self::Gemini => "gemini",
            Self::Vscode => "vscode",
            Self::Petard => "petard",
            Self::Docs => "docs",
        }
    }
}

/// `p1` = parsed and injectable in v1; `p2` = detected and shown, plain text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    P1,
    P2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkMode {
    /// Repo file indexed and edited in place.
    Linked,
    /// Native `.petard/{guidelines,rules,commands,skills}` item.
    Petard,
    /// `.petard/` copy of a repo file (`imported_from`, `source_diverged`).
    Copied,
    /// Found on disk but not linked yet (listed under `detected`).
    Detected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyMode {
    Always,
    AutoGlob,
    AgentRequested,
    Manual,
    /// Nested `AGENTS.md` / `CLAUDE.md`: attaches for paths under `scope_dir`.
    PathScoped,
    /// Commands: expanded only when invoked.
    OnInvoke,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EnabledSource {
    Default,
    Override,
    /// Clone / GitHub project whose repo rules are not trusted yet.
    Untrusted,
    NotLinked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Diagnostic {
    pub severity: Severity,
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

impl Diagnostic {
    fn new(severity: Severity, code: &str, message: impl Into<String>, line: Option<u32>) -> Self {
        Self {
            severity,
            code: code.into(),
            message: message.into(),
            line,
        }
    }
    pub fn info(code: &str, message: impl Into<String>, line: Option<u32>) -> Self {
        Self::new(Severity::Info, code, message, line)
    }
    pub fn warn(code: &str, message: impl Into<String>, line: Option<u32>) -> Self {
        Self::new(Severity::Warn, code, message, line)
    }
    pub fn error(code: &str, message: impl Into<String>, line: Option<u32>) -> Self {
        Self::new(Severity::Error, code, message, line)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuleMeta {
    pub apply_mode: ApplyMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub globs: Vec<String>,
    /// Walked repo files matched by `globs` (`None` when there are no globs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_files_count: Option<u32>,
    /// Exact source text of frontmatter keys Petard does not interpret.
    pub extra_frontmatter: String,
    pub extra_frontmatter_preserved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommandMeta {
    /// `/slug` as typed in the composer.
    pub invocation: String,
    /// `/<origin>:<slug>`; always accepted, and the only form when `/slug` collides with a
    /// built-in composer command.
    pub namespaced_invocation: String,
    pub collides_with_builtin: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
    pub extra_frontmatter: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FactItem {
    /// `<kind>:<origin>:<rel_path>`; percent-encode it in URL path segments.
    pub id: String,
    pub kind: FactKind,
    pub title: String,
    pub slug: String,
    pub rel_path: String,
    pub origin: Origin,
    pub tier: Tier,
    pub link_mode: LinkMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imported_from: Option<String>,
    pub source_diverged: bool,
    pub read_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only_reason: Option<String>,
    pub enabled: bool,
    pub enabled_source: EnabledSource,
    pub apply_mode: ApplyMode,
    /// Lower sorts earlier (stronger) in the compiled prompt.
    pub precedence: i32,
    /// Opaque content tag (`fnv64:<16 hex>`); compare for equality only.
    pub etag: String,
    pub modified_unix: u64,
    pub size_bytes: u64,
    pub token_estimate: u32,
    pub has_bom: bool,
    pub line_ending: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_meta: Option<RuleMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_meta: Option<CommandMeta>,
    pub imports: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duplicate_of: Option<String>,
    /// Markdown after the frontmatter. Omitted in list responses above 8 KiB.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// Whole file text (BOM stripped). Omitted in list responses above 8 KiB.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_text: Option<String>,
    pub body_omitted: bool,
    pub warnings: Vec<Diagnostic>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DetectedFile {
    pub id: String,
    pub rel_path: String,
    pub suggested_kind: FactKind,
    pub origin: Origin,
    pub tier: Tier,
    pub size_bytes: u64,
    pub preview_line: String,
    pub ignored: bool,
}

/// External MCP server from a repo config (`.cursor/mcp.json`, ...). Secret-looking values
/// are redacted; a person may start a stdio one (#165).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpServerEntry {
    pub id: String,
    pub name: String,
    pub rel_path: String,
    pub origin: Origin,
    pub transport: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    pub args: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Environment variable names only; values are never sent.
    pub env_keys: Vec<String>,
    pub health: &'static str,
    /// What would run, as `mcp_ext::Spec::fingerprint` (empty when it cannot start). A
    /// start request must carry it, so a person approves the config they saw (#165).
    pub fingerprint: String,
}

/// How the always-on items fit the compiled prompt budget (see `compile.rs`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BudgetReport {
    pub cap_chars: u32,
    pub item_cap_chars: u32,
    /// Chars of the always-on item blocks that made it into the prompt.
    pub always_chars: u32,
    pub included_ids: Vec<String>,
    /// Always-on items left out (over budget or over the per-item cap); the agent can
    /// still load them with `facts_read`.
    pub demoted_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct FactsIndex {
    pub project_id: String,
    pub project_root: String,
    pub scan_epoch: u64,
    pub scanned_at_unix: u64,
    /// Hash of everything that changes the compiled prompt (content, enablement, order).
    pub index_hash: String,
    /// False for clone / GitHub projects until the repo rules are trusted.
    pub trusted: bool,
    pub items: Vec<FactItem>,
    pub detected: Vec<DetectedFile>,
    /// Full items behind `detected`, for `GET /facts/items/{id}`; never listed.
    #[serde(skip)]
    pub detected_items: Vec<FactItem>,
    /// Filled per response from the tool catalog (`tools.rs`); empty in the cached index.
    pub tools: Vec<serde_json::Value>,
    /// Tools detached in `facts.json` (locked core tools never appear), sorted.
    pub detached_tools: Vec<String>,
    pub mcp_servers: Vec<McpServerEntry>,
    pub budget: BudgetReport,
    pub warnings: Vec<Diagnostic>,
}
