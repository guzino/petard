// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Tool catalog for Facts: host-local tools, control's MCP tools (last `tools/list`) and
//! display-only external MCP servers from repo configs. A tool detached in
//! `.petard/facts.json` is left out of the model's tools array and refused at dispatch;
//! the locked core set can never be detached.

use super::model::McpServerEntry;
use crate::{provider, run_control};
use serde::Serialize;
use serde_json::Value;
use std::time::{Duration, Instant};

/// Tools the host runtime itself relies on; they cannot be detached.
pub const LOCKED: [&str; 8] = [
    "project",
    "workspace_list",
    "workspace_read",
    "workspace_write",
    "workspace_patch",
    "stop",
    "reset",
    "facts_read",
];
pub const LOCK_REASON: &str = "Required by Petard host runtime";
pub const EXTERNAL_REASON: &str =
    "A person starts or stops this server (POST /facts/mcp/servers/{name}); its tools attach once it runs";
/// Tool error a detached tool call gets back.
pub const DETACHED_ERROR: &str = "detached in Facts";
/// `GET /facts/tools` re-lists control's tools when the cached list is older than this.
pub const MCP_TTL: Duration = Duration::from_secs(30);

/// Last `tools/list` from control (from a turn handshake or a catalog refresh).
#[derive(Debug, Clone)]
pub struct McpSnapshot {
    pub at: Instant,
    /// Last good `tools/list` result (`Null` before the first success).
    pub tools: Value,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolEntry {
    /// `tool:<provider>:<name>`.
    pub id: String,
    pub name: String,
    /// `builtin` (host-local) | `sandbox` (control MCP) | `mcp` (external, display only).
    pub provider: &'static str,
    pub provider_label: String,
    pub description: String,
    pub input_schema: Value,
    /// Effective: in the next model round's tools array.
    pub attached: bool,
    pub toggleable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_reason: Option<&'static str>,
    /// `ready` | `offline` | `external_only` (a configured server nobody started).
    pub health: &'static str,
    pub health_detail: String,
    /// `observe` | `mutate_live` | `mutate_source` | `exec` | `network`.
    pub safety_class: &'static str,
    /// The gate classifier's class (`run_control::classify`), e.g. `verify`, `lifecycle`.
    pub run_class: &'static str,
    pub mutation_gated: bool,
}

pub fn is_locked(name: &str) -> bool {
    LOCKED.contains(&name)
}

/// `facts.json` detaches minus the locked set.
pub fn effective_detached(raw: &[String]) -> Vec<String> {
    raw.iter().filter(|n| !is_locked(n)).cloned().collect()
}

fn safety(class: &str) -> &'static str {
    match class {
        "observe" | "knowledge" | "propose" => "observe",
        "network" => "network",
        "execute" | "breakpoints" | "mutate-live" => "mutate_live",
        "mutate-source" => "mutate_source",
        _ => "exec",
    }
}

pub fn openai_name(tool: &Value) -> Option<&str> {
    tool.get("function")?.get("name")?.as_str()
}

