// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Client DTOs, filter predicates, and fixture loader for the Facts tab.
//!
//! Field names match `crates/host/src/facts/model.rs` (H1) and Section 6 of
//! `docs/facts-refactor-plan.md` so live `GET /api/facts` and `GET /api/facts/items/{id}`
//! payloads deserialize directly with zero translation layer.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn default_true() -> bool {
    true
}

fn default_cap_chars() -> usize {
    16_000
}

/// Canonical backend item kind. Per D7, `Skill` is grouped under Commands in the UI
/// with an explicit `Skill` badge while keeping its distinct backend kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactKind {
    #[default]
    Guideline,
    Rule,
    Command,
    Skill,
    /// Project documentation (README, root Markdown, `docs/`), linked automatically and
    /// offered to the agent on request.
    Doc,
}

impl FactKind {
    pub fn ui_group(self) -> FactsGroup {
        match self {
            Self::Guideline => FactsGroup::Guidelines,
            Self::Rule => FactsGroup::Rules,
            Self::Command | Self::Skill => FactsGroup::Commands,
            Self::Doc => FactsGroup::Docs,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Guideline => "Guideline",
            Self::Rule => "Rule",
            Self::Command => "Command",
            Self::Skill => "Skill",
            Self::Doc => "Doc",
        }
    }
}

/// Top-level UI category groups in the Facts header filter and Left Index island.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FactsGroup {
    #[default]
    Guidelines,
    Rules,
    Commands,
    Agents,
    Docs,
    Tools,
}

impl FactsGroup {
    pub const ALL: [Self; 6] = [
        Self::Guidelines,
        Self::Rules,
        Self::Commands,
        Self::Agents,
        Self::Docs,
        Self::Tools,
    ];

