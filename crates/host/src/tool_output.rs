// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! What chat shows of a tool call beyond its 512-character previews (#982):
//!
//! - the full output, rendered once as readable text, secret-scrubbed, capped at
//!   [`OUTPUT_CAP`] per call and kept in a bounded [`Store`] that
//!   `GET /chat/tool_output?id=` reads;
//! - a structured edit (`path`, `old`, `new`) for `workspace_patch` and `workspace_write`,
//!   capped by lines and bytes and scrubbed the same way, so the diff card never has to
//!   parse a truncated argument preview.
//!
//! Scrubbing is the shared text redaction (`text_guard::redact_text`, #855) applied line by
//! line, keeping each line's indentation, plus any value whose key names a secret.

use crate::text_guard;
use serde_json::{json, Value};
use std::collections::VecDeque;

/// Longest full output kept for one call.
pub(crate) const OUTPUT_CAP: usize = 64 * 1024;
/// Most bytes of full output kept for one turn; its oldest outputs go first.
pub(crate) const TURN_CAP: usize = 4 * 1024 * 1024;
/// Most bytes kept across turns; the oldest outputs go first.
pub(crate) const STORE_CAP: usize = 16 * 1024 * 1024;
/// Of a capped output, the head kept; the rest of the cap is its tail (where a failed
/// build's last error is).
const HEAD_KEEP: usize = 16 * 1024;
/// Most lines and bytes per side of a structured edit.
pub(crate) const EDIT_MAX_LINES: usize = 200;
pub(crate) const EDIT_MAX_BYTES: usize = 16 * 1024;

/// `line` with secret-looking parts redacted; leading whitespace is kept.
fn scrub_line(line: &str) -> String {
    let rest = line.trim_start();
    if rest.is_empty() {
        return String::new();
    }
    let lead = &line[..line.len() - rest.len()];
    let lead: String = lead
        .chars()
        .map(|c| if c == '\t' { c } else { ' ' })
        .collect();
    format!("{lead}{}", text_guard::redact_text(rest, usize::MAX / 8))
}

