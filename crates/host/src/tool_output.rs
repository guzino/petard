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
//! line, keeping each line's indentation, plus any value whose key names a secret. Lines
//! are also split at escaped `\n` (a PEM key or a prompt inside a one-line JSON string),
//! and a key that ends its line with `:` or `=` hides the next line, where its value is
//! (`password:` then the password, pretty-printed JSON). A long output is scrubbed before
//! it is cut, so the cut never leaves part of a secret (#1001).

use crate::text_guard;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};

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

/// The text a [`scrub`] leaves where a value was.
const REDACTED: &str = "[redacted]";
/// Of a long output, the bytes past each cut that are scrubbed with what is kept, so a
/// secret across the cut is seen whole.
const SCRUB_WINDOW: usize = 8 * 1024;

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

/// Whether `line` ends with a key that names a secret and no value: `password:`,
/// `"api_key":`, `TOKEN =`. Its value is on the next line.
fn ends_with_secret_key(line: &str) -> bool {
    let t = line.trim_end();
    let Some(t) = t.strip_suffix(':').or_else(|| t.strip_suffix('=')) else {
        return false;
    };
    let t = t.trim_end().trim_end_matches(['"', '\'']);
    let word_start = t
        .rfind(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-' || c == '.'))
        .map_or(0, |i| i + t[i..].chars().next().map_or(1, char::len_utf8));
    let word = &t[word_start..];
    !word.is_empty() && text_guard::names_secret(word)
}

/// `lines` scrubbed one by one, a secret key's value on the next non-blank line included.
fn scrub_lines<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut value_next = false;
    lines
        .map(|line| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if value_next && !line.trim().is_empty() {
                value_next = ends_with_secret_key(line);
                let lead = &line[..line.len() - line.trim_start().len()];
                return format!("{lead}{REDACTED}");
            }
            if ends_with_secret_key(line) {
                value_next = true;
            }
            // A one-line JSON string holds its own lines behind escaped `\n`.
            if line.contains("\\n") {
                return scrub_lines(line.split("\\n")).join("\\n");
            }
            scrub_line(line)
        })
        .collect()
}

