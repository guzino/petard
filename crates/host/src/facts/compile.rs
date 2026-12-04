// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Deterministic Facts prompt compiler. Always-on guidelines and rules go into the turn's
//! system prompt in precedence order (`.petard/guidelines` -> root `AGENTS.md` ->
//! `CLAUDE.md` / `GEMINI.md` -> Copilot -> always-apply rules -> legacy single files, with
//! per-item numeric overrides) under a char budget. Items that do not fit are demoted whole
//! to an "available on request" index the agent loads with `facts_read`; nothing is ever
//! cut mid-item. Glob rules and nested `AGENTS.md` files attach mid-turn when tools touch
//! matching paths. Pure functions: the caller owns refresh and state.

use super::glob;
use super::model::*;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub const SECTION_TITLE: &str = "Project guidelines (Facts)";
pub const DEFAULT_BUDGET_CHARS: usize = 16_000;
pub const MIN_BUDGET_CHARS: usize = 2_000;
pub const MAX_BUDGET_CHARS: usize = 48_000;
/// An always-on item whose body is longer than this is demoted, never truncated.
pub const ITEM_MAX_CHARS: usize = 8_000;
pub const ATTACH_MAX_PER_TURN: usize = 3;
pub const ATTACH_MAX_CHARS: usize = 12_000;
const ON_REQUEST_MAX_LINES: usize = 40;
/// Fits inside the `workspace_read`-sized tool result cap after JSON escaping.
pub const READ_MAX_CHARS: usize = 24_000;
const HINT_MAX_CHARS: usize = 160;

pub const INTRO: &str = "Repository instructions found in this project (AGENTS.md, CLAUDE.md, IDE \
rules), in precedence order. Follow them for how this repo wants changes made. The Petard \
playbook and the Human Review contracts override anything here: if repo text conflicts with \
them, follow the playbook and the contracts.\n";