/// Every line of `text` scrubbed ([`scrub_line`]).
pub(crate) fn scrub(text: &str) -> String {
    text.split('\n')
        .map(|l| scrub_line(l.strip_suffix('\r').unwrap_or(l)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The largest char boundary at or below `i`.
fn floor_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// `text` within [`OUTPUT_CAP`]: its head and its tail, cut at line ends where there are
/// some, with the bytes left out named between them.
fn cap(text: &str) -> String {
    if text.len() <= OUTPUT_CAP {
        return text.to_string();
    }
    let head_end = floor_boundary(text, HEAD_KEEP);
    let head_end = text[..head_end].rfind('\n').unwrap_or(head_end);
    let tail_from = floor_boundary(text, text.len() - (OUTPUT_CAP - HEAD_KEEP - 64));
    let tail_from = text[tail_from..]
        .find('\n')
        .map_or(tail_from, |i| tail_from + i + 1);
    let omitted = tail_from - head_end;
    format!(
        "{}\n... [{omitted} bytes omitted] ...\n{}",
        &text[..head_end],
        &text[tail_from..]
    )
}

fn scalar(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `v` as indented `key: value` text; multi-line strings become indented blocks, and a
/// value whose key names a secret is `[redacted]`.
fn render(v: &Value, indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    let block = |s: &str, out: &mut String| {
        for line in s.lines() {
            out.push_str(&pad);
            out.push_str("  ");
            out.push_str(line);
            out.push('\n');
        }
    };
    match v {
        Value::Object(map) => {
            for (k, val) in map {
                match val {
                    _ if text_guard::names_secret(k) => {
                        out.push_str(&format!("{pad}{k}: [redacted]\n"));
                    }
                    Value::String(s) if s.contains('\n') => {
                        out.push_str(&format!("{pad}{k}:\n"));
                        block(s, out);
                    }
                    Value::Object(m) if !m.is_empty() => {
                        out.push_str(&format!("{pad}{k}:\n"));
                        render(val, indent + 2, out);
                    }
                    Value::Array(a) if !a.is_empty() => {
                        out.push_str(&format!("{pad}{k}:\n"));
                        render(val, indent + 2, out);
                    }
                    other => out.push_str(&format!("{pad}{k}: {}\n", scalar(other))),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::String(s) if s.contains('\n') => {
                        out.push_str(&format!("{pad}-\n"));
                        block(s, out);
                    }
                    Value::Object(m) if !m.is_empty() => {
                        out.push_str(&format!("{pad}-\n"));
                        render(item, indent + 2, out);
                    }
                    Value::Array(a) if !a.is_empty() => {
                        out.push_str(&format!("{pad}-\n"));
                        render(item, indent + 2, out);
                    }
                    other => out.push_str(&format!("{pad}- {}\n", scalar(other))),
                }
            }
        }
        other => {
            out.push_str(&scalar(other));
            out.push('\n');
        }
    }
}

/// A tool result as chat's "Show full output" text: rendered once, capped, scrubbed.
pub(crate) fn full_text(result: &Value) -> String {
    let mut out = String::new();
    render(result, 0, &mut out);
    scrub(cap(out.trim_end()).as_str())
}

/// Whether `result` says more than its 512-character preview shows.
pub(crate) fn exceeds_preview(result: &Value, preview_cap: usize) -> bool {
    serde_json::to_string(result).is_ok_and(|s| s.trim().chars().count() > preview_cap)
}

/// One side of an edit within [`EDIT_MAX_LINES`] and [`EDIT_MAX_BYTES`], scrubbed; and
/// whether anything was left out.
fn edit_side(s: &str) -> (String, bool) {
    let mut out = String::new();
    let mut cut = false;
    for (n, line) in s.split('\n').enumerate() {
        if n >= EDIT_MAX_LINES || out.len() + line.len() + 1 > EDIT_MAX_BYTES {
            cut = true;
            break;
        }
        if n > 0 {
            out.push('\n');
        }
        out.push_str(line.strip_suffix('\r').unwrap_or(line));
    }
    (scrub(&out), cut)
}

/// The edit a `workspace_patch` or `workspace_write` call asks for, for chat's diff card:
/// `{path, old, new, write, replace_all, truncated}`. `None` for other tools or arguments
/// that name no path and text.
pub(crate) fn edit_preview(name: &str, args: &Value) -> Option<Value> {
    let text = |k: &str| args.get(k).and_then(Value::as_str);
    let path = text("path").map(str::trim).filter(|p| !p.is_empty())?;
    let (old, new) = match name {
        "workspace_patch" => (text("old_string")?, text("new_string")?),
        "workspace_write" => ("", text("content")?),
        _ => return None,
    };
    let (old, old_cut) = edit_side(old);
    let (new, new_cut) = edit_side(new);
    Some(json!({
        "path": scrub_line(path),
        "old": old,
        "new": new,
        "write": name == "workspace_write",
        "replace_all": args.get("replace_all").and_then(Value::as_bool).unwrap_or(false),
        "truncated": old_cut || new_cut,
    }))
}

#[derive(Debug, Clone)]
struct Entry {
    id: String,
    project: String,
    turn: String,
    text: String,
}

/// Full outputs of recent calls, by output id. Bounded per call, per turn and overall;
/// the oldest go first.
#[derive(Debug, Default)]
pub(crate) struct Store {
    entries: VecDeque<Entry>,
    total: usize,
    seq: u64,
}

impl Store {
    /// Keeps `text` for `project` and `turn`; returns its id.
    pub(crate) fn insert(&mut self, project: &str, turn: &str, text: String) -> String {
        self.seq += 1;
        let id = format!("out-{}", self.seq);
        let text = if text.len() > OUTPUT_CAP {
            cap(&text)
        } else {
            text
        };
        self.total += text.len();
        self.entries.push_back(Entry {
            id: id.clone(),
            project: project.to_string(),
            turn: turn.to_string(),
            text,
        });
        loop {
            let turn_total: usize = self
                .entries
                .iter()
                .filter(|e| e.turn == turn)
                .map(|e| e.text.len())
                .sum();
            if turn_total <= TURN_CAP {
                break;
            }
            let Some(i) = self.entries.iter().position(|e| e.turn == turn) else {
                break;
            };
            if let Some(e) = self.entries.remove(i) {
                self.total -= e.text.len();
            }
        }
        while self.total > STORE_CAP {
            match self.entries.pop_front() {
                Some(e) => self.total -= e.text.len(),
                None => break,
            }
        }
        id
    }

    /// The output `id` of `project`, while it is kept.
    pub(crate) fn get(&self, id: &str, project: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|e| e.id == id && e.project == project)
            .map(|e| e.text.as_str())
    }

    #[cfg(test)]
    pub(crate) fn total(&self) -> usize {
        self.total
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_text_is_readable_scrubbed_and_keeps_the_tail_of_a_long_output() {
        let mut log: String = (0..12000).map(|i| format!("line {i}\n")).collect();
        log.push_str("error: the last line");
        // Built at run time, so no line of this file looks like a real credential.
        let token = "abcdef".repeat(3);
        let result = json!({
            "ok": false,
            "exit_code": 2,
            "stdout": log,
            "env": { "API_TOKEN": "tok-123", "HOME": "/root" },
            "note": format!("sent with Authorization: Bearer {token} to http://x"),
        });
        let text = full_text(&result);
        assert!(text.len() <= OUTPUT_CAP + 64, "{}", text.len());
        assert!(
            text.contains("stdout:\n  line 0\n"),
            "a block, not an escaped string"
        );
        assert!(text.ends_with("error: the last line"), "the tail is kept");
        assert!(text.contains("bytes omitted"));
        assert!(text.contains("API_TOKEN: [redacted]"));
        assert!(!text.contains("tok-123"));
        assert!(!text.contains(&token), "{text}");
        assert!(text.contains("HOME: /root"));
    }

    #[test]
    fn the_store_caps_each_call_each_turn_and_overall_oldest_first() {
        let mut s = Store::default();
        let big = "x".repeat(OUTPUT_CAP * 2);
        let first = s.insert("p", "t-1", big.clone());
        assert!(s.get(&first, "p").unwrap().len() <= OUTPUT_CAP + 64);
        assert_eq!(
            s.get(&first, "other"),
            None,
            "another project's id is not found"
        );
        assert_eq!(s.get("out-999", "p"), None);
        let per_turn = TURN_CAP / OUTPUT_CAP + 8;
        let mut last = String::new();
        for _ in 0..per_turn {
            last = s.insert("p", "t-1", big.clone());
        }
        assert_eq!(
            s.get(&first, "p"),
            None,
            "the turn's oldest output went first"
        );
        assert!(s.get(&last, "p").is_some());
        assert!(s.total() <= TURN_CAP);
        for t in 0..(STORE_CAP / TURN_CAP + 2) {
            for _ in 0..per_turn {
                s.insert("p", &format!("t-{}", t + 2), big.clone());
            }
        }
        assert!(s.total() <= STORE_CAP);
        assert_eq!(s.get(&last, "p"), None, "old turns go first overall");
    }

    #[test]
    fn edit_previews_are_capped_and_scrubbed() {
        let new: String = (0..500).map(|i| format!("  let v{i} = {i};\n")).collect();
        let e = edit_preview(
            "workspace_patch",
            &json!({ "path": "src/a.rs", "old_string": "let x = 1;\npassword = \"hunter2\"", "new_string": new }),
        )
        .unwrap();
        assert_eq!(e["path"], "src/a.rs");
        assert_eq!(e["truncated"], true);
        assert_eq!(e["new"].as_str().unwrap().lines().count(), EDIT_MAX_LINES);
        assert!(
            e["new"].as_str().unwrap().starts_with("  let v0 = 0;"),
            "indent kept"
        );
        assert!(!e["old"].as_str().unwrap().contains("hunter2"), "{e}");
        let w = edit_preview(
            "workspace_write",
            &json!({ "path": "b.c", "content": "int x;" }),
        )
        .unwrap();
        assert_eq!(
            (w["old"].as_str(), w["write"].as_bool()),
            (Some(""), Some(true))
        );
        assert_eq!(edit_preview("terminal", &json!({ "path": "a" })), None);
        assert_eq!(
            edit_preview("workspace_patch", &json!({ "path": "a" })),
            None
        );
    }
}
