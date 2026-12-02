// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Pure helpers behind Facts editing: lossless frontmatter rewrites, create templates,
//! copy conversion and field validation. File I/O and routing live in `mod.rs`.
//!
//! Structured edits replace known keys in place and keep every other header line (unknown
//! vendor keys, comments, nested YAML) byte-for-byte, so a Facts edit shows up in Human
//! Review as the smallest possible diff.

use super::frontmatter;
use super::glob::Glob;
use super::index::MAX_FILE_BYTES;
use super::model::{ApplyMode, FactItem, FactKind, Origin};
use serde::Serialize;
use serde_json::Value;

pub const MAX_SLUG: usize = 120;

/// A header value Petard writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FmOut {
    Str(String),
    Bool(bool),
    /// Cursor style: `globs: a, b`.
    Globs(Vec<String>),
    /// Copilot style: `applyTo: "a,b"`.
    QuotedGlobs(Vec<String>),
}

/// `(key, None)` removes the key; the first edit for a key wins.
pub type Edit = (&'static str, Option<FmOut>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldWarning {
    pub field: String,
    pub code: &'static str,
    pub message: String,
}

pub fn warn(field: &str, code: &'static str, message: impl Into<String>) -> FieldWarning {
    FieldWarning {
        field: field.into(),
        code,
        message: message.into(),
    }
}

/// CRLF files keep CRLF: client text with bare `\n` only is converted.
pub fn normalize_eol(s: &str, eol: &str) -> String {
    if eol == "\r\n" && !s.contains("\r\n") {
        s.replace('\n', "\r\n")
    } else {
        s.to_string()
    }
}

pub fn eol_of(line_ending: &str) -> &'static str {
    if line_ending == "crlf" {
        "\r\n"
    } else {
        "\n"
    }
}

/// A YAML scalar our parser reads back unchanged (quoted only when needed).
pub fn scalar(s: &str) -> String {
    const LEAD: &[char] = &[
        '!', '&', '*', '[', ']', '{', '}', '|', '>', '\'', '"', '%', '@', '`', '#', ',', '?', '-',
        ':',
    ];
    let lower = s.to_ascii_lowercase();
    let needs = s.is_empty()
        || s != s.trim()
        || s.starts_with(LEAD)
        || s.contains(": ")
        || s.contains(" #")
        || s.ends_with(':')
        || matches!(
            lower.as_str(),
            "true" | "false" | "yes" | "no" | "on" | "off" | "null" | "~"
        )
        || s.parse::<f64>().is_ok();
    if !needs {
        s.to_string()
    } else if !s.contains('"') {
        format!("\"{s}\"")
    } else if !s.contains('\'') {
        format!("'{s}'")
    } else {
        format!("\"{}\"", s.replace('"', "\\\""))
    }
}

fn render(key: &str, v: &FmOut, eol: &str) -> String {
    let block = |g: &[String]| {
        let mut out = format!("{key}:{eol}");
        for p in g {
            out.push_str(&format!("  - \"{p}\"{eol}"));
        }
        out
    };
    match v {
        FmOut::Str(s) => format!("{key}: {}{eol}", scalar(s)),
        FmOut::Bool(b) => format!("{key}: {b}{eol}"),
        FmOut::Globs(g) if g.iter().any(|p| p.contains(',')) => block(g),
        FmOut::Globs(g) => format!("{key}: {}{eol}", g.join(", ")),
        FmOut::QuotedGlobs(g) if g.iter().any(|p| p.contains(',')) => block(g),
        FmOut::QuotedGlobs(g) => format!("{key}: \"{}\"{eol}", g.join(",")),
    }
}

/// Byte offset where the trailing top-level blank / comment lines of an entry start (those
/// belong to the layout, not to the value, and survive a replace).
fn tail_start(raw: &str) -> usize {
    let lines: Vec<&str> = raw.split_inclusive('\n').collect();
    let mut start = raw.len();
    for line in lines.iter().skip(1).rev() {
        let t = line.trim();
        let layout = !line.starts_with([' ', '\t']) && (t.is_empty() || t.starts_with('#'));
        if !layout {
            break;
        }
        start -= line.len();
    }
    start
}

