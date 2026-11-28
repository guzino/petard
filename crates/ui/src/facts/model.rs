// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Client DTOs, filter predicates, and fixture loader for the Facts tab.
//!
//! Field names match Section 6 of `docs/facts-refactor-plan.md` so Wave 2 (`FactsFeed`)
//! deserializes live `GET /api/facts` payloads without any model translation layer.

use serde::{Deserialize, Serialize};
use serde_json::Value;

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
}

impl FactKind {
    pub fn ui_group(self) -> FactsGroup {
        match self {
            Self::Guideline => FactsGroup::Guidelines,
            Self::Rule => FactsGroup::Rules,
            Self::Command | Self::Skill => FactsGroup::Commands,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Guideline => "Guideline",
            Self::Rule => "Rule",
            Self::Command => "Command",
            Self::Skill => "Skill",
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
    Tools,
}

impl FactsGroup {
    pub const ALL: [Self; 4] = [Self::Guidelines, Self::Rules, Self::Commands, Self::Tools];

    pub fn heading(self) -> &'static str {
        match self {
            Self::Guidelines => "GUIDELINES",
            Self::Rules => "RULES",
            Self::Commands => "COMMANDS",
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
            Self::External => "External",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkMode {
    #[default]
    Petard,
    Linked,
    Copied,
}

impl LinkMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Petard => "Petard-native",
            Self::Linked => "Linked in-place",
            Self::Copied => "Imported copy",
        }
    }

    pub fn short_badge(self) -> &'static str {
        match self {
            Self::Petard => "Petard",
            Self::Linked => "Linked",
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleMetaDto {
    #[serde(default)]
    pub apply_mode: ApplyMode,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub globs: Vec<String>,
    #[serde(default)]
    pub matched_files_count: usize,
    #[serde(default)]
    pub extra_frontmatter_preserved: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandMetaDto {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub argument_hint: Option<String>,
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
    pub scope_dir: Option<String>,
    #[serde(default)]
    pub imports: Vec<String>,
    #[serde(default)]
    pub duplicate_of: Option<String>,
    #[serde(default)]
    pub rule_meta: Option<RuleMetaDto>,
    #[serde(default)]
    pub command_meta: Option<CommandMetaDto>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub raw_text: String,
    #[serde(default)]
    pub warnings: Vec<String>,
}

impl FactItemDto {
    pub fn display_name(&self) -> String {
        match self.kind {
            FactKind::Command | FactKind::Skill => {
                if self.slug.is_empty() {
                    format!("/{}", self.title)
                } else {
                    format!("/{}", self.slug)
                }
            }
            FactKind::Guideline | FactKind::Rule => {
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
            if cm.description.to_ascii_lowercase().contains(query_lower) {
                return true;
            }
        }
        false
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedFileDto {
    pub rel_path: String,
    #[serde(default)]
    pub suggested_kind: FactKind,
    #[serde(default)]
    pub origin: FactOrigin,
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
            Self::ExternalOnly => "Display-only",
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
    pub demoted_ids: Vec<String>,
}

fn default_cap_chars() -> usize {
    16_000
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FactsIndexDto {
    #[serde(default)]
    pub project_root: String,
    #[serde(default)]
    pub scan_epoch: u64,
    #[serde(default)]
    pub index_hash: String,
    #[serde(default)]
    pub scanned_at_unix: u64,
    #[serde(default = "default_true")]
    pub trust_repo: bool,
    #[serde(default)]
    pub budget: BudgetReportDto,
    #[serde(default)]
    pub items: Vec<FactItemDto>,
    #[serde(default)]
    pub detected: Vec<DetectedFileDto>,
    #[serde(default)]
    pub tools: Vec<ToolEntryDto>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

fn default_true() -> bool {
    true
}

impl FactsIndexDto {
    pub fn guideline_count(&self) -> usize {
        self.items
            .iter()
            .filter(|i| i.kind == FactKind::Guideline)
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

    pub fn unignored_detected_count(&self) -> usize {
        self.detected.iter().filter(|d| !d.ignored).count()
    }

    pub fn is_demoted(&self, id: &str) -> bool {
        self.budget.demoted_ids.iter().any(|d| d == id)
    }
}

/// Built-in fixture index parsed from `crates/ui/fixtures/facts/sample_index.json`.
/// Used in Wave 1 (F1) read-only UI preview and headless layout tests before Wave 2 live feed.
pub fn sample_fixture_index() -> FactsIndexDto {
    serde_json::from_str(include_str!("../../fixtures/facts/sample_index.json"))
        .expect("valid sample_index.json fixture")
}