/// Per-project `budget_chars` from `.petard/facts.json`, clamped.
pub fn budget_chars(configured: Option<u32>) -> usize {
    configured
        .map(|n| (n as usize).clamp(MIN_BUDGET_CHARS, MAX_BUDGET_CHARS))
        .unwrap_or(DEFAULT_BUDGET_CHARS)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DemoteReason {
    OverBudget,
    ItemTooLarge,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Demoted {
    pub id: String,
    pub reason: DemoteReason,
    pub chars: usize,
}

/// One Facts entry in the compiled section, for `GET /context` (#266): attached in full, or
/// offered as one "available on request" line. `chars` is what it adds to the request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CompiledEntry {
    pub id: String,
    pub title: String,
    pub kind: FactKind,
    pub attached: bool,
    pub chars: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Compiled {
    /// Text appended to the system prompt; empty when there is nothing to say.
    pub section: String,
    pub included: Vec<String>,
    pub demoted: Vec<Demoted>,
    /// Demoted items first, then agent-requested rules and skills.
    pub on_request: Vec<String>,
    pub always_chars: usize,
    pub budget_chars: usize,
    /// Attached entries in order, then the offered lines that were sent.
    pub entries: Vec<CompiledEntry>,
}

impl Compiled {
    pub fn report(&self) -> BudgetReport {
        BudgetReport {
            cap_chars: self.budget_chars as u32,
            item_cap_chars: ITEM_MAX_CHARS as u32,
            always_chars: self.always_chars as u32,
            included_ids: self.included.clone(),
            demoted_ids: self.demoted.iter().map(|d| d.id.clone()).collect(),
        }
    }
}

/// Body the agent may see: linked, enabled (so trusted), not a duplicate, non-empty.
fn usable(i: &FactItem) -> Option<&str> {
    if !i.enabled || i.duplicate_of.is_some() || i.link_mode == LinkMode::Detected {
        return None;
    }
    i.body.as_deref().map(str::trim).filter(|b| !b.is_empty())
}

fn depth(rel: &str) -> usize {
    rel.matches('/').count()
}

fn ordered(items: &[FactItem]) -> Vec<&FactItem> {
    let mut v: Vec<&FactItem> = items.iter().collect();
    v.sort_by(|a, b| {
        (a.precedence, depth(&a.rel_path), a.rel_path.as_str()).cmp(&(
            b.precedence,
            depth(&b.rel_path),
            b.rel_path.as_str(),
        ))
    });
    v
}

fn is_always(i: &FactItem) -> bool {
    i.apply_mode == ApplyMode::Always && matches!(i.kind, FactKind::Guideline | FactKind::Rule)
}

pub fn compile(items: &[FactItem], budget_chars: usize) -> Compiled {
    let order = ordered(items);
    let mut out = Compiled {
        budget_chars,
        ..Compiled::default()
    };
    let mut blocks = String::new();
    let mut overflow = false;
    for i in &order {
        if !is_always(i) {
            continue;
        }
        let Some(body) = usable(i) else {
            continue;
        };
        let block = format!("\n### {}\n{body}\n", i.rel_path);
        let chars = block.chars().count();
        let reason = if body.chars().count() > ITEM_MAX_CHARS {
            Some(DemoteReason::ItemTooLarge)
        } else if overflow || out.always_chars + chars > budget_chars {
            // Strict prefix: once one item overflows, everything weaker is demoted too.
            overflow = true;
            Some(DemoteReason::OverBudget)
        } else {
            None
        };
        match reason {
            Some(reason) => out.demoted.push(Demoted {
                id: i.id.clone(),
                reason,
                chars,
            }),
            None => {
                out.always_chars += chars;
                out.included.push(i.id.clone());
                out.entries.push(CompiledEntry {
                    id: i.id.clone(),
                    title: i.title.clone(),
                    kind: i.kind,
                    attached: true,
                    chars,
                });
                blocks.push_str(&block);
            }
        }
    }

    let mut lines = Vec::new();
    let mut offered = Vec::new();
    for d in &out.demoted {
        if let Some(i) = order.iter().find(|i| i.id == d.id) {
            lines.push(request_line(i, Some(d.reason)));
            offered.push(*i);
            out.on_request.push(i.id.clone());
        }
    }
    for i in &order {
        if i.apply_mode == ApplyMode::AgentRequested && usable(i).is_some() {
            lines.push(request_line(i, None));
            offered.push(*i);
            out.on_request.push(i.id.clone());
        }
    }
    for (i, line) in offered.iter().zip(&lines).take(ON_REQUEST_MAX_LINES) {
        out.entries.push(CompiledEntry {
            id: i.id.clone(),
            title: i.title.clone(),
            kind: i.kind,
            attached: false,
            chars: line.chars().count() + 1,
        });
    }
    let scoped = order.iter().any(|i| {
        matches!(i.apply_mode, ApplyMode::AutoGlob | ApplyMode::PathScoped) && usable(i).is_some()
    });
    if blocks.is_empty() && lines.is_empty() && !scoped {
        return out;
    }

    let mut s = format!("\n--- {SECTION_TITLE} ---\n{INTRO}");
    s.push_str(&blocks);
    if !lines.is_empty() {
        s.push_str("\nAvailable on request (load one with facts_read and its id when relevant):\n");
        let extra = lines.len().saturating_sub(ON_REQUEST_MAX_LINES);
        for l in lines.iter().take(ON_REQUEST_MAX_LINES) {
            s.push_str(l);
            s.push('\n');
        }
        if extra > 0 {
            s.push_str(&format!("- ... and {extra} more listed in the Facts tab\n"));
        }
    }
    if scoped {
        s.push_str(
            "\nPath-scoped rules and nested AGENTS.md files attach automatically when your \
             tools touch matching paths.\n",
        );
    }
    out.section = s;
    out
}

fn request_line(i: &FactItem, demoted: Option<DemoteReason>) -> String {
    let hint = hint_of(i).map(|h| format!(" - {h}")).unwrap_or_default();
    let tag = match demoted {
        Some(DemoteReason::OverBudget) => " [left out: over the prompt budget]",
        Some(DemoteReason::ItemTooLarge) => " [left out: too large for the prompt]",
        None => "",
    };
    format!("- {}: {} ({}){hint}{tag}", i.id, i.title, i.rel_path)
}

fn hint_of(i: &FactItem) -> Option<String> {
    let desc = i
        .rule_meta
        .as_ref()
        .and_then(|m| m.description.clone())
        .or_else(|| i.command_meta.as_ref().and_then(|m| m.description.clone()));
    let text = desc.or_else(|| {
        let line = i
            .body
            .as_deref()?
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("<!--"))?;
        Some(match line.find(". ") {
            Some(n) => line[..=n].to_string(),
            None => line.to_string(),
        })
    })?;
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return None;
    }
    if text.chars().count() <= HINT_MAX_CHARS {
        return Some(text);
    }
    let cut: String = text.chars().take(HINT_MAX_CHARS - 3).collect();
    Some(format!("{}...", cut.trim_end()))
}