/// Applies header `edits` and an optional new `body` to `text` (BOM already stripped).
/// Keys not edited keep their exact bytes; new keys go last. A header Petard cannot parse
/// is only rewritten through raw edits.
pub fn apply_edits(
    text: &str,
    edits: &[Edit],
    body: Option<&str>,
    eol: &str,
) -> Result<String, String> {
    let parsed = frontmatter::parse(text);
    if !edits.is_empty()
        && parsed
            .diagnostics
            .iter()
            .any(|d| d.code == "frontmatter_parse")
    {
        return Err(
            "the frontmatter has lines Petard cannot parse; fix it with a raw_text edit".into(),
        );
    }
    let new_body = body
        .map(|b| normalize_eol(b, eol))
        .unwrap_or_else(|| parsed.body.to_string());
    let Some(fm) = parsed.frontmatter else {
        let adds: String = edits
            .iter()
            .filter_map(|(k, v)| v.as_ref().map(|v| render(k, v, eol)))
            .collect();
        if adds.is_empty() {
            return Ok(new_body);
        }
        return Ok(format!("---{eol}{adds}---{eol}{new_body}"));
    };
    let open = if text.starts_with("---\r\n") {
        "---\r\n"
    } else {
        "---\n"
    };
    let header_end = open.len() + fm.raw.len();
    let close = &text[header_end..text.len() - parsed.body.len()];
    let mut out = String::new();
    let mut done: Vec<&str> = Vec::new();
    for e in &fm.entries {
        let Some((key, v)) = edits.iter().find(|(k, _)| *k == e.key && !k.is_empty()) else {
            out.push_str(&e.raw);
            continue;
        };
        if !done.contains(key) {
            if let Some(v) = v {
                out.push_str(&render(key, v, eol));
            }
            done.push(key);
        }
        out.push_str(&e.raw[tail_start(&e.raw)..]);
    }
    let mut seen: Vec<&str> = Vec::new();
    for (k, v) in edits {
        if done.contains(k) || seen.contains(k) {
            continue;
        }
        seen.push(k);
        if let Some(v) = v {
            out.push_str(&render(k, v, eol));
        }
    }
    if out.trim().is_empty() && fm.raw.trim() != "" {
        return Ok(new_body);
    }
    Ok(format!("{open}{out}{close}{new_body}"))
}

pub fn validate_slug(slug: &str) -> Option<FieldWarning> {
    let ok = !slug.is_empty()
        && slug.len() <= MAX_SLUG
        && slug.split('-').all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        });
    (!ok).then(|| {
        warn(
            "slug",
            "bad_slug",
            format!("slug must be kebab-case ASCII (a-z, 0-9, -), 1..={MAX_SLUG} chars"),
        )
    })
}

/// Lowercase kebab-case slug for a copy (`fe:component` -> `fe-component`).
pub fn sanitize_slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out: String = out.trim_matches('-').chars().take(MAX_SLUG).collect();
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() {
        "item".into()
    } else {
        out
    }
}

pub fn parse_apply_mode(s: &str) -> Option<ApplyMode> {
    Some(match s {
        "always" => ApplyMode::Always,
        "auto_glob" => ApplyMode::AutoGlob,
        "agent_requested" => ApplyMode::AgentRequested,
        "manual" => ApplyMode::Manual,
        _ => return None,
    })
}

/// An array of strings or one comma-separated string.
pub fn parse_globs(v: &Value) -> Option<Vec<String>> {
    let list: Vec<String> = match v {
        Value::String(s) => s.split(',').map(|p| p.trim().to_string()).collect(),
        Value::Array(a) => a
            .iter()
            .map(|x| x.as_str().map(|s| s.trim().to_string()))
            .collect::<Option<_>>()?,
        _ => return None,
    };
    Some(list.into_iter().filter(|p| !p.is_empty()).collect())
}

pub fn validate_globs(globs: &[String], field: &str) -> Vec<FieldWarning> {
    globs
        .iter()
        .filter_map(|g| {
            let bad = g.contains(['\n', '\r', '"']) || !balanced(g) || Glob::new(g).is_none();
            bad.then(|| warn(field, "bad_glob", format!("`{g}` is not a valid glob")))
        })
        .collect()
}