fn entry(
    name: &str,
    provider: &'static str,
    label: &str,
    description: &str,
    schema: Value,
    detached: &[String],
    health: (&'static str, String),
) -> ToolEntry {
    let class = run_control::classify(name);
    let locked = is_locked(name);
    ToolEntry {
        id: format!("tool:{provider}:{name}"),
        name: name.to_string(),
        provider,
        provider_label: label.to_string(),
        description: description.to_string(),
        input_schema: schema,
        attached: locked || !detached.iter().any(|d| d == name),
        toggleable: !locked,
        lock_reason: locked.then_some(LOCK_REASON),
        health: health.0,
        health_detail: health.1,
        safety_class: safety(class.class),
        run_class: class.class,
        mutation_gated: class.intrusive,
    }
}

/// An external server a person started (#165), as the catalog sees it.
#[derive(Debug, Clone, Default)]
pub struct Started {
    pub server: String,
    /// Its `tools/list` entries.
    pub tools: Vec<Value>,
    pub error: Option<String>,
}

/// Host-local tools, then control's tools, then external servers (none started).
#[cfg(test)]
pub fn catalog(
    mcp: Option<&McpSnapshot>,
    detached: &[String],
    external: &[McpServerEntry],
) -> Vec<ToolEntry> {
    catalog_with(mcp, detached, external, &[])
}

/// [`catalog`] with the started external servers: each server's entry, then its tools.
pub fn catalog_with(
    mcp: Option<&McpSnapshot>,
    detached: &[String],
    external: &[McpServerEntry],
    started: &[Started],
) -> Vec<ToolEntry> {
    let mut out: Vec<ToolEntry> = Vec::new();
    for t in provider::host_local_tool_schemas() {
        let f = &t["function"];
        let Some(name) = f["name"].as_str() else {
            continue;
        };
        out.push(entry(
            name,
            "builtin",
            "Built-in Workspace",
            f["description"].as_str().unwrap_or(""),
            f["parameters"].clone(),
            detached,
            ("ready", "runs inside the Petard host".into()),
        ));
    }
    let health = match mcp {
        None => ("offline", "control MCP not reached yet".to_string()),
        Some(s) => match &s.error {
            Some(e) => ("offline", format!("control MCP unreachable: {e}")),
            None => ("ready", "listed by control MCP".to_string()),
        },
    };
    let listed = mcp
        .and_then(|s| s.tools.get("tools"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for t in listed {
        let Some(name) = t.get("name").and_then(Value::as_str) else {
            continue;
        };
        if out.iter().any(|e| e.name == name) {
            continue;
        }
        out.push(entry(
            name,
            "sandbox",
            "Sandbox & Debugger",
            t.get("description").and_then(Value::as_str).unwrap_or(""),
            t.get("inputSchema").cloned().unwrap_or(Value::Null),
            detached,
            health.clone(),
        ));
    }
    // A running server whose config entry is gone or renamed still lists (and can be
    // detached): the model still sees its tools.
    let orphans: Vec<McpServerEntry> = started
        .iter()
        .filter(|r| !external.iter().any(|s| s.name == r.server))
        .map(|r| McpServerEntry {
            id: format!("mcp:running:{}", r.server),
            name: r.server.clone(),
            rel_path: "(no longer in the config)".into(),
            origin: super::model::Origin::Petard,
            transport: "stdio".into(),
            command: None,
            args: Vec::new(),
            url: None,
            env_keys: Vec::new(),
            health: "running",
            fingerprint: String::new(),
        })
        .collect();
    for s in external.iter().chain(&orphans) {
        let run = started.iter().find(|r| r.server == s.name);
        let (health, detail) = match run {
            None => (
                "external_only",
                "detected in a repo config; not started".to_string(),
            ),
            Some(Started { error: Some(e), .. }) => {
                ("offline", format!("started; last call failed: {e}"))
            }
            Some(r) => ("ready", format!("started; {} tools", r.tools.len())),
        };
        out.push(ToolEntry {
            id: format!("tool:mcp:{}", s.name),
            name: s.name.clone(),
            provider: "mcp",
            provider_label: format!("MCP: {}", s.name),
            description: format!("{} server from {}", s.transport, s.rel_path),
            input_schema: Value::Null,
            attached: run.is_some(),
            toggleable: false,
            lock_reason: Some(EXTERNAL_REASON),
            health,
            health_detail: detail.clone(),
            safety_class: "network",
            run_class: "external",
            mutation_gated: true,
        });
        let Some(run) = run else {
            continue;
        };
        for t in &run.tools {
            let Some(tool) = t.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(name) = crate::mcp_ext::model_name(&s.name, tool) else {
                continue;
            };
            out.push(entry(
                &name,
                "mcp",
                &format!("MCP: {}", s.name),
                t.get("description").and_then(Value::as_str).unwrap_or(""),
                t.get("inputSchema").cloned().unwrap_or(Value::Null),
                detached,
                (health, detail.clone()),
            ));
        }
    }
    out
}

/// The model's tools array without detached tools.
pub fn filter_openai(tools: &[Value], detached: &[String]) -> Vec<Value> {
    if detached.is_empty() {
        return tools.to_vec();
    }
    tools
        .iter()
        .filter(|t| !openai_name(t).is_some_and(|n| detached.iter().any(|d| d == n)))
        .cloned()
        .collect()
}

/// One system line so the playbook's tool mentions do not mislead.
pub fn detached_note(detached: &[String]) -> String {
    if detached.is_empty() {
        return String::new();
    }
    format!(
        "\n\nDetached tools this turn: {} - do not call them.\n",
        detached.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn snap() -> McpSnapshot {
        McpSnapshot {
            at: Instant::now(),
            tools: json!({ "tools": [
                { "name": "write_memory", "description": "poke", "inputSchema": { "type": "object" } },
                { "name": "reset", "description": "reset" },
                { "name": "workspace_read", "description": "dup of host-local" }
            ]}),
            error: None,
        }
    }

    #[test]
    fn catalog_merges_providers_and_applies_locks_and_detaches() {
        let detached = effective_detached(&["write_memory".into(), "reset".into()]);
        assert_eq!(detached, ["write_memory"]);
        let ext = McpServerEntry {
            id: "mcp:cursor:gh".into(),
            name: "gh".into(),
            rel_path: ".cursor/mcp.json".into(),
            origin: super::super::model::Origin::Cursor,
            transport: "stdio".into(),
            command: None,
            args: vec![],
            url: None,
            env_keys: vec![],
            health: "not_connected",
            fingerprint: String::new(),
        };
        let cat = catalog(Some(&snap()), &detached, &[ext]);
        let get = |n: &str| cat.iter().find(|e| e.name == n).unwrap();
        let wm = get("write_memory");
        assert_eq!(
            (wm.id.as_str(), wm.provider, wm.attached, wm.toggleable),
            ("tool:sandbox:write_memory", "sandbox", false, true)
        );
        assert_eq!(
            (wm.safety_class, wm.run_class, wm.mutation_gated),
            ("mutate_live", "mutate-live", true)
        );
        let reset = get("reset");
        assert!(reset.attached && !reset.toggleable);
        assert_eq!(reset.lock_reason, Some(LOCK_REASON));
        let wr = get("workspace_read");
        assert_eq!((wr.provider, wr.safety_class), ("builtin", "observe"));
        assert_eq!(cat.iter().filter(|e| e.name == "workspace_read").count(), 1);
        assert_eq!(get("exec_build").safety_class, "exec");
        assert!(get("facts_read").lock_reason.is_some());
        let gh = get("gh");
        assert_eq!(
            (gh.provider, gh.health, gh.attached, gh.toggleable),
            ("mcp", "external_only", false, false)
        );

        let offline = catalog(None, &[], &[]);
        assert!(offline.iter().all(|e| e.provider == "builtin"));
    }

    #[test]
    fn detached_tools_leave_the_openai_array() {
        let mut tools = provider::mcp_tools_to_openai(&snap().tools);
        tools.extend(provider::host_local_tool_schemas());
        let kept = filter_openai(&tools, &["write_memory".into(), "exec_build".into()]);
        let names: Vec<&str> = kept.iter().filter_map(openai_name).collect();
        assert!(!names.contains(&"write_memory") && !names.contains(&"exec_build"));
        assert!(names.contains(&"reset") && names.contains(&"run_binary"));
        assert_eq!(kept.len(), tools.len() - 2);
        assert!(detached_note(&[]).is_empty());
        assert!(detached_note(&["a".into(), "b".into()]).contains("Detached tools this turn: a, b"));
    }
}