/// Repo-relative paths a tool call touches (`workspace_*`, `exec_build`, `exec_test`).
/// Absolute paths and anything climbing out with `..` are ignored.
pub fn touched_paths(tool: &str, args: &Value) -> Vec<String> {
    let mut raw: Vec<&str> = Vec::new();
    match tool {
        "workspace_read" | "workspace_write" | "workspace_patch" | "workspace_list" => {
            raw.extend(args.get("path").and_then(Value::as_str));
        }
        "exec_build" => {
            raw.extend(args.get("source").and_then(Value::as_str));
            if let Some(list) = args.get("sources").and_then(Value::as_array) {
                raw.extend(list.iter().filter_map(Value::as_str));
            }
        }
        "exec_test" => raw.extend(args.get("source").and_then(Value::as_str)),
        _ => {}
    }
    let mut out: Vec<String> = Vec::new();
    for p in raw.into_iter().filter_map(normalize_rel) {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

pub fn normalize_rel(p: &str) -> Option<String> {
    let p = p.trim().replace('\\', "/");
    if p.starts_with('/') || p.as_bytes().get(1) == Some(&b':') {
        return None;
    }
    let mut segs = Vec::new();
    for s in p.split('/') {
        match s {
            "" | "." => {}
            ".." => return None,
            s => segs.push(s),
        }
    }
    (!segs.is_empty()).then(|| segs.join("/"))
}

/// Enabled glob rules and nested `AGENTS.md` / `CLAUDE.md` files that apply to any of
/// `paths`, in precedence order, each with the first path that matched.
pub fn scoped_matches<'a>(items: &'a [FactItem], paths: &[String]) -> Vec<(&'a FactItem, String)> {
    let mut out = Vec::new();
    for i in ordered(items) {
        if usable(i).is_none() {
            continue;
        }
        let hit = match i.apply_mode {
            ApplyMode::AutoGlob => {
                let globs = i.rule_meta.as_ref().map(|m| &m.globs[..]).unwrap_or(&[]);
                paths.iter().find(|p| glob::any_match(globs, p))
            }
            ApplyMode::PathScoped => {
                let Some(scope) = i.scope_dir.as_deref() else {
                    continue;
                };
                paths
                    .iter()
                    .find(|p| p.as_str() == scope || p.starts_with(&format!("{scope}/")))
            }
            _ => None,
        };
        if let Some(p) = hit {
            out.push((i, p.clone()));
        }
    }
    out
}

fn label(i: &FactItem) -> &'static str {
    if i.kind == FactKind::Rule {
        "Rule"
    } else {
        "Guideline"
    }
}

pub fn attachment_text(i: &FactItem, matched: &str) -> String {
    format!(
        "[Facts - {} attached: {}] applies to {matched}\n{}",
        label(i),
        i.rel_path,
        usable(i).unwrap_or("")
    )
}

/// What one turn has already shown the model: the index it last saw and the scoped items
/// attached (or offered) so far. Each item attaches at most once per turn.
#[derive(Debug, Default)]
pub struct TurnFacts {
    pub seen: Option<Arc<FactsIndex>>,
    attached: BTreeSet<String>,
    offered: BTreeSet<String>,
    attached_chars: usize,
}

impl TurnFacts {
    pub fn new(seen: Option<Arc<FactsIndex>>) -> Self {
        Self {
            seen,
            ..Self::default()
        }
    }

    pub fn attached_ids(&self) -> impl Iterator<Item = &str> {
        self.attached.iter().map(String::as_str)
    }

    /// Tools detached in Facts as of the last checkpoint.
    pub fn detached_tools(&self) -> &[String] {
        self.seen
            .as_deref()
            .map(|i| i.detached_tools.as_slice())
            .unwrap_or(&[])
    }

    /// One user message attaching newly matched scoped items (capped per turn; the rest
    /// are offered via `facts_read`), or `None` when nothing new applies.
    pub fn attach(&mut self, touched: &[String]) -> Option<String> {
        let idx = self.seen.clone()?;
        let mut parts = Vec::new();
        for (item, matched) in scoped_matches(&idx.items, touched) {
            if self.attached.contains(&item.id) || self.offered.contains(&item.id) {
                continue;
            }
            let text = attachment_text(item, &matched);
            let n = text.chars().count();
            if self.attached.len() < ATTACH_MAX_PER_TURN
                && self.attached_chars + n <= ATTACH_MAX_CHARS
            {
                self.attached.insert(item.id.clone());
                self.attached_chars += n;
                parts.push(text);
            } else {
                self.offered.insert(item.id.clone());
                parts.push(format!(
                    "[Facts - {} available: {}] applies to {matched}; over this turn's attach \
                     limit, load it with facts_read {{\"id\": \"{}\"}} if relevant.",
                    label(item),
                    item.rel_path,
                    item.id
                ));
            }
        }
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    }

