// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `GET /context` (#266): what fills the model's context window on the **next** request.
//!
//! Built from the same pieces a turn assembles (`turn::turn_inputs`, the stable system
//! prompt, Facts, the file index, constraints, the replayed history and the tool schemas),
//! without calling the model. Sizes are characters and estimated tokens (chars / 4). When a
//! real request size is known, the gap between it and the estimate is its own `calibration`
//! row instead of being spread over the others, so the rows add up to `used_tokens`.

use crate::provider::{self, ChatMsg};
use crate::turn::{self, TurnInputs};
use crate::HostState;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Mutex;

type SharedState = Arc<Mutex<HostState>>;

/// Estimated tokens for `chars` characters, the same rule auto-summarize uses.
fn tokens(chars: usize) -> u64 {
    (chars as u64).div_ceil(4)
}

/// Characters a message adds to a request: its text and its tool calls.
fn msg_chars(m: &ChatMsg) -> usize {
    m.content.as_deref().map_or(0, str::len)
        + m.tool_calls.as_ref().map_or(0, |c| c.to_string().len())
}

/// One breakdown row.
fn row(id: &str, label: &str, chars: usize) -> Value {
    json!({ "id": id, "label": label, "chars": chars, "tokens": tokens(chars) })
}

/// The sections of the next request, before calibration.
pub(crate) struct Sections {
    pub system: String,
    /// The per-turn context message (header, context pack, Facts, index, constraints).
    pub context_pack: usize,
    pub facts: usize,
    pub index: usize,
    pub constraints: usize,
    pub messages: usize,
    pub summary: usize,
    /// `(name, provider, chars)` of each tool sent; `provider` is `host` or `control`.
    pub tools: Vec<(String, &'static str, usize)>,
    /// Tools detached in Facts: listed, not sent.
    pub detached: Vec<(String, &'static str, usize)>,
    /// Facts entries in the section: attached in full or offered on request.
    pub facts_entries: Vec<crate::facts::compile::CompiledEntry>,
    /// `(path, kind, chars)` of each context index excerpt sent.
    pub index_files: Vec<(String, &'static str, usize)>,
}

/// Assembles the next request's sections the way `model_turn_inner` does.
pub(crate) async fn sections(state: &SharedState) -> Sections {
    let (inputs, scripted, surface) = {
        let st = state.lock().await;
        (
            turn::turn_inputs(&st),
            st.model.kind == provider::ProviderKind::Scripted,
            st.surface_url.clone(),
        )
    };
    let TurnInputs {
        workspace_path,
        project_name,
        toolchain,
        history,
        pack,
        indexed,
    } = inputs;

    let mut system = turn::stable_system_prompt(
        workspace_path.as_deref(),
        project_name.as_deref(),
        toolchain.as_deref(),
    );
    let multiagent_on = !scripted && crate::multiagent::multiagent_enabled();
    if multiagent_on {
        system.push_str(crate::multiagent::COORDINATOR_PROMPT_SECTION);
    }

    let (turn_facts, compiled) = crate::facts::turn_start_compiled(state).await;
    let facts_section = compiled.section;
    let detached_names = turn_facts.detached_tools().to_vec();
    let detached_note = crate::facts::tools::detached_note(&detached_names);
    let (index_section, index_files) = workspace_path
        .as_deref()
        .map(|p| crate::context_index::render_prompt_files(std::path::Path::new(p), &indexed))
        .unwrap_or_default();
    let constraints_section = crate::review_client::fetch_constraints(&surface)
        .await
        .map(|set| provider::constraints_section(&set))
        .unwrap_or_default();

    // The turn-context message wraps its body in a header; the header and the context pack
    // count as one row.
    let body_len = pack.len()
        + facts_section.len()
        + detached_note.len()
        + index_section.len()
        + constraints_section.len();
    let context_msg = {
        let mut body = String::with_capacity(body_len);
        body.push_str(&pack);
        body.push_str(&facts_section);
        body.push_str(&detached_note);
        body.push_str(&index_section);
        body.push_str(&constraints_section);
        turn::turn_context_message(&body).map_or(0, |m| msg_chars(&m))
    };
    let context_pack = context_msg.saturating_sub(
        facts_section.len() + detached_note.len() + index_section.len() + constraints_section.len(),
    );

    let mut replayed = Vec::new();
    let summaries: Vec<_> = history.iter().filter(|m| m.is_summary()).cloned().collect();
    let rest: Vec<_> = history
        .iter()
        .filter(|m| !m.is_summary())
        .cloned()
        .collect();
    turn::replay_prior_turns(&mut replayed, &summaries, &Default::default());
    let summary = replayed.iter().map(msg_chars).sum();
    replayed.clear();
    turn::replay_prior_turns(&mut replayed, &rest, &Default::default());
    let messages = replayed.iter().map(msg_chars).sum();

    crate::facts::ensure_mcp(state).await;
    let mcp = state
        .lock()
        .await
        .facts
        .mcp
        .as_ref()
        .map(|s| s.tools.clone())
        .unwrap_or(Value::Null);
    let host_tools = provider::host_local_tool_schemas();
    let host_names: Vec<String> = host_tools
        .iter()
        .filter_map(|t| crate::facts::tools::openai_name(t).map(str::to_string))
        .collect();
    // Tools of the project MCP servers a person started (#165), as a turn adds them.
    let external = state.lock().await.mcp_ext.openai_tools();
    let mut all = provider::mcp_tools_to_openai(&mcp);
    all.extend(host_tools);
    all.extend(external);
    // With multi-agent on, a turn sends the coordinator's set: role-filtered, plus the
    // orchestration tools (spawn_agent, wait_agents, ...), which count as host tools.
    if multiagent_on {
        // A new turn starts with the coordinator holding the debugger lease and the
        // workspace (`reset_for_turn`); mid-turn, the registry says who holds them now.
        let (holds_lease, can_write) = {
            let st = state.lock().await;
            let coord = st.session_id.clone();
            if st.turn.is_none() {
                (true, true)
            } else {
                st.multiagent
                    .lock()
                    .map(|r| {
                        (
                            r.holds_debugger_lease(&coord),
                            r.coordinator_can_write_workspace(),
                        )
                    })
                    .unwrap_or((true, true))
            }
        };
        let (detached_defs, attached): (Vec<Value>, Vec<Value>) = all.into_iter().partition(|t| {
            crate::facts::tools::openai_name(t)
                .is_some_and(|n| detached_names.iter().any(|d| d == n))
        });
        all = crate::multiagent::filter_tools_for_role(
            &attached,
            crate::multiagent::AgentRole::Coordinator,
            holds_lease,
            can_write,
            true,
        );
        all.extend(detached_defs);
    }
    let (mut tools, mut detached) = (Vec::new(), Vec::new());
    for t in &all {
        let Some(name) = crate::facts::tools::openai_name(t) else {
            continue;
        };
        let origin = if host_names.iter().any(|h| h == name)
            || crate::multiagent::is_orchestration_tool(name)
        {
            "host"
        } else if crate::mcp_ext::is_external(name) {
            "external"
        } else {
            "control"
        };
        let entry = (name.to_string(), origin, t.to_string().len());
        if detached_names.iter().any(|d| d == name) {
            detached.push(entry);
        } else {
            tools.push(entry);
        }
    }

    Sections {
        system,
        context_pack,
        facts: facts_section.len() + detached_note.len(),
        index: index_section.len(),
        constraints: constraints_section.len(),
        messages,
        summary,
        tools,
        detached,
        facts_entries: compiled.entries,
        index_files,
    }
}

/// `GET /context`.
pub(crate) async fn handle_context(state: &SharedState) -> (u16, Value) {
    if state.lock().await.project.is_none() {
        return (409, json!({ "ok": false, "error": "no_project" }));
    }
    let s = sections(state).await;
    let st = state.lock().await;
    let window = st.active_context_window_tokens();
    let limit = st.auto_compact.limit(window);
    // What was appended inside the turn since the last request, as auto-summarize counted it.
    let since = st.last_request.as_ref().map_or(0, |r| r.since_chars);
    // The measured size the next request starts from, as auto-summarize sees it.
    let measured = st
        .last_request
        .as_ref()
        .map(|r| r.tokens)
        .filter(|t| *t > 0)
        .or(st.last_prompt_tokens)
        .map(u64::from);

    let tool_chars =
        |origin: &str| -> usize { s.tools.iter().filter(|t| t.1 == origin).map(|t| t.2).sum() };
    let mut rows = vec![
        row("messages", "Messages", s.messages),
        row("summary", "Summary", s.summary),
        row("system", "System prompt", s.system.len()),
        row("host_tools", "Host tools", tool_chars("host")),
        row("control_tools", "Control MCP tools", tool_chars("control")),
        row(
            "external_tools",
            "External MCP tools",
            tool_chars("external"),
        ),
        row("facts", "Facts", s.facts),
        row("context_pack", "Context pack", s.context_pack),
        row("context_index", "Context index", s.index),
        row("constraints", "Constraints", s.constraints),
    ];
    // The rows' own estimates, so they add up exactly.
    let estimated: u64 = rows.iter().filter_map(|r| r["tokens"].as_u64()).sum();
    let used = match measured {
        // The measured request already holds everything but what came after it.
        Some(m) => {
            let gap = m as i64 - estimated as i64;
            rows.push(json!({
                "id": "calibration",
                "label": "Calibration",
                "chars": Value::Null,
                "tokens": gap,
            }));
            // Floored like auto-summarize's projection, so `used` matches what it sees.
            let since_tokens = (since / 4) as u64;
            rows.push(json!({
                "id": "since_last_request",
                "label": "Since last request",
                "chars": since,
                "tokens": since_tokens,
            }));
            m + since_tokens
        }
        None => estimated,
    };
    // Room in the window: what auto-summarize keeps free, then what is left.
    let window_u = u64::from(window);
    let buffer = limit.map_or(0, |l| window_u.saturating_sub(u64::from(l)));
    let space = vec![
        json!({ "id": "auto_summarize_buffer", "label": "Auto-summarize buffer", "tokens": buffer }),
        json!({ "id": "free", "label": "Free space", "tokens": window_u.saturating_sub(used).saturating_sub(buffer) }),
    ];

    let tool_list = |list: &[(String, &'static str, usize)]| -> Vec<Value> {
        list.iter()
            .map(|(name, origin, chars)| {
                json!({ "name": name, "provider": origin, "chars": chars, "tokens": tokens(*chars) })
            })
            .collect()
    };
    let last = st.last_request.as_ref();
    (
        200,
        json!({
            "ok": true,
            "window_tokens": window,
            "used_tokens": used,
            "estimated_tokens": estimated,
            "measured": measured.is_some(),
            "auto_summarize": st.auto_compact.view(window),
            "until_auto_summarize": limit.map(|l| u64::from(l).saturating_sub(used)),
            "rows": rows,
            "space": space,
            "tools": tool_list(&s.tools),
            "detached_tools": tool_list(&s.detached),
            "facts_entries": s.facts_entries.iter().map(|e| json!({
                "id": e.id, "title": e.title, "kind": e.kind, "attached": e.attached,
                "chars": e.chars, "tokens": tokens(e.chars),
            })).collect::<Vec<_>>(),
            "index_files": s.index_files.iter().map(|(path, kind, chars)| json!({
                "path": path, "kind": kind, "chars": chars, "tokens": tokens(*chars),
            })).collect::<Vec<_>>(),
            "last_request": {
                "tokens": last.map(|r| r.tokens),
                "prompt_tokens": st.last_prompt_tokens,
                "completion_tokens": last.map(|r| r.completion_tokens),
                "cached_tokens": last.and_then(|r| r.cached_tokens),
            },
        }),
    )
}