/// Every line of `text` scrubbed ([`scrub_line`]), and the value on the line after a key
/// that names a secret.
pub(crate) fn scrub(text: &str) -> String {
    scrub_lines(text.split('\n')).join("\n")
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

/// A key as shown: scrubbed like a value, on one line.
fn key(k: &str) -> String {
    let one_line = k.replace(['\n', '\r'], " ");
    let scrubbed = text_guard::redact_text(one_line.trim(), usize::MAX / 8);
    if text_guard::token_shaped(one_line.trim()) {
        REDACTED.to_string()
    } else {
        scrubbed
    }
}

/// `v` with every string scrubbed ([`scrub`]), every key shown as [`key`] shows it, and
/// the value of a key that names a secret `[redacted]` (#1032). For a call's arguments
/// where they are kept as text: a gate's summary in chat and in the audit.
pub(crate) fn scrub_json(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(scrub(s)),
        Value::Array(items) => Value::Array(items.iter().map(scrub_json).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, val)| {
                    let shown = key(k);
                    let val = if text_guard::names_secret(k) || text_guard::names_secret(&shown) {
                        Value::String(REDACTED.into())
                    } else {
                        scrub_json(val)
                    };
                    (shown, val)
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// `s` scrubbed in place ([`scrub`]).
fn scrub_in_place(s: &mut String) {
    let out = scrub(s);
    if out != *s {
        *s = out;
    }
}

/// A chat message as it is written to disk (`chat.json`, a chat archive): every field
/// that holds a tool call's arguments or result, or a person's answer to one, scrubbed
/// (#1032). The step previews, a gate's summary, the todo list, `ask_user` cards (a
/// question's text, header and options, and the answers, keyed by the scrubbed question
/// as the card shows it) and delegated workers' task, summary and error. The open chat
/// in memory keeps what the tools gave; the edit previews are scrubbed where they are
/// made, and `extra_content` (a provider's opaque replay data) is kept as it is.
pub(crate) fn chat_message_for_disk(m: &crate::ChatMessage) -> crate::ChatMessage {
    let mut m = m.clone();
    for step in &mut m.tool_steps {
        scrub_in_place(&mut step.name);
        for p in [&mut step.args_preview, &mut step.output_preview]
            .into_iter()
            .flatten()
        {
            scrub_in_place(p);
        }
    }
    for g in &mut m.gate_resolutions {
        if let Some(s) = g.summary.as_mut() {
            scrub_in_place(s);
        }
    }
    for t in &mut m.todos {
        scrub_in_place(&mut t.content);
    }
    for card in &mut m.asks {
        for q in &mut card.questions {
            scrub_in_place(&mut q.question);
            scrub_in_place(&mut q.header);
            for o in &mut q.options {
                scrub_in_place(&mut o.label);
                scrub_in_place(&mut o.description);
            }
        }
        if let Some(answers) = card.answers.as_mut() {
            *answers = answers
                .iter()
                .map(|(q, a)| (scrub(q), scrub_json(a)))
                .collect();
        }
    }
    for d in &mut m.delegations {
        scrub_in_place(&mut d.task_summary);
        for s in [&mut d.summary, &mut d.error].into_iter().flatten() {
            scrub_in_place(s);
        }
    }
    m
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
                // A key is text too: one that looks like a token is hidden like a value.
                let k = &key(k);
                match val {
                    _ if text_guard::names_secret(k) => {
                        out.push_str(&format!("{pad}{}: [redacted]\n", key(k)));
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

/// `text` scrubbed, then within [`OUTPUT_CAP`] as [`cap`] cuts it. Only the parts kept and
/// [`SCRUB_WINDOW`] beyond each cut are scrubbed, so a secret across a cut is redacted
/// whole before the cut, and nothing of it is left past the cut (#1001).
fn scrub_and_cap(text: &str) -> String {
    let tail_keep = OUTPUT_CAP - HEAD_KEEP - 64;
    if text.len() <= OUTPUT_CAP + 2 * SCRUB_WINDOW {
        // Scrubbed first: the cut then only cuts redacted text.
        return cap(&scrub(text));
    }
    // Each window is scrubbed, and its last (first) half window is never kept: a secret
    // the window's edge cuts is shorter than that, so none of it can be kept, even where
    // redaction shortened the text before it.
    let margin = SCRUB_WINDOW / 2;
    let head_src = &text[..floor_boundary(text, HEAD_KEEP + SCRUB_WINDOW)];
    let head = scrub(head_src);
    let head_end = floor_boundary(&head, HEAD_KEEP.min(head.len().saturating_sub(margin)));
    let head = &head[..head[..head_end].rfind('\n').unwrap_or(head_end)];
    let mut from = text.len() - tail_keep - SCRUB_WINDOW;
    while !text.is_char_boundary(from) {
        from += 1;
    }
    let tail = scrub(&text[from..]);
    let mut tail_from = tail
        .len()
        .saturating_sub(tail_keep)
        .max(margin.min(tail.len()));
    while !tail.is_char_boundary(tail_from) {
        tail_from += 1;
    }
    let tail_from = tail[tail_from..]
        .find('\n')
        .map_or(tail_from, |i| tail_from + i + 1);
    let tail = &tail[tail_from..];
    let omitted = text.len().saturating_sub(head.len() + tail.len());
    format!("{head}\n... [{omitted} bytes omitted] ...\n{tail}")
}

/// A tool result as chat's "Show full output" text: rendered once, scrubbed, capped.
pub(crate) fn full_text(result: &Value) -> String {
    let mut out = String::new();
    render(result, 0, &mut out);
    scrub_and_cap(out.trim_end())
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
    /// Bytes kept per turn, so an insert never re-sums the store.
    turn_totals: HashMap<String, usize>,
    seq: u64,
    /// Random per store, so per host process: a chat saved by an earlier process names
    /// ids this one never hands out (#1001).
    boot: String,
}

/// 16 random hex digits, or the time and pid when the system has no randomness to give.
fn boot_id() -> String {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 8];
    if ring::rand::SystemRandom::new().fill(&mut b).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        b = ((nanos as u64) ^ (u64::from(std::process::id()) << 32)).to_le_bytes();
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

impl Store {
    /// Keeps `text` for `project` and `turn`; returns its id, `out-<boot>-<n>`.
    pub(crate) fn insert(&mut self, project: &str, turn: &str, text: String) -> String {
        if self.boot.is_empty() {
            self.boot = boot_id();
        }
        self.seq += 1;
        let id = format!("out-{}-{}", self.boot, self.seq);
        let text = if text.len() > OUTPUT_CAP {
            scrub_and_cap(&text)
        } else {
            text
        };
        self.total += text.len();
        *self.turn_totals.entry(turn.to_string()).or_default() += text.len();
        self.entries.push_back(Entry {
            id: id.clone(),
            project: project.to_string(),
            turn: turn.to_string(),
            text,
        });
        while self.turn_totals.get(turn).copied().unwrap_or(0) > TURN_CAP {
            let Some(i) = self.entries.iter().position(|e| e.turn == turn) else {
                break;
            };
            if let Some(e) = self.entries.remove(i) {
                self.forget(&e);
            }
        }
        while self.total > STORE_CAP {
            match self.entries.pop_front() {
                Some(e) => self.forget(&e),
                None => break,
            }
        }
        id
    }

    fn forget(&mut self, e: &Entry) {
        self.total -= e.text.len();
        if let Some(t) = self.turn_totals.get_mut(&e.turn) {
            *t -= e.text.len();
            if *t == 0 {
                self.turn_totals.remove(&e.turn);
            }
        }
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

    /// The longest run of `secret` (at least `min` bytes) that shows in `text`.
    fn leaked(text: &str, secret: &str, min: usize) -> Option<String> {
        (min..=secret.len()).rev().find_map(|len| {
            (0..=secret.len() - len)
                .map(|i| &secret[i..i + len])
                .find(|sub| text.contains(sub))
                .map(str::to_string)
        })
    }

    /// #1001: values on the line after their key, a PEM key inside a one-line JSON
    /// string, and token-shaped key names are scrubbed too. Secrets are built at run time
    /// so no line of this file looks like one.
    #[test]
    fn scrub_covers_values_on_the_next_line_escaped_pem_and_key_names() {
        let body: Vec<String> = (0..6)
            .map(|i| format!("MIIEow{i}IBAAKCAQEA{}", "q8Zr3Kx9Lm2Np7Vb".repeat(3)))
            .collect();
        let kind = ["RSA", "PRIVATE"].join(" ");
        let pem = format!(
            "-----BEGIN {kind} KEY-----\n{}\n-----END {kind} KEY-----",
            body.join("\n")
        );
        let pw = ["hunter2", "hunter2"].concat();
        let token = ["ghp_", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8"].concat();
        let cases = [
            ("pem", json!({ "stdout": pem.clone() }), body[2].clone()),
            (
                "pem in one line",
                json!({ "stdout": pem.replace('\n', "\\n") }),
                body[2].clone(),
            ),
            (
                "value on the next line",
                json!({ "stdout": format!("Enter password:\n{pw}\n") }),
                pw.clone(),
            ),
            (
                "pretty json",
                json!({ "stdout": format!("{{\n  \"password\":\n    \"{pw}\"\n}}") }),
                pw.clone(),
            ),
            (
                "escaped next line",
                json!({ "stdout": format!("{{\"log\":\"api_key=\\n{pw}\"}}") }),
                pw.clone(),
            ),
            (
                "token as a key",
                json!({ "map": { token.clone(): 1 } }),
                token.clone(),
            ),
            (
                "secret-named key",
                json!({ "env": { "db": { "Password": pw.clone() } } }),
                pw.clone(),
            ),
        ];
        for (what, v, secret) in &cases {
            let text = full_text(v);
            assert_eq!(leaked(&text, secret, 8), None, "{what}: {text}");
        }
        let e = edit_preview(
            "workspace_patch",
            &json!({ "path": "c.env", "old_string": "x", "new_string": format!("password:\n{pw}\nnext: 1") }),
        )
        .unwrap();
        assert_eq!(leaked(e["new"].as_str().unwrap(), &pw, 8), None, "{e}");
        assert!(e["new"].as_str().unwrap().ends_with("next: 1"), "{e}");
        // Ordinary text keeps its lines.
        let plain =
            full_text(&json!({ "stdout": "Compiling a\nwarning: unused\n  --> src/a.rs:3:4" }));
        assert!(
            plain.contains("warning: unused\n    --> src/a.rs:3:4"),
            "{plain}"
        );
    }

    /// #1001: the cap never cuts a secret and leaves part of it: the text is scrubbed
    /// before it is cut. Every offset of a secret across the head cut and the tail cut,
    /// in one long line with no line ends to cut at.
    #[test]
    fn the_cap_never_leaves_part_of_a_secret() {
        let aws = ["wJalrXUtnFEMI", "K7MDENG", "bPxRfiCYEXAMPLEKEY"].concat();
        let token = ["ghp_", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8"].concat();
        let total = 200_000usize;
        let prefix = "stdout: ".len();
        for secret in [&aws, &token] {
            for off in (0..secret.len()).step_by(3).chain([secret.len() - 1]) {
                for cut_at in [HEAD_KEEP, total + prefix - (OUTPUT_CAP - HEAD_KEEP - 64)] {
                    let start = cut_at - prefix - off;
                    let mut s = "a ".repeat(total / 2);
                    s.replace_range(start..start + secret.len(), secret);
                    let text = full_text(&json!({ "stdout": s }));
                    assert!(text.len() <= OUTPUT_CAP + 64, "{}", text.len());
                    assert!(text.contains("bytes omitted"));
                    assert_eq!(leaked(&text, secret, 8), None, "cut at {cut_at}, off {off}");
                }
            }
        }
        // A medium output (scrubbed whole, then cut) keeps its tail too.
        let mid: String = (0..9000).map(|i| format!("line {i}\n")).collect();
        let text = full_text(&json!({ "stdout": format!("{mid}token={aws}\nthe end") }));
        assert!(
            text.ends_with("the end") && !text.contains(&aws),
            "{}",
            &text[text.len() - 80..]
        );
    }

    /// #1001: inserts keep running totals, so a flood of small outputs stays cheap, and
    /// the caps still hold.
    #[test]
    fn the_store_counts_as_it_goes() {
        let mut s = Store::default();
        let t0 = std::time::Instant::now();
        for i in 0..30_000 {
            s.insert("p", &format!("t-{}", i % 1000), "s".repeat(600));
        }
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(3),
            "{:?}",
            t0.elapsed()
        );
        assert!(s.total() <= STORE_CAP);
        let kept: usize = s.entries.iter().map(|e| e.text.len()).sum();
        assert_eq!(kept, s.total());
        for (turn, n) in &s.turn_totals {
            let real: usize = s
                .entries
                .iter()
                .filter(|e| &e.turn == turn)
                .map(|e| e.text.len())
                .sum();
            assert_eq!(*n, real, "{turn}");
            assert!(*n <= TURN_CAP);
        }
        let ids: std::collections::HashSet<String> =
            (0..3).map(|_| s.insert("p", "t", "x".into())).collect();
        assert_eq!(ids.len(), 3);
        let other = Store::default().insert("p", "t", "x".into());
        assert!(!ids.contains(&other), "each store numbers its own ids");
    }

    /// #1032: what a chat message keeps from tool calls is scrubbed on its way to disk:
    /// the step previews, a gate's summary, todos, `ask_user` cards (answers keyed as the
    /// questions show) and delegated workers' task and summary. A plain message is
    /// written as it is.
    #[test]
    fn chat_messages_are_scrubbed_for_disk() {
        let pat = format!("gh{}{}", "p_", "Zq7Lm2Rx9Tb4Kd8Wf3Hs6Jn1Pv5Yc0Ga2Ue7");
        let with = |s: &str| format!("{s} {pat}");
        let mut m: crate::ChatMessage =
            serde_json::from_value(json!({ "role": "assistant", "text": "" })).unwrap();
        m.tool_steps.push(
            serde_json::from_value(json!({
                "id": "c1", "round": 1, "name": "exec", "status": "ok",
                "args_preview": json!({ "cmd": with("git push") }).to_string(),
                "output_preview": json!({ "stdout": with("token") }).to_string(),
            }))
            .unwrap(),
        );
        m.gate_resolutions.push(crate::GateResolution {
            pause_id: Some(1),
            tool: Some("exec".into()),
            decision: Some("approved".into()),
            summary: Some(json!({ "cmd": with("curl -H") }).to_string()),
            addr: None,
            len: None,
            op_id: None,
        });
        m.todos.push(crate::todos::Todo {
            content: with("rotate"),
            status: crate::todos::TodoStatus::Pending,
        });
        let question = with("Use this token?");
        let mut answers = serde_json::Map::new();
        answers.insert(question.clone(), json!(with("yes, and also")));
        m.asks.push(crate::ask_user::AskCard {
            call_id: "a1".into(),
            questions: vec![crate::ask_user::AskQuestion {
                question: question.clone(),
                header: with("Token"),
                multi_select: false,
                options: vec![crate::ask_user::AskOption {
                    label: with("this one"),
                    description: with("the"),
                }],
            }],
            answers: Some(answers),
            cancelled: false,
        });
        let disk = chat_message_for_disk(&m);
        let text = serde_json::to_string(&disk).unwrap();
        assert!(!text.contains(&pat), "{text}");
        let card = &disk.asks[0];
        assert!(
            card.answers
                .as_ref()
                .unwrap()
                .contains_key(&card.questions[0].question),
            "answers stay keyed by the question as it shows: {card:?}"
        );
        assert_eq!(
            m.todos[0].content,
            with("rotate"),
            "the open chat is untouched"
        );

        let mut plain: crate::ChatMessage = serde_json::from_value(json!({
            "role": "assistant", "text": "Patched the off-by-one at 0x401136."
        }))
        .unwrap();
        plain.todos.push(crate::todos::Todo {
            content: "rebuild and rerun the repro".into(),
            status: crate::todos::TodoStatus::InProgress,
        });
        assert_eq!(chat_message_for_disk(&plain), plain);
    }
}