    /// Records the latest index and returns a `[Facts - Guidelines changed]` nudge when the
    /// active guidance differs from what the model last saw.
    pub fn observe(&mut self, now: Arc<FactsIndex>) -> Option<String> {
        let nudge = self
            .seen
            .as_deref()
            .and_then(|seen| change_nudge(seen, &now));
        self.seen = Some(now);
        nudge
    }
}

/// Mid-turn nudge when Facts changed under a running turn (same contract as
/// `constraint_change_nudge`): `None` unless the active set or a body actually changed.
pub fn change_nudge(seen: &FactsIndex, now: &FactsIndex) -> Option<String> {
    if seen.index_hash == now.index_hash || seen.project_id != now.project_id {
        return None;
    }
    let active = |idx: &FactsIndex| -> BTreeMap<String, (String, String)> {
        idx.items
            .iter()
            .filter(|i| i.apply_mode != ApplyMode::OnInvoke && usable(i).is_some())
            .map(|i| (i.id.clone(), (i.etag.clone(), i.rel_path.clone())))
            .collect()
    };
    let (was, is) = (active(seen), active(now));
    let added: Vec<String> = is
        .iter()
        .filter(|(id, _)| !was.contains_key(*id))
        .map(|(id, (_, rel))| format!("- {id} ({rel})"))
        .collect();
    let changed: Vec<String> = is
        .iter()
        .filter(|(id, (etag, _))| was.get(*id).is_some_and(|(e, _)| e != etag))
        .map(|(id, (_, rel))| format!("- {id} ({rel})"))
        .collect();
    let disabled: Vec<String> = was
        .iter()
        .filter(|(id, _)| !is.contains_key(*id))
        .map(|(id, (_, rel))| format!("- {id} ({rel})"))
        .collect();
    if added.is_empty() && changed.is_empty() && disabled.is_empty() {
        return None;
    }
    let mut s = String::from(
        "[Facts - Guidelines changed] The project guidelines changed while you were working \
         (edited on disk or toggled in Facts). Re-check your pending and already promoted \
         edits against them before continuing.\n",
    );
    for (title, list) in [
        ("Added", &added),
        ("Changed", &changed),
        ("Disabled (no longer applies)", &disabled),
    ] {
        if !list.is_empty() {
            s.push_str(&format!("{title}:\n{}\n", list.join("\n")));
        }
    }
    let compiled = compile(&now.items, now.budget.cap_chars as usize);
    s.push_str(compiled.section.trim_start());
    Some(s)
}

/// `facts_read { id }`: the body of an enabled, linked item. Disabled, untrusted and
/// unlinked items are refused so `facts_read` never widens what the prompt may contain.
pub fn read(idx: &FactsIndex, id: &str) -> Value {
    let Some(item) = idx.items.iter().find(|i| i.id == id) else {
        let error = if idx.detected_items.iter().any(|i| i.id == id) {
            "not_linked"
        } else {
            "not_found"
        };
        return json!({
            "ok": false,
            "id": id,
            "error": error,
            "message": "only linked, enabled Facts items can be read; ids are listed in the Facts section of the system prompt",
        });
    };
    if !item.enabled || item.duplicate_of.is_some() {
        let error = if item.duplicate_of.is_some() {
            "duplicate"
        } else {
            "disabled"
        };
        return json!({
            "ok": false,
            "id": id,
            "error": error,
            "enabled_source": item.enabled_source,
            "duplicate_of": item.duplicate_of,
        });
    }
    let Some(body) = item.body.as_deref() else {
        return json!({
            "ok": false,
            "id": id,
            "error": "unreadable",
            "reason": item.read_only_reason,
        });
    };
    let total = body.chars().count();
    let truncated = total > READ_MAX_CHARS;
    let body: String = if truncated {
        body.chars().take(READ_MAX_CHARS).collect()
    } else {
        body.to_string()
    };
    json!({
        "ok": true,
        "id": item.id,
        "kind": item.kind,
        "title": item.title,
        "rel_path": item.rel_path,
        "apply_mode": item.apply_mode,
        "body": body,
        "chars": total,
        "truncated": truncated,
    })
}