    pub fn heading(self) -> &'static str {
        match self {
            Self::Guidelines => "GUIDELINES",
            Self::Rules => "RULES",
            Self::Commands => "COMMANDS",
            Self::Agents => "AGENTS",
            Self::Docs => "DOCS",
            Self::Tools => "TOOLS",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactOrigin {
    #[default]
    Petard,
    Agents,
    Claude,
    Cursor,
    CursorLegacy,
    Copilot,
    Windsurf,
    Cline,
    Gemini,
    Vscode,
    Docs,
    #[serde(other)]
    External,
}

impl FactOrigin {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Petard => "Petard",
            Self::Agents => "AGENTS",
            Self::Claude => "CLAUDE",
            Self::Cursor => ".cursor",
            Self::CursorLegacy => ".cursorrules",
            Self::Copilot => "Copilot",
            Self::Windsurf => "Windsurf",
            Self::Cline => "Cline",
            Self::Gemini => "GEMINI",
            Self::Vscode => "VS Code",
            Self::Docs => "Docs",
            Self::External => "External",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactTier {
    #[default]
    P1,
    P2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkMode {
    #[default]
    Petard,
    Linked,
    Detected,
    Copied,
}

impl LinkMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Petard => "Petard-native",
            Self::Linked => "Linked in-place",
            Self::Detected => "Detected",
            Self::Copied => "Imported copy",
        }
    }

    pub fn short_badge(self) -> &'static str {
        match self {
            Self::Petard => "Petard",
            Self::Linked => "Linked",
            Self::Detected => "Detected",
            Self::Copied => "Copy",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyMode {
    #[default]
    Always,
    AutoGlob,
    AgentRequested,
    Manual,
    PathScoped,
    OnInvoke,
}

impl ApplyMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Always => "Always",
            Self::AutoGlob => "Auto (Globs)",
            Self::AgentRequested => "Agent Requested",
            Self::Manual => "Manual",
            Self::PathScoped => "Path Scoped",
            Self::OnInvoke => "On Invoke",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Info,
    #[default]
    Warn,
    Error,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticDto {
    #[serde(default)]
    pub severity: DiagnosticSeverity,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub line: Option<u32>,
}

impl DiagnosticDto {
    pub fn summary(&self) -> String {
        match (self.line, self.code.is_empty()) {
            (Some(line), false) => format!("[{}] L{line}: {}", self.code, self.message),
            (Some(line), true) => format!("L{line}: {}", self.message),
            (None, false) => format!("[{}] {}", self.code, self.message),
            (None, true) => self.message.clone(),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum DiagnosticOrString {
    Obj(DiagnosticDto),
    Str(String),
}

fn deserialize_diagnostics<'de, D>(deserializer: D) -> Result<Vec<DiagnosticDto>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<Vec<DiagnosticOrString>>::deserialize(deserializer)?.unwrap_or_default();
    Ok(raw
        .into_iter()
        .map(|entry| match entry {
            DiagnosticOrString::Obj(d) => d,
            DiagnosticOrString::Str(s) => DiagnosticDto {
                severity: DiagnosticSeverity::Warn,
                code: String::new(),
                message: s,
                line: None,
            },
        })
        .collect())
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleMetaDto {
    #[serde(default)]
    pub apply_mode: ApplyMode,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub description: String,
    #[serde(default)]
    pub globs: Vec<String>,
    #[serde(default)]
    pub matched_files_count: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub extra_frontmatter: String,
    #[serde(default)]
    pub extra_frontmatter_preserved: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandMetaDto {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub invocation: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub description: String,
    #[serde(default)]
    pub argument_hint: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub extra_frontmatter: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactItemDto {
    pub id: String,
    #[serde(default)]
    pub kind: FactKind,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub rel_path: String,
    #[serde(default)]
    pub origin: FactOrigin,
    #[serde(default)]
    pub tier: FactTier,
    #[serde(default)]
    pub link_mode: LinkMode,
    #[serde(default)]
    pub imported_from: Option<String>,
    #[serde(default)]
    pub source_diverged: bool,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub read_only_reason: Option<String>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub enabled_source: String,
    #[serde(default)]
    pub apply_mode: ApplyMode,
    #[serde(default)]
    pub precedence: i32,
    #[serde(default)]
    pub etag: String,
    #[serde(default)]
    pub size_bytes: usize,
    #[serde(default)]
    pub modified_unix: u64,
    #[serde(default)]
    pub token_estimate: usize,
    #[serde(default)]
    pub has_bom: bool,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub line_ending: String,
    #[serde(default)]
    pub scope_dir: Option<String>,
    #[serde(default)]
    pub imports: Vec<String>,
    #[serde(default)]
    pub duplicate_of: Option<String>,
    #[serde(default)]
    pub rule_meta: Option<RuleMetaDto>,
    #[serde(default)]
    pub command_meta: Option<CommandMetaDto>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub body: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub raw_text: String,
    #[serde(default)]
    pub body_omitted: bool,
    #[serde(default, deserialize_with = "deserialize_diagnostics")]
    pub warnings: Vec<DiagnosticDto>,
}

impl FactItemDto {
    pub fn display_name(&self) -> String {
        match self.kind {
            FactKind::Command | FactKind::Skill => {
                if let Some(cm) = &self.command_meta {
                    if !cm.invocation.is_empty() {
                        return cm.invocation.clone();
                    }
                }
                if self.slug.is_empty() {
                    format!("/{}", self.title)
                } else {
                    format!("/{}", self.slug)
                }
            }
            FactKind::Guideline | FactKind::Rule | FactKind::Doc => {
                if self.title.is_empty() {
                    self.rel_path.clone()
                } else {
                    self.title.clone()
                }
            }
        }
    }

    pub fn matches_query(&self, query_lower: &str) -> bool {
        if query_lower.is_empty() {
            return true;
        }
        if self.title.to_ascii_lowercase().contains(query_lower)
            || self.slug.to_ascii_lowercase().contains(query_lower)
            || self.rel_path.to_ascii_lowercase().contains(query_lower)
            || self
                .origin
                .badge()
                .to_ascii_lowercase()
                .contains(query_lower)
        {
            return true;
        }
        if let Some(rm) = &self.rule_meta {
            if rm.description.to_ascii_lowercase().contains(query_lower)
                || rm
                    .globs
                    .iter()
                    .any(|g| g.to_ascii_lowercase().contains(query_lower))
            {
                return true;
            }
        }
        if let Some(cm) = &self.command_meta {
            if cm.description.to_ascii_lowercase().contains(query_lower)
                || cm.invocation.to_ascii_lowercase().contains(query_lower)
            {
                return true;
            }
        }
        false
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedFileDto {
    #[serde(default)]
    pub id: String,
    pub rel_path: String,
    #[serde(default)]
    pub suggested_kind: FactKind,
    #[serde(default)]
    pub origin: FactOrigin,
    #[serde(default)]
    pub tier: FactTier,
    #[serde(default)]
    pub size_bytes: usize,
    #[serde(default)]
    pub preview_line: String,
    #[serde(default)]
    pub ignored: bool,
}

impl DetectedFileDto {
    pub fn matches_query(&self, query_lower: &str) -> bool {
        if query_lower.is_empty() {
            return true;
        }
        self.rel_path.to_ascii_lowercase().contains(query_lower)
            || self.preview_line.to_ascii_lowercase().contains(query_lower)
            || self
                .origin
                .badge()
                .to_ascii_lowercase()
                .contains(query_lower)
    }
}

/// External MCP server parsed from repo IDE config (`.cursor/mcp.json`, ...). Petard starts
/// one only when a person asks (#165); only env variable names (`env_keys`) are ever sent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerEntryDto {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub rel_path: String,
    #[serde(default)]
    pub origin: FactOrigin,
    #[serde(default)]
    pub transport: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub env_keys: Vec<String>,
    #[serde(default)]
    pub health: String,
    /// What would run (host `Spec::fingerprint`); a start sends it back, so the host runs
    /// only the config the person saw (#165).
    #[serde(default)]
    pub fingerprint: String,
    /// A Start or Stop is on its way (UI only): the button waits for the reply.
    #[serde(skip)]
    pub pending: bool,
}

/// One row of `GET /facts/mcp/servers` (#165): whether a server from one config file runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct McpRunDto {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub rel_path: String,
    #[serde(default)]
    pub started: bool,
    #[serde(default)]
    pub in_config: bool,
    /// `not_started`, `running` or `error`.
    #[serde(default)]
    pub health: String,
    #[serde(default)]
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct McpServersReply {
    #[serde(default)]
    pub servers: Vec<McpRunDto>,
}

/// Applies the host's per-config run state to the listed servers, so a server name used in
/// two configs shows Running only on the one that was started, and lists running servers
/// whose config entry is gone.
pub fn apply_mcp_runs(idx: &mut FactsIndexDto, runs: &[McpRunDto]) {
    for m in &mut idx.mcp_servers {
        let run = runs
            .iter()
            .find(|r| r.in_config && r.name == m.name && r.rel_path == m.rel_path);
        m.health = run.map_or("not_started", |r| r.health.as_str()).to_string();
    }
    for r in runs.iter().filter(|r| r.started && !r.in_config) {
        idx.mcp_servers.push(McpServerEntryDto {
            id: format!("mcp:running:{}", r.name),
            name: r.name.clone(),
            rel_path: "(no longer in the config)".into(),
            transport: "stdio".into(),
            health: r.health.clone(),
            ..Default::default()
        });
    }
}

/// A running server whose config entry was renamed or removed still has a catalog entry
/// (`tool:mcp:<name>`, attached): list it as a server so it can be seen and stopped.
pub fn add_running_orphans(idx: &mut FactsIndexDto) {
    let orphans: Vec<McpServerEntryDto> = idx
        .tools
        .iter()
        .filter(|t| t.provider == ToolProvider::Mcp && t.attached)
        .filter_map(|t| t.id.strip_prefix("tool:mcp:"))
        .filter(|name| !name.starts_with("mcp__"))
        .filter(|name| !idx.mcp_servers.iter().any(|m| m.name == *name))
        .map(|name| McpServerEntryDto {
            id: format!("mcp:running:{name}"),
            name: name.to_string(),
            rel_path: "(no longer in the config)".into(),
            transport: "stdio".into(),
            health: "running".into(),
            ..Default::default()
        })
        .collect();
    idx.mcp_servers.extend(orphans);
}

impl McpServerEntryDto {
    pub fn matches_query(&self, query_lower: &str) -> bool {
        if query_lower.is_empty() {
            return true;
        }
        self.name.to_ascii_lowercase().contains(query_lower)
            || self.rel_path.to_ascii_lowercase().contains(query_lower)
            || self.transport.to_ascii_lowercase().contains(query_lower)
            || self
                .origin
                .badge()
                .to_ascii_lowercase()
                .contains(query_lower)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolProvider {
    #[default]
    Builtin,
    Sandbox,
    Mcp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolHealth {
    #[default]
    Ready,
    Degraded,
    Offline,
    ExternalOnly,
}

impl ToolHealth {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "Ready",
            Self::Degraded => "Degraded",
            Self::Offline => "Offline",
            Self::ExternalOnly => "Not started",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSafetyClass {
    #[default]
    Observe,
    MutateLive,
    MutateSource,
    Exec,
    Network,
}

impl ToolSafetyClass {
    pub fn label(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::MutateLive => "mutate-live",
            Self::MutateSource => "mutate-source",
            Self::Exec => "exec",
            Self::Network => "network",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolEntryDto {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub provider: ToolProvider,
    #[serde(default)]
    pub provider_label: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub attached: bool,
    #[serde(default)]
    pub toggleable: bool,
    #[serde(default)]
    pub lock_reason: Option<String>,
    #[serde(default)]
    pub health: ToolHealth,
    #[serde(default)]
    pub health_detail: String,
    #[serde(default)]
    pub safety_class: ToolSafetyClass,
    #[serde(default)]
    pub mutation_gated: bool,
    #[serde(default)]
    pub input_schema: Value,
}

impl ToolEntryDto {
    pub fn matches_query(&self, query_lower: &str) -> bool {
        if query_lower.is_empty() {
            return true;
        }
        self.name.to_ascii_lowercase().contains(query_lower)
            || self.description.to_ascii_lowercase().contains(query_lower)
            || self
                .provider_label
                .to_ascii_lowercase()
                .contains(query_lower)
            || self
                .safety_class
                .label()
                .to_ascii_lowercase()
                .contains(query_lower)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetReportDto {
    #[serde(default)]
    pub always_chars: usize,
    #[serde(default = "default_cap_chars")]
    pub cap_chars: usize,
    #[serde(default)]
    pub item_cap_chars: usize,
    #[serde(default)]
    pub included_ids: Vec<String>,
    #[serde(default)]
    pub demoted_ids: Vec<String>,
}

/// Attached-for-path match entry in `GET /api/facts/compiled`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledAttachedDto {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub rel_path: String,
    #[serde(default)]
    pub matched_path: String,
    #[serde(default)]
    pub attached: bool,
}

/// Reply of `GET /api/facts/compiled?paths=a,b` (matches H2 `compiled_reply`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledFactsDto {
    #[serde(default)]
    pub scan_epoch: u64,
    #[serde(default)]
    pub index_hash: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub system_section: String,
    #[serde(default)]
    pub chars: usize,
    #[serde(default)]
    pub token_estimate: usize,
    #[serde(default = "default_cap_chars")]
    pub budget_chars: usize,
    #[serde(default)]
    pub item_cap_chars: usize,
    #[serde(default)]
    pub always_chars: usize,
    #[serde(default)]
    pub included_ids: Vec<String>,
    #[serde(default)]
    pub demoted_ids: Vec<String>,
    #[serde(default)]
    pub on_request_ids: Vec<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub attached_for_paths: Vec<CompiledAttachedDto>,
    #[serde(default)]
    pub attachment_text: String,
}

/// Reply of `DELETE /api/facts/items/{id}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct DeleteItemReply {
    #[serde(default)]
    pub removed_id: String,
    #[serde(default)]
    pub scan_epoch: u64,
}

/// Reply of `GET /api/facts/tools` (H5).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ToolsCatalogReply {
    #[serde(default)]
    pub tools: Vec<ToolEntryDto>,
}

/// Reply of `PATCH /api/facts/tools/{name}` (H5).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ToolToggleReply {
    pub tool: ToolEntryDto,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FactsIndexDto {
    #[serde(default)]
    pub project_id: String,
    #[serde(default)]
    pub project_root: String,
    #[serde(default)]
    pub scan_epoch: u64,
    #[serde(default)]
    pub index_hash: String,
    #[serde(default)]
    pub scanned_at_unix: u64,
    #[serde(default = "default_true", alias = "trust_repo")]
    pub trusted: bool,
    #[serde(default)]
    pub budget: BudgetReportDto,
    #[serde(default)]
    pub items: Vec<FactItemDto>,
    #[serde(default)]
    pub detected: Vec<DetectedFileDto>,
    #[serde(default)]
    pub tools: Vec<ToolEntryDto>,
    /// Worker roles the Coordinator can spawn (served per response by the host).
    #[serde(default)]
    pub agents: Vec<AgentEntryDto>,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerEntryDto>,
    #[serde(default, deserialize_with = "deserialize_diagnostics")]
    pub warnings: Vec<DiagnosticDto>,
}

/// A worker role the Coordinator can spawn with `spawn_agent` (`GET /api/facts` `agents`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentEntryDto {
    pub id: String,
    pub role: String,
    pub title: String,
    pub summary: String,
    /// The role paragraph of the worker's system prompt.
    pub guidance: String,
    pub aliases: Vec<String>,
    pub tools: Vec<String>,
    pub default_max_rounds: u32,
    pub max_rounds_cap: u32,
    pub default_model_tier: String,
    /// `exclusive` or `none`.
    pub debugger_lease: String,
    pub writes_workspace: bool,
    pub concurrency: String,
    pub enabled: bool,
}

impl AgentEntryDto {
    pub fn holds_debugger_lease(&self) -> bool {
        self.debugger_lease == "exclusive"
    }

    pub fn matches_query(&self, query_lower: &str) -> bool {
        query_lower.is_empty()
            || self.title.to_ascii_lowercase().contains(query_lower)
            || self.role.contains(query_lower)
            || self.summary.to_ascii_lowercase().contains(query_lower)
            || self.tools.iter().any(|t| t.contains(query_lower))
    }
}

impl FactsIndexDto {
    pub fn guideline_count(&self) -> usize {
        self.items
            .iter()
            .filter(|i| i.kind == FactKind::Guideline)
            .count()
    }

    pub fn doc_count(&self) -> usize {
        self.items
            .iter()
            .filter(|i| i.kind == FactKind::Doc)
            .count()
    }

    pub fn rule_count(&self) -> usize {
        self.items
            .iter()
            .filter(|i| i.kind == FactKind::Rule)
            .count()
    }

    pub fn command_count(&self) -> usize {
        self.items
            .iter()
            .filter(|i| matches!(i.kind, FactKind::Command | FactKind::Skill))
            .count()
    }

    pub fn attached_tool_count(&self) -> usize {
        self.tools.iter().filter(|t| t.attached).count()
    }

    pub fn total_tools_and_mcp_count(&self) -> usize {
        self.tools.len() + self.mcp_servers.len()
    }

    pub fn unignored_detected_count(&self) -> usize {
        self.detected.iter().filter(|d| !d.ignored).count()
    }

    pub fn is_demoted(&self, id: &str) -> bool {
        self.budget.demoted_ids.iter().any(|d| d == id)
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
            && self.detected.is_empty()
            && self.tools.is_empty()
            && self.mcp_servers.is_empty()
    }
}

/// Reply of `GET /api/facts?since_epoch=N`: either a compact unchanged ack or the full index.
#[derive(Debug, Clone, PartialEq)]
pub enum FactsIndexReply {
    Unchanged { scan_epoch: u64 },
    Full(Box<FactsIndexDto>),
}

/// Reply of `GET /api/facts/items/{id}`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct FactItemReply {
    #[serde(default)]
    pub scan_epoch: u64,
    pub item: FactItemDto,
}

/// WS event `{ "type": "facts_changed", "project_id": "...", "scan_epoch": N, ... }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactsWsEvent {
    pub project_id: String,
    pub scan_epoch: u64,
    pub index_hash: String,
    pub reason: String,
}

impl FactsWsEvent {
    pub fn parse(v: &Value) -> Option<Self> {
        if v.get("type").and_then(|t| t.as_str()) != Some("facts_changed") {
            return None;
        }
        let scan_epoch = v.get("scan_epoch").and_then(|n| n.as_u64())?;
        let project_id = v
            .get("project_id")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        let index_hash = v
            .get("index_hash")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        let reason = v
            .get("reason")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        Some(Self {
            project_id,
            scan_epoch,
            index_hash,
            reason,
        })
    }
}

/// Built-in fixture index parsed from `crates/ui/fixtures/facts/sample_index.json`.
/// Used in headless layout tests and offline fixture previews.
#[cfg(test)]
pub fn sample_fixture_index() -> FactsIndexDto {
    serde_json::from_str(include_str!("../../fixtures/facts/sample_index.json"))
        .expect("valid sample_index.json fixture")
}
