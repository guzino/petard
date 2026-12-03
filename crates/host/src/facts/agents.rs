// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Agents for Facts: the worker roles the Coordinator can spawn with `spawn_agent`, with
//! the facts that decide what each one does. Everything here is derived from the live
//! policy in `crate::multiagent` (role guidance, `tool_allowed_for_role`, round budgets,
//! model tier defaults), so the Facts page cannot drift from what the host enforces.

use super::tools::ToolEntry;
use crate::multiagent::{self, AgentRole, MAX_CONCURRENT_WORKERS};
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AgentEntry {
    /// `agent:<role>`.
    pub id: String,
    pub role: &'static str,
    pub title: &'static str,
    /// One line for the index row.
    pub summary: &'static str,
    /// The role paragraph of the worker's system prompt (Markdown).
    pub guidance: &'static str,
    pub aliases: Vec<&'static str>,
    /// Attached tools this role may call (Layer-2 policy, debugger lease assumed when the
    /// role can hold it).
    pub tools: Vec<String>,
    /// Workers have no round budget: they run until they answer. Both fields carry the
    /// runaway ceiling (kept for the app's Facts view).
    pub default_max_rounds: u32,
    pub max_rounds_cap: u32,
    /// `fast` or `primary`.
    pub default_model_tier: &'static str,
    /// `exclusive` (holds the Single-Debugger Lease) or `none`.
    pub debugger_lease: &'static str,
    pub writes_workspace: bool,
    /// How many of this role may run at once.
    pub concurrency: String,
    /// False while `PETARD_MULTIAGENT` turns delegation off.
    pub enabled: bool,
}

fn title(role: AgentRole) -> &'static str {
    match role {
        AgentRole::Coordinator => "Coordinator",
        AgentRole::Debugger => "Debugger",
        AgentRole::Researcher => "Researcher",
        AgentRole::Editor => "Editor",
        AgentRole::Verifier => "Verifier",
    }
}

fn summary(role: AgentRole) -> &'static str {
    match role {
        AgentRole::Coordinator => "Plans the turn and delegates bounded sub-tasks",
        AgentRole::Debugger => "Live debugger work under the exclusive Single-Debugger Lease",
        AgentRole::Researcher => "Read-only code, IR, Facts, web and GitHub exploration",
        AgentRole::Editor => "Single-writer source edits with build and test",
        AgentRole::Verifier => "Read-only build, test and binary runs",
    }
}

fn concurrency(role: AgentRole) -> String {
    match role {
        AgentRole::Debugger => "One at a time (holds the debugger lease)".into(),
        AgentRole::Editor => "One writer at a time".into(),
        _ => format!("Parallel, up to {MAX_CONCURRENT_WORKERS} workers per turn"),
    }
}

/// The spawnable roles, with the tools each may use out of `catalog` (detached tools are
/// left out, as they are for the model).
pub fn catalog(tools: &[ToolEntry], enabled: bool) -> Vec<AgentEntry> {
    multiagent::WORKER_ROLES
        .iter()
        .map(|&role| {
            let lease = role.can_hold_debugger_lease();
            let writes = role == AgentRole::Editor;
            let tools = tools
                .iter()
                .filter(|t| t.attached && t.provider != "mcp")
                .filter(|t| multiagent::tool_allowed_for_role(&t.name, role, lease, writes, true))
                .map(|t| t.name.clone())
                .collect();
            AgentEntry {
                id: format!("agent:{}", role.as_str()),
                role: role.as_str(),
                title: title(role),
                summary: summary(role),
                guidance: role.guidance(),
                aliases: role.aliases().to_vec(),
                tools,
                default_max_rounds: multiagent::worker_max_rounds(),
                max_rounds_cap: multiagent::worker_max_rounds(),
                default_model_tier: if role.defaults_to_fast_model() {
                    "fast"
                } else {
                    "primary"
                },
                debugger_lease: if lease { "exclusive" } else { "none" },
                writes_workspace: writes,
                concurrency: concurrency(role),
                enabled,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::tools;
    use super::*;

    #[test]
    fn lists_every_spawnable_role_with_its_enforced_tools() {
        let cat = tools::catalog(None, &[], &[]);
        let agents = catalog(&cat, true);
        let roles: Vec<&str> = agents.iter().map(|a| a.role).collect();
        assert_eq!(roles, ["debugger", "researcher", "editor", "verifier"]);
        let get = |r: &str| agents.iter().find(|a| a.role == r).unwrap();

        let editor = get("editor");
        assert!(editor.writes_workspace);
        assert!(editor.tools.iter().any(|t| t == "workspace_write"));
        assert_eq!(editor.default_model_tier, "primary");
        assert_eq!(editor.aliases, ["coder"]);

        let researcher = get("researcher");
        assert!(!researcher.tools.iter().any(|t| t == "workspace_write"));
        assert!(researcher.tools.iter().any(|t| t == "facts_read"));
        assert_eq!(researcher.default_model_tier, "fast");
        assert_eq!(researcher.debugger_lease, "none");

        let debugger = get("debugger");
        assert_eq!(debugger.debugger_lease, "exclusive");
        assert!(debugger.guidance.contains("Single-Debugger Lease"));

        for a in &agents {
            assert!(
                !a.tools.iter().any(|t| multiagent::is_orchestration_tool(t)),
                "{} never gets orchestration tools",
                a.role
            );
            assert!(!a.tools.iter().any(|t| t == "project"));
            assert_eq!(a.id, format!("agent:{}", a.role));
        }
    }

    #[test]
    fn detached_tools_are_left_out() {
        let detached = vec!["facts_read".to_string(), "exec_build".to_string()];
        let cat = tools::catalog(None, &detached, &[]);
        let agents = catalog(&cat, false);
        for a in &agents {
            assert!(!a.enabled);
            assert!(!a.tools.iter().any(|t| t == "exec_build"), "{}", a.role);
        }
    }
}