/// `[..]` classes and `{..}` alternatives must close (the matcher would read them as text).
fn balanced(g: &str) -> bool {
    let (mut sq, mut br) = (0i32, 0i32);
    for c in g.chars() {
        match c {
            '[' if sq > 0 => return false,
            '[' => sq += 1,
            ']' if sq > 0 => sq -= 1,
            '{' => br += 1,
            '}' => {
                br -= 1;
                if br < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    sq == 0 && br == 0
}

fn single_line(field: &str, s: &str) -> Option<FieldWarning> {
    s.contains(['\n', '\r'])
        .then(|| warn(field, "single_line", format!("{field} must be one line")))
}

/// Header edits that make a rule of `origin` behave as `mode` (Cursor / Petard keys,
/// Copilot `applyTo`, Windsurf `trigger`). `globs: None` keeps the file's globs.
pub fn rule_mode_edits(
    origin: Origin,
    mode: Option<ApplyMode>,
    globs: Option<Vec<String>>,
    existing_globs: &[String],
    has_desc: bool,
) -> Result<Vec<Edit>, Vec<FieldWarning>> {
    let mut w = Vec::new();
    if let Some(g) = &globs {
        w.extend(validate_globs(g, "rule_meta.globs"));
    }
    let effective = globs.clone().unwrap_or_else(|| existing_globs.to_vec());
    let need_globs = |w: &mut Vec<FieldWarning>| {
        if effective.is_empty() {
            w.push(warn(
                "rule_meta.globs",
                "globs_required",
                "auto_glob needs at least one glob",
            ));
        }
    };
    let need_desc = |w: &mut Vec<FieldWarning>| {
        if !has_desc {
            w.push(warn(
                "description",
                "description_required",
                "agent_requested rules need a description",
            ));
        }
    };
    let glob_edit = |key: &'static str, quoted: bool| -> Option<Edit> {
        let g = globs.clone()?;
        Some(if g.is_empty() {
            (key, None)
        } else if quoted {
            (key, Some(FmOut::QuotedGlobs(g)))
        } else {
            (key, Some(FmOut::Globs(g)))
        })
    };
    let mut e: Vec<Edit> = Vec::new();
    match origin {
        Origin::Copilot => match mode {
            Some(ApplyMode::Always) => {
                e.push(("applyTo", Some(FmOut::QuotedGlobs(vec!["**".into()]))))
            }
            Some(ApplyMode::AutoGlob) => {
                need_globs(&mut w);
                e.extend(glob_edit("applyTo", true));
            }
            Some(ApplyMode::Manual) => e.push(("applyTo", None)),
            Some(_) => w.push(warn(
                "rule_meta.apply_mode",
                "unsupported_apply_mode",
                "Copilot instructions support always, auto_glob and manual",
            )),
            None => e.extend(glob_edit("applyTo", true)),
        },
        Origin::Windsurf => {
            let trigger = |t: &str| ("trigger", Some(FmOut::Str(t.into())));
            match mode {
                Some(ApplyMode::Always) => e.push(trigger("always_on")),
                Some(ApplyMode::AutoGlob) => {
                    need_globs(&mut w);
                    e.push(trigger("glob"));
                }
                Some(ApplyMode::AgentRequested) => {
                    need_desc(&mut w);
                    e.push(trigger("model_decision"));
                }
                Some(ApplyMode::Manual) => e.push(trigger("manual")),
                Some(_) => w.push(warn(
                    "rule_meta.apply_mode",
                    "unsupported_apply_mode",
                    "rules support always, auto_glob, agent_requested and manual",
                )),
                None => {}
            }
            e.extend(glob_edit("globs", false));
        }
        _ => {
            let always = |b: bool| ("alwaysApply", Some(FmOut::Bool(b)));
            match mode {
                Some(ApplyMode::Always) => {
                    e.push(always(true));
                    e.extend(glob_edit("globs", false));
                }
                Some(ApplyMode::AutoGlob) => {
                    need_globs(&mut w);
                    e.push(always(false));
                    e.extend(glob_edit("globs", false));
                }
                Some(ApplyMode::AgentRequested) => {
                    need_desc(&mut w);
                    e.push(always(false));
                    e.push(("globs", None));
                }
                Some(ApplyMode::Manual) => {
                    e.push(always(false));
                    e.push(("globs", None));
                    e.push(("description", None));
                }
                Some(_) => w.push(warn(
                    "rule_meta.apply_mode",
                    "unsupported_apply_mode",
                    "rules support always, auto_glob, agent_requested and manual",
                )),
                None => e.extend(glob_edit("globs", false)),
            }
        }
    }
    if w.is_empty() {
        Ok(e)
    } else {
        Err(w)
    }
}

/// A validated structured `PUT`: header edits, the new body, and the apply mode the client
/// asked for (echoed back as a warning when the file derives a different one).
#[derive(Debug, Default)]
pub struct Structured {
    pub edits: Vec<Edit>,
    pub body: Option<String>,
    pub apply_mode: Option<ApplyMode>,
}

fn opt_str(v: &Value, field: &str, w: &mut Vec<FieldWarning>) -> Option<Option<String>> {
    match v {
        Value::Null => Some(None),
        Value::String(s) if s.trim().is_empty() => Some(None),
        Value::String(s) => match single_line(field, s) {
            Some(x) => {
                w.push(x);
                None
            }
            None => Some(Some(s.trim().to_string())),
        },
        _ => {
            w.push(warn(field, "bad_type", format!("{field} must be a string")));
            None
        }
    }
}

/// Parses `body`, `title`, `description`, `rule_meta` and `command_meta` of a `PUT`.
pub fn structured(item: &FactItem, req: &Value) -> Result<Structured, Vec<FieldWarning>> {
    let mut w = Vec::new();
    let mut out = Structured::default();
    let kind = item.kind;
    let rule_meta = req.get("rule_meta").filter(|v| !v.is_null());
    let command_meta = req.get("command_meta").filter(|v| !v.is_null());

    match req.get("body") {
        None => {}
        Some(Value::String(b)) => out.body = Some(b.clone()),
        Some(_) => w.push(warn("body", "bad_type", "body must be a string")),
    }

    let desc_value = req
        .get("description")
        .map(|v| ("description", v))
        .or_else(|| {
            rule_meta
                .and_then(|m| m.get("description"))
                .map(|v| ("rule_meta.description", v))
        })
        .or_else(|| {
            command_meta
                .and_then(|m| m.get("description"))
                .map(|v| ("command_meta.description", v))
        });
    let mut desc_edit: Option<Option<String>> = None;
    if let Some((field, v)) = desc_value {
        if kind == FactKind::Guideline {
            w.push(warn(
                field,
                "not_editable",
                "guidelines have no description",
            ));
        } else {
            desc_edit = opt_str(v, field, &mut w);
        }
    }

    if let Some(v) = req.get("title") {
        if kind == FactKind::Skill {
            match opt_str(v, "title", &mut w) {
                Some(Some(t)) => out.edits.push(("name", Some(FmOut::Str(t)))),
                Some(None) => w.push(warn("title", "required", "skills need a name")),
                None => {}
            }
        } else {
            w.push(warn(
                "title",
                "not_editable",
                "the title comes from the file; edit its first heading in body",
            ));
        }
    }
    if let Some(d) = &desc_edit {
        out.edits.push(("description", d.clone().map(FmOut::Str)));
    }

    if let Some(m) = command_meta {
        if let Some(v) = m.get("argument_hint") {
            if kind == FactKind::Command {
                if let Some(h) = opt_str(v, "command_meta.argument_hint", &mut w) {
                    out.edits.push(("argument-hint", h.map(FmOut::Str)));
                }
            } else {
                w.push(warn(
                    "command_meta.argument_hint",
                    "not_editable",
                    "only commands take an argument hint",
                ));
            }
        }
    }

    if let Some(m) = rule_meta {
        let mode = match m.get("apply_mode") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_str().and_then(parse_apply_mode) {
                Some(mode) => Some(mode),
                None => {
                    w.push(warn(
                        "rule_meta.apply_mode",
                        "bad_apply_mode",
                        "apply_mode must be always, auto_glob, agent_requested or manual",
                    ));
                    None
                }
            },
        };
        let globs = match m.get("globs") {
            None => None,
            Some(Value::Null) => Some(Vec::new()),
            Some(v) => match parse_globs(v) {
                Some(g) => Some(g),
                None => {
                    w.push(warn(
                        "rule_meta.globs",
                        "bad_type",
                        "globs must be an array of strings or a comma-separated string",
                    ));
                    None
                }
            },
        };
        if kind != FactKind::Rule {
            if mode.is_some() || globs.is_some() {
                w.push(warn(
                    "rule_meta",
                    "not_editable",
                    "only rules have rule_meta",
                ));
            }
        } else if mode.is_some() || globs.is_some() {
            let (existing, had_desc) = item
                .rule_meta
                .as_ref()
                .map(|r| (r.globs.clone(), r.description.is_some()))
                .unwrap_or_default();
            let has_desc = desc_edit.as_ref().map(Option::is_some).unwrap_or(had_desc);
            match rule_mode_edits(item.origin, mode, globs, &existing, has_desc) {
                Ok(e) => out.edits.extend(e),
                Err(e) => w.extend(e),
            }
            out.apply_mode = mode;
        }
    }

    if !w.is_empty() {
        return Err(w);
    }
    if out.edits.is_empty() && out.body.is_none() {
        return Err(vec![warn(
            "body",
            "nothing_to_change",
            "send raw_text, body, title, description, rule_meta or command_meta",
        )]);
    }
    Ok(out)
}

pub fn too_large(bytes: usize) -> Option<FieldWarning> {
    (bytes as u64 > MAX_FILE_BYTES).then(|| {
        warn(
            "body",
            "too_large",
            format!("{bytes} bytes exceeds the 256 KiB Facts limit"),
        )
    })
}

/// Where `POST /facts/items` writes for `target` + `kind`.
pub fn create_path(target: &str, kind: FactKind, slug: &str) -> Result<String, FieldWarning> {
    use FactKind::*;
    let rel = match (target, kind) {
        ("petard", Guideline) => format!(".petard/guidelines/{slug}.md"),
        ("petard", Rule) => format!(".petard/rules/{slug}.md"),
        ("petard", Command) => format!(".petard/commands/{slug}.md"),
        ("petard", Skill) => format!(".petard/skills/{slug}/SKILL.md"),
        ("petard", Doc) => format!(".petard/docs/{slug}.md"),
        ("cursor_rule", Rule) => format!(".cursor/rules/{slug}.mdc"),
        ("cursor_command", Command) => format!(".cursor/commands/{slug}.md"),
        ("cursor_skill", Skill) => format!(".cursor/skills/{slug}/SKILL.md"),
        ("claude_command", Command) => format!(".claude/commands/{slug}.md"),
        ("copilot_instructions", Rule) => format!(".github/instructions/{slug}.instructions.md"),
        ("agents_md", Guideline) => "AGENTS.md".into(),
        (
            "cursor_rule" | "cursor_command" | "cursor_skill" | "claude_command"
            | "copilot_instructions" | "agents_md",
            _,
        ) => {
            return Err(warn(
                "target",
                "kind_mismatch",
                format!("target {target} cannot hold a {}", kind.as_str()),
            ))
        }
        _ => {
            return Err(warn(
                "target",
                "bad_target",
                "target must be petard, cursor_rule, cursor_command, cursor_skill, claude_command, copilot_instructions or agents_md",
            ))
        }
    };
    Ok(rel)
}

pub fn parse_kind(s: &str) -> Option<FactKind> {
    Some(match s {
        "guideline" => FactKind::Guideline,
        "rule" => FactKind::Rule,
        "command" => FactKind::Command,
        "skill" => FactKind::Skill,
        "doc" => FactKind::Doc,
        _ => return None,
    })
}

/// A validated `POST /facts/items`.
#[derive(Debug)]
pub struct CreatePlan {
    pub rel: String,
    pub text: String,
}

/// `{ kind, target?, slug, title?, description?, globs?, apply_mode?, argument_hint?, body? }`.
pub fn create_plan(req: &Value) -> Result<CreatePlan, Vec<FieldWarning>> {
    let s = |k: &str| req.get(k).and_then(Value::as_str).map(str::trim);
    let mut w = Vec::new();
    let Some(kind) = s("kind").and_then(parse_kind) else {
        return Err(vec![warn(
            "kind",
            "bad_kind",
            "kind must be guideline, rule, command or skill",
        )]);
    };
    let target = s("target").unwrap_or("petard");
    let slug = s("slug").unwrap_or("");
    if target != "agents_md" {
        if let Some(x) = validate_slug(slug) {
            w.push(x);
        }
        if kind == FactKind::Command && super::commands::is_builtin(slug) {
            w.push(warn(
                "slug",
                "collides_with_builtin",
                format!("/{slug} is a built-in composer command; pick another slug"),
            ));
        }
    }
    let rel = match create_path(target, kind, slug) {
        Ok(r) => r,
        Err(x) => {
            w.push(x);
            String::new()
        }
    };
    let origin = match super::detect::classify(&rel) {
        Some(super::detect::Candidate::Fact(spec)) => spec.origin,
        _ if !w.is_empty() => Origin::Petard,
        _ => {
            w.push(warn(
                "target",
                "path_not_allowed",
                format!("{rel} is not a Facts path"),
            ));
            Origin::Petard
        }
    };
    let title = s("title").filter(|t| !t.is_empty());
    if let Some(x) = title.and_then(|t| single_line("title", t)) {
        w.push(x);
    }
    let desc = s("description").filter(|d| !d.is_empty());
    if let Some(x) = desc.and_then(|d| single_line("description", d)) {
        w.push(x);
    }
    let body = match req.get("body") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(b)) => b.clone(),
        Some(_) => {
            w.push(warn("body", "bad_type", "body must be a string"));
            String::new()
        }
    };

    let mut edits: Vec<Edit> = Vec::new();
    match kind {
        FactKind::Guideline | FactKind::Doc => {
            if desc.is_some() {
                w.push(warn(
                    "description",
                    "not_editable",
                    format!("{}s have no description", kind.as_str()),
                ));
            }
        }
        FactKind::Rule => {
            let globs = match req.get("globs") {
                None | Some(Value::Null) => Vec::new(),
                Some(v) => parse_globs(v).unwrap_or_else(|| {
                    w.push(warn("globs", "bad_type", "globs must be strings"));
                    Vec::new()
                }),
            };
            let mode = match s("apply_mode") {
                None => {
                    if globs.is_empty() {
                        ApplyMode::Always
                    } else {
                        ApplyMode::AutoGlob
                    }
                }
                Some(m) => parse_apply_mode(m).unwrap_or_else(|| {
                    w.push(warn(
                        "apply_mode",
                        "bad_apply_mode",
                        "apply_mode must be always, auto_glob, agent_requested or manual",
                    ));
                    ApplyMode::Always
                }),
            };
            if let Some(d) = desc {
                edits.push(("description", Some(FmOut::Str(d.into()))));
            }
            let g = (!globs.is_empty()).then_some(globs);
            match rule_mode_edits(origin, Some(mode), g, &[], desc.is_some()) {
                Ok(e) => edits.extend(e.into_iter().filter(|(_, v)| v.is_some())),
                Err(e) => w.extend(e.into_iter().map(|mut x| {
                    x.field = x.field.trim_start_matches("rule_meta.").to_string();
                    x
                })),
            }
        }
        FactKind::Command => {
            if let Some(d) = desc {
                edits.push(("description", Some(FmOut::Str(d.into()))));
            }
            if let Some(h) = s("argument_hint").filter(|h| !h.is_empty()) {
                match single_line("argument_hint", h) {
                    Some(x) => w.push(x),
                    None => edits.push(("argument-hint", Some(FmOut::Str(h.into())))),
                }
            }
        }
        FactKind::Skill => {
            edits.push(("name", Some(FmOut::Str(title.unwrap_or(slug).into()))));
            match desc {
                Some(d) => edits.push(("description", Some(FmOut::Str(d.into())))),
                None => w.push(warn(
                    "description",
                    "description_required",
                    "skills need a description so the agent knows when to load them",
                )),
            }
        }
    }
    if !w.is_empty() {
        return Err(w);
    }
    let mut body = body;
    if matches!(kind, FactKind::Guideline | FactKind::Doc) {
        if let Some(t) = title.filter(|_| !body.trim_start().starts_with("# ")) {
            body = if body.trim().is_empty() {
                format!("# {t}\n")
            } else {
                format!("# {t}\n\n{body}")
            };
        }
    }
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    let text = apply_edits("", &edits, Some(&body), "\n")
        .map_err(|m| vec![warn("body", "bad_body", m)])?;
    if let Some(x) = too_large(text.len()) {
        return Err(vec![x]);
    }
    Ok(CreatePlan { rel, text })
}

/// `.petard/` destination and text for a copy of `item`. Rules are rewritten to Petard
/// keys so the copy applies the way the source did; the note explains anything lost.
pub fn copy_plan(item: &FactItem, raw: &str) -> (String, String, Option<String>) {
    let slug = sanitize_slug(&item.slug);
    let rel = match item.kind {
        FactKind::Guideline => format!(".petard/guidelines/{slug}.md"),
        FactKind::Rule => format!(".petard/rules/{slug}.md"),
        FactKind::Command => format!(".petard/commands/{slug}.md"),
        FactKind::Skill => format!(".petard/skills/{slug}/SKILL.md"),
        FactKind::Doc => format!(".petard/docs/{slug}.md"),
    };
    let mut note = None;
    let text = match (item.kind, &item.rule_meta) {
        (FactKind::Rule, Some(meta)) => {
            let eol = eol_of(item.line_ending);
            let globs = (meta.apply_mode == ApplyMode::AutoGlob).then(|| meta.globs.clone());
            let mut edits = rule_mode_edits(
                Origin::Petard,
                Some(meta.apply_mode),
                globs,
                &meta.globs,
                meta.description.is_some(),
            )
            .unwrap_or_else(|_| {
                note = Some("apply mode could not be carried over".to_string());
                Vec::new()
            });
            edits.extend([("applyTo", None), ("trigger", None)]);
            apply_edits(raw, &edits, None, eol).unwrap_or_else(|e| {
                note = Some(format!("copied verbatim: {e}"));
                raw.to_string()
            })
        }
        _ => {
            if item.apply_mode == ApplyMode::PathScoped {
                note = Some(format!(
                    "scoped to {}/ in the repo; the copy applies to the whole project",
                    item.scope_dir.as_deref().unwrap_or("")
                ));
            }
            raw.to_string()
        }
    };
    (rel, text, note)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LF: &str = "\n";

    #[test]
    fn scalars_quote_only_when_needed() {
        assert_eq!(scalar("Enforce layers"), "Enforce layers");
        assert_eq!(scalar("a: b"), "\"a: b\"");
        assert_eq!(scalar("true"), "\"true\"");
        assert_eq!(scalar(""), "\"\"");
        assert_eq!(scalar("say \"hi\": now"), "'say \"hi\": now'");
        assert_eq!(scalar("*.rs"), "\"*.rs\"");
    }

    #[test]
    fn edits_replace_in_place_and_keep_unknown_keys_and_comments() {
        let src = "---\ndescription: old\n# note\nx-vendor:\n  nested: 1\nglobs: a.rs\nalwaysApply: false\n---\n# Body\n";
        let out = apply_edits(
            src,
            &[
                ("description", Some(FmOut::Str("new one".into()))),
                ("globs", None),
                ("alwaysApply", Some(FmOut::Bool(true))),
            ],
            None,
            LF,
        )
        .unwrap();
        assert_eq!(
            out,
            "---\ndescription: new one\n# note\nx-vendor:\n  nested: 1\nalwaysApply: true\n---\n# Body\n"
        );
    }

    #[test]
    fn edits_keep_crlf_and_append_new_keys() {
        let src = "---\r\nname: x\r\nlicense: MIT # c\r\n---\r\nbody\r\n";
        let out = apply_edits(
            src,
            &[("description", Some(FmOut::Str("d".into())))],
            Some("new\nbody\n"),
            "\r\n",
        )
        .unwrap();
        assert_eq!(
            out,
            "---\r\nname: x\r\nlicense: MIT # c\r\ndescription: d\r\n---\r\nnew\r\nbody\r\n"
        );
    }

    #[test]
    fn header_is_created_and_dropped_as_needed() {
        let out = apply_edits(
            "# T\n",
            &[("alwaysApply", Some(FmOut::Bool(true)))],
            None,
            LF,
        );
        assert_eq!(out.unwrap(), "---\nalwaysApply: true\n---\n# T\n");
        let out = apply_edits("---\nglobs: a\n---\nB\n", &[("globs", None)], None, LF);
        assert_eq!(out.unwrap(), "B\n");
        let out = apply_edits("plain\n", &[("globs", None)], Some("x\n"), LF);
        assert_eq!(out.unwrap(), "x\n");
    }

    #[test]
    fn unparseable_header_refuses_structured_edits_but_allows_body_only() {
        let src = "---\njust words\n---\nB\n";
        assert!(apply_edits(src, &[("globs", None)], None, LF).is_err());
        assert_eq!(
            apply_edits(src, &[], Some("C\n"), LF).unwrap(),
            "---\njust words\n---\nC\n"
        );
    }

    #[test]
    fn globs_render_in_each_convention() {
        let g = vec!["src/**/*.rs".to_string(), "tests/*.rs".to_string()];
        assert_eq!(
            render("globs", &FmOut::Globs(g.clone()), LF),
            "globs: src/**/*.rs, tests/*.rs\n"
        );
        assert_eq!(
            render("applyTo", &FmOut::QuotedGlobs(g), LF),
            "applyTo: \"src/**/*.rs,tests/*.rs\"\n"
        );
        let braces = vec!["*.{ts,tsx}".to_string()];
        let out = render("globs", &FmOut::Globs(braces.clone()), LF);
        assert_eq!(out, "globs:\n  - \"*.{ts,tsx}\"\n");
        let back = frontmatter::parse(&format!("---\n{out}---\n"))
            .frontmatter
            .unwrap()
            .get_list("globs");
        assert_eq!(back, braces);
    }

    #[test]
    fn rule_modes_map_to_each_origin() {
        let g = Some(vec!["*.rs".to_string()]);
        let e = rule_mode_edits(Origin::Cursor, Some(ApplyMode::Manual), None, &[], true).unwrap();
        assert_eq!(
            e,
            vec![
                ("alwaysApply", Some(FmOut::Bool(false))),
                ("globs", None),
                ("description", None)
            ]
        );
        let e = rule_mode_edits(
            Origin::Copilot,
            Some(ApplyMode::AutoGlob),
            g.clone(),
            &[],
            false,
        )
        .unwrap();
        assert_eq!(
            e,
            vec![("applyTo", Some(FmOut::QuotedGlobs(vec!["*.rs".into()])))]
        );
        let e =
            rule_mode_edits(Origin::Windsurf, Some(ApplyMode::Always), None, &[], false).unwrap();
        assert_eq!(e, vec![("trigger", Some(FmOut::Str("always_on".into())))]);
        let errs = rule_mode_edits(Origin::Cursor, Some(ApplyMode::AutoGlob), None, &[], false)
            .unwrap_err();
        assert_eq!(errs[0].code, "globs_required");
        let errs = rule_mode_edits(
            Origin::Cursor,
            Some(ApplyMode::AgentRequested),
            None,
            &[],
            false,
        )
        .unwrap_err();
        assert_eq!(errs[0].code, "description_required");
        let errs = rule_mode_edits(
            Origin::Copilot,
            Some(ApplyMode::AgentRequested),
            None,
            &[],
            true,
        )
        .unwrap_err();
        assert_eq!(errs[0].code, "unsupported_apply_mode");
    }

    #[test]
    fn slugs_validate_and_sanitize() {
        assert!(validate_slug("house-style-2").is_none());
        for bad in [
            "",
            "Upper",
            "a--b",
            "-a",
            "a-",
            "a_b",
            "a b",
            &"x".repeat(121),
        ] {
            assert!(validate_slug(bad).is_some(), "{bad}");
        }
        assert_eq!(sanitize_slug("fe:component"), "fe-component");
        assert_eq!(sanitize_slug("AGENTS"), "agents");
        assert_eq!(sanitize_slug("::"), "item");
    }

    #[test]
    fn create_plans_write_the_right_paths_and_headers() {
        let p = create_plan(&serde_json::json!({
            "kind": "rule", "target": "cursor_rule", "slug": "rust-style",
            "description": "Rust style", "globs": ["src/**/*.rs"], "body": "Use rustfmt."
        }))
        .unwrap();
        assert_eq!(p.rel, ".cursor/rules/rust-style.mdc");
        assert_eq!(
            p.text,
            "---\ndescription: Rust style\nalwaysApply: false\nglobs: src/**/*.rs\n---\nUse rustfmt.\n"
        );
        let p = create_plan(&serde_json::json!({
            "kind": "guideline", "slug": "house", "title": "House style", "body": "Be brief."
        }))
        .unwrap();
        assert_eq!(p.rel, ".petard/guidelines/house.md");
        assert_eq!(p.text, "# House style\n\nBe brief.\n");
        let p = create_plan(&serde_json::json!({
            "kind": "skill", "slug": "pdf", "description": "Read PDFs", "body": "Steps"
        }))
        .unwrap();
        assert_eq!(p.rel, ".petard/skills/pdf/SKILL.md");
        assert_eq!(
            p.text,
            "---\nname: pdf\ndescription: Read PDFs\n---\nSteps\n"
        );
        let p = create_plan(&serde_json::json!({
            "kind": "rule", "target": "copilot_instructions", "slug": "ts", "body": "x"
        }))
        .unwrap();
        assert_eq!(p.text, "---\napplyTo: \"**\"\n---\nx\n");

        let codes = |v: Value| -> Vec<&'static str> {
            create_plan(&v)
                .unwrap_err()
                .into_iter()
                .map(|w| w.code)
                .collect()
        };
        assert_eq!(codes(serde_json::json!({"kind": "x"})), ["bad_kind"]);
        assert_eq!(
            codes(serde_json::json!({"kind": "command", "slug": "help"})),
            ["collides_with_builtin"]
        );
        assert_eq!(
            codes(serde_json::json!({"kind": "rule", "target": "cursor_command", "slug": "a"})),
            ["kind_mismatch"]
        );
        assert_eq!(
            codes(serde_json::json!({"kind": "skill", "slug": "a"})),
            ["description_required"]
        );
        assert_eq!(
            codes(serde_json::json!({"kind": "rule", "slug": "a", "apply_mode": "auto_glob"})),
            ["globs_required"]
        );
        assert_eq!(
            codes(serde_json::json!({"kind": "rule", "slug": "a", "globs": ["a[b"]})),
            ["bad_glob"]
        );
    }
}
