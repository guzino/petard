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
    let redacted = text_guard::redact_text(rest, usize::MAX / 8);
    format!("{lead}{}", scrub_between_escapes(&redacted))
}

/// `s` with each run between backslashes checked again on its own, then each span that
/// holds an escape checked once more decoded (#1032). `redact_text` splits words at quotes
/// and spaces, not at a backslash, so a token in JSON-escaped text (`say \"ghp_...\" now`,
/// doubly escaped `\\\"ghp_...\\\"`, or a cut preview ending `ghp_...\`) is one word with
/// the backslash in it and not token-shaped there. The escapes are kept as they are, so
/// JSON text stays JSON.
fn scrub_between_escapes(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let (mut start, mut i) = (0, 0);
    while let Some(at) = s[i..].find('\\') {
        let at = i + at;
        let len = escape_len(&s[at..]);
        out.push_str(&rescrub_run(&s[start..at]));
        out.push_str(&s[at..at + len]);
        i = at + len;
        start = i;
    }
    out.push_str(&rescrub_run(&s[start..]));
    scrub_decoded_spans(&out)
}

/// The length of the escape `s` starts with (`s` starts with a backslash): `\uXXXX`, a
/// backslash and one of `"\/bfnrt`, a backslash and a non-ASCII character (no token
/// holds one, so the token after it starts its own run: `\éghp_...`), or the backslash
/// alone (at the end, or before any other ASCII character, which starts the next run).
fn escape_len(s: &str) -> usize {
    let b = s.as_bytes();
    match b.get(1) {
        Some(b'u') if b.len() >= 6 && b[2..6].iter().all(u8::is_ascii_hexdigit) => 6,
        Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => 2,
        Some(c) if !c.is_ascii() => 1 + s[1..].chars().next().map_or(1, char::len_utf8),
        _ => 1,
    }
}

/// `s` with each span (between whitespace, an unescaped quote and JSON punctuation) that
/// holds a backslash replaced by `[redacted]` when its decoded text (`\uXXXX` and the
/// simple escapes undone) redacts more than the decoded text already shows: a token cut
/// by a literal `\u0041`, which no run between escapes shows whole.
fn scrub_decoded_spans(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut span_start: Option<usize> = None;
    let mut i = 0;
    let flush = |out: &mut String, span: &str| {
        if !span.contains('\\') {
            out.push_str(span);
            return;
        }
        let decoded = decode_escapes(span);
        let redacted = text_guard::redact_text(&decoded, usize::MAX / 8);
        if redacted.matches(REDACTED).count() > decoded.matches(REDACTED).count() {
            out.push_str(REDACTED);
        } else {
            out.push_str(span);
        }
    };
    while i < s.len() {
        let c = s[i..].chars().next().unwrap_or(' ');
        if c == '\\' {
            span_start.get_or_insert(i);
            i += escape_len(&s[i..]);
            continue;
        }
        let ends = c.is_whitespace() || matches!(c, '"' | ',' | ':' | '{' | '}' | '[' | ']');
        if ends {
            if let Some(st) = span_start.take() {
                flush(&mut out, &s[st..i]);
            }
            out.push(c);
        } else {
            span_start.get_or_insert(i);
        }
        i += c.len_utf8();
    }
    if let Some(st) = span_start {
        flush(&mut out, &s[st..]);
    }
    out
}

/// `s` with JSON escapes undone; a backslash that starts no escape is dropped.
fn decode_escapes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while let Some(at) = s[i..].find('\\') {
        let at = i + at;
        out.push_str(&s[i..at]);
        let len = escape_len(&s[at..]);
        match &s[at + 1..at + len] {
            "" => {}
            "n" | "r" | "t" | "b" | "f" => out.push(' '),
            u if len == 6 => {
                let ch = u32::from_str_radix(&u[1..], 16)
                    .ok()
                    .and_then(char::from_u32);
                out.push(ch.unwrap_or(' '));
            }
            other => out.push_str(other),
        }
        i = at + len;
    }
    out.push_str(&s[i..]);
    out
}

/// One run between escapes, redacted on its own; kept byte for byte unless that redacts
/// more than it already shows.
fn rescrub_run(run: &str) -> String {
    let core = run.trim();
    if core.is_empty() {
        return run.to_string();
    }
    let redacted = text_guard::redact_text(core, usize::MAX / 8);
    if redacted.matches(REDACTED).count() <= core.matches(REDACTED).count() {
        return run.to_string();
    }
    let lead = &run[..run.len() - run.trim_start().len()];
    let trail = &run[run.trim_end().len()..];
    format!("{lead}{redacted}{trail}")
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

/// A chat message as it is saved (`chat.json`), archived (a chat archive) or loaded to be
/// shown and replayed: what it keeps of tool calls' arguments and results scrubbed
/// (#1032). That is each step's name and previews (a `chat.json` saved before #1036 has
/// them raw, and replay gives them back to the model) and each gate's summary. The open
/// chat in memory keeps what was made; the edit previews are scrubbed where they are
/// made. Text the model wrote (thinking, explanations, todos, `ask_user` cards,
/// delegations) and `extra_content` (a provider's opaque replay data) are not touched.
pub(crate) fn chat_message_for_disk(m: &crate::ChatMessage) -> crate::ChatMessage {
    let mut m = m.clone();
    for step in &mut m.tool_steps {
        scrub_in_place(&mut step.name);
        for p in [&mut step.args_preview, &mut step.output_preview]
            .into_iter()
            .flatten()
        {
            scrub_json_text(p);
        }
    }
    for g in &mut m.gate_resolutions {
        if let Some(s) = g.summary.as_mut() {
            scrub_json_text(s);
        }
    }
    m
}

/// A preview or a summary, which is JSON unless it was cut: parsed and scrubbed value by
/// value ([`scrub_json`]) when it parses, so a secret inside an escaped string is seen
/// unescaped; otherwise scrubbed as text ([`scrub`]).
fn scrub_json_text(s: &mut String) {
    let out = match serde_json::from_str::<Value>(s) {
        // Rewritten only when scrubbing took something out, so JSON with no secret keeps
        // its bytes (key order, `\/`, `\u00e9`, tabs, spacing).
        // Text with a key twice parses to its last value only, and the text scrub sees
        // the escaped form, so the bytes are kept only when neither finds anything either.
        Ok(v) => {
            let scrubbed = scrub_json(&v);
            if same_but_spacing(&scrubbed, &v) && !has_duplicate_keys(s) && scrub(s) == *s {
                return;
            }
            serde_json::to_string(&scrubbed).unwrap_or_else(|_| scrub(s))
        }
        Err(_) => scrub(s),
    };
    if out != *s {
        *s = out;
    }
}

/// Whether the JSON `s` has an object with the same key twice, at any depth. A parsed
/// [`Value`] keeps only the last, so a secret in the first is never seen there.
fn has_duplicate_keys(s: &str) -> bool {
    use serde::de::{Deserialize, Deserializer, Error, MapAccess, SeqAccess, Visitor};
    struct Unique;
    impl<'de> Deserialize<'de> for Unique {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            d.deserialize_any(UniqueVisitor)
        }
    }
    struct UniqueVisitor;
    impl<'de> Visitor<'de> for UniqueVisitor {
        type Value = Unique;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("JSON with unique keys")
        }
        fn visit_bool<E>(self, _: bool) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_i64<E>(self, _: i64) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_u64<E>(self, _: u64) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_str<E>(self, _: &str) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_unit<E>(self) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Unique, A::Error> {
            while seq.next_element::<Unique>()?.is_some() {}
            Ok(Unique)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Unique, A::Error> {
            let mut seen = std::collections::HashSet::new();
            while let Some(k) = map.next_key::<String>()? {
                if !seen.insert(k) {
                    return Err(A::Error::custom("duplicate key"));
                }
                map.next_value::<Unique>()?;
            }
            Ok(Unique)
        }
    }
    serde_json::from_str::<Unique>(s).is_err()
}

/// Whether `a` and `b` differ at most in the spacing of their strings, which is all
/// [`scrub`] changes in a string it redacts nothing in (tabs and controls become spaces,
/// lines are trimmed).
fn same_but_spacing(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::String(x), Value::String(y)) => x.split_whitespace().eq(y.split_whitespace()),
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same_but_spacing(x, y))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, xv)| y.get(k).is_some_and(|yv| same_but_spacing(xv, yv)))
        }
        _ => a == b,
    }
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

/// Of a string longer than a preview can show, the characters past what it shows that are
/// scrubbed with it, so a secret across the preview's cut is seen whole (#1032).
const PREVIEW_WINDOW: usize = 4096;
/// What must be left past what a preview shows once the window is scrubbed: a secret the
/// window's edge cuts starts after it, so none of it is shown even where redaction
/// shortened the text before it.
const PREVIEW_MARGIN: usize = 1024;

/// The most characters of one string a preview scrubs (#1040). A string that scrubs
/// short (a token glued with `\u` escapes, repeated; blank space) would otherwise be
/// scrubbed whole, however long, while the window doubles to find `shown` characters.
const PREVIEW_CEILING: usize = 16 * 1024;

/// The first `shown` characters of `s` and the window past them, scrubbed ([`scrub`]).
/// The window doubles while the scrubbed text is shorter than `shown` and the margin;
/// at [`PREVIEW_CEILING`] it stops, and the rest counts as cut: the scrubbed text loses
/// its last margin (where a secret the ceiling cuts would start) and ends with the
/// `[N bytes omitted]` marker the full output uses.
fn scrub_prefix(s: &str, shown: usize) -> String {
    let ceiling = PREVIEW_CEILING.max(shown.saturating_add(PREVIEW_WINDOW));
    let mut n = shown.saturating_add(PREVIEW_WINDOW);
    loop {
        let end = s.char_indices().nth(n).map_or(s.len(), |(i, _)| i);
        let out = scrub(&s[..end]);
        if end == s.len() || out.chars().count() >= shown.saturating_add(PREVIEW_MARGIN) {
            return out;
        }
        if n >= ceiling {
            let keep = out.chars().count().saturating_sub(PREVIEW_MARGIN);
            let kept = out.char_indices().nth(keep).map_or(out.len(), |(i, _)| i);
            let omitted = s.len().saturating_sub(kept);
            return format!("{}\n... [{omitted} bytes omitted] ...", &out[..kept]);
        }
        n = n.saturating_mul(2).min(ceiling);
    }
}

/// `v` with every string scrubbed, every key shown as [`render`] shows it, and the value
/// of a key that names a secret `[redacted]`. `room` is how many characters the preview
/// still shows: strings are scrubbed only that far and a window beyond, and what follows
/// once it is spent is left out (a preview cuts it anyway: the characters counted are
/// never more than the ones serialized).
fn scrub_value(v: &Value, room: &mut usize) -> Value {
    match v {
        Value::String(s) => {
            let out = scrub_prefix(s, *room);
            *room = room.saturating_sub(out.chars().count());
            Value::String(out)
        }
        Value::Array(items) => {
            let mut out = Vec::new();
            for item in items {
                if *room == 0 {
                    break;
                }
                out.push(scrub_value(item, room));
            }
            Value::Array(out)
        }
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, val) in map {
                if *room == 0 {
                    break;
                }
                let shown = key(k);
                *room = room.saturating_sub(shown.chars().count());
                let val = if text_guard::names_secret(k) || text_guard::names_secret(&shown) {
                    *room = room.saturating_sub(REDACTED.len());
                    Value::String(REDACTED.into())
                } else {
                    scrub_value(val, room)
                };
                out.insert(shown, val);
            }
            Value::Object(out)
        }
        other => {
            *room = room.saturating_sub(other.to_string().len());
            other.clone()
        }
    }
}

/// A tool call's arguments or result as a chat step's preview: compact JSON, scrubbed as
/// the full output and the edit are, cut at `cap` characters with `...` (#1032). The
/// preview is what chat shows, what `chat.json` keeps and what a later turn replays to
/// the model, so no secret in the call reaches any of them.
pub(crate) fn preview(v: &Value, cap: usize) -> Option<String> {
    let mut room = cap;
    let shown = serde_json::to_string(&scrub_value(v, &mut room)).ok()?;
    let longer = serde_json::to_string(v).is_ok_and(|s| s.chars().nth(cap).is_some())
        || shown.chars().nth(cap).is_some();
    let mut out: String = shown.chars().take(cap).collect();
    if longer {
        out.push_str("...");
    }
    Some(out)
}

/// Free text (a person's note) as a step's preview: scrubbed, then cut at `cap`.
pub(crate) fn preview_text(s: &str, cap: usize) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    let scrubbed = scrub_prefix(trimmed, cap);
    let mut out: String = scrubbed.chars().take(cap).collect();
    if trimmed.chars().count() > cap || scrubbed.chars().count() > cap {
        out.push_str("...");
    }
    Some(out)
}

/// A tool's name as a step shows it: a known tool's name is a plain word and is kept;
/// a name the model made up that holds a secret is redacted (#1032).
pub(crate) fn shown_name(name: &str) -> String {
    let one_line = name.replace(['\n', '\r'], " ");
    let scrubbed = key(&one_line);
    if scrubbed.contains(REDACTED) {
        REDACTED.to_string()
    } else {
        scrubbed
    }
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

    /// Escaped JSON text with no secret in it comes back byte for byte, escapes included;
    /// a token glued to an escape is redacted and the escapes around it are kept (#1032).
    /// #1032: release timings of [`scrub`] on 1 MiB adversarial shapes, next to the
    /// line-level `redact_text` alone (what `scrub` cost before the escape passes). Run
    /// with `cargo test --release -p petard-host --bin petard-host -- --ignored
    /// scrub_timings --nocapture`.
    #[test]
    #[ignore]
    fn scrub_timings_on_adversarial_shapes() {
        let mb = 1 << 20;
        let rep = |u: &str| u.repeat(mb / u.len());
        let shapes: Vec<(&str, String)> = vec![
            ("a\\", rep("a\\")),
            ("\\\"x", rep("\\\"x")),
            ("A", rep("A")),
            ("\\\"x sp", rep("\\\"x ")),
            ("\\u0041", rep("\\u0041")),
            ("a\\é", rep("a\\é")),
            ("\\\\", rep("\\\\")),
            ("word\\ sp", rep("abcdefghijklmnopq\\ ")),
            ("tok\\u", rep("Zq7Lm2Rx9Tb4\\u004b")),
            ("digit\\ sp", rep("abcdefghijklmnop1\\ ")),
            ("digit\\u sp", rep("abcdefgh1\\u0041ijklmnop2 ")),
            ("pw=a\\", rep("pw=a\\")),
            ("dots\\", rep("abcdefgh.abcdefgh.abcdefgh\\")),
            (
                "json lines",
                rep("{\"stdout\":\"say \\\"hello\\\" now\\n\"}\n"),
            ),
            ("plain text", rep("the quick brown fox 12 jumps\n")),
            ("hex lines", rep("0123456789abcdef0123456789abcdef\n")),
        ];
        for (name, text) in &shapes {
            let t = std::time::Instant::now();
            let lines: usize = text
                .split('\n')
                .map(|l| text_guard::redact_text(l, usize::MAX / 8).len())
                .sum();
            eprintln!(
                "{name:>12}: redact_text alone {:>7.1} ms ({lines} bytes)",
                t.elapsed().as_secs_f64() * 1e3
            );
            let t = std::time::Instant::now();
            let out = scrub(text);
            eprintln!(
                "{name:>12}: scrub {:>7.1} ms (out {} bytes)",
                t.elapsed().as_secs_f64() * 1e3,
                out.len()
            );
        }
    }

    #[test]
    fn escaped_text_keeps_its_escapes() {
        for plain in [
            r#"{"stdout":"say \"hello world\" now\\path\ttab \u00e9 \\\"x\\\""}"#,
            r#"{"path":"C:\\Users\\build\\out\\main.o","n":3}"#,
            r#"{"cmd":"grep -n \"fn main\" src/lib.rs\nok"}"#,
        ] {
            assert_eq!(scrub(plain), plain);
        }
        let pat = format!("gh{}{}", "p_", "Zq7Lm2Rx9Tb4Kd8Wf3Hs6Jn1Pv5Yc0Ga2Ue7");
        let text = format!(r#"{{"a":"x \"{pat}\" y","b":"\\\"{pat}\\\"","c":"1\n{pat}\n2"}}"#);
        let out = scrub(&text);
        assert!(!out.contains(&pat), "{out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["a"], format!("x \"{REDACTED}\" y"));
        assert_eq!(v["c"], format!("1\n{REDACTED}\n2"));
    }

    /// #1032: what a chat message keeps from tool calls is scrubbed for disk: the step
    /// previews and a gate's summary. Model-written text and a plain message are kept.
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
            addr: Some(json!("0x401000")),
            len: None,
            op_id: None,
        });
        let disk = chat_message_for_disk(&m);
        let text = serde_json::to_string(&disk).unwrap();
        assert!(!text.contains(&pat), "{text}");
        assert!(text.contains("[redacted]"), "{text}");
        assert_eq!(disk.gate_resolutions[0].addr, Some(json!("0x401000")));
        assert!(
            m.tool_steps[0]
                .args_preview
                .as_deref()
                .unwrap()
                .contains(&pat),
            "the open chat is untouched"
        );

        let mut plain: crate::ChatMessage = serde_json::from_value(json!({
            "role": "assistant", "text": "Patched the off-by-one at 0x401136."
        }))
        .unwrap();
        plain.tool_steps.push(
            serde_json::from_value(json!({
                "id": "c2", "round": 1, "name": "maps", "status": "ok",
                "args_preview": r#"{"filter":"libc","pid":36}"#,
                "output_preview": r#"{"ok":true,"tool":"maps"}"#,
            }))
            .unwrap(),
        );
        plain.todos.push(crate::todos::Todo {
            content: "rebuild and rerun the repro".into(),
            status: crate::todos::TodoStatus::InProgress,
        });
        assert_eq!(chat_message_for_disk(&plain), plain);
    }

    /// Secrets of the shapes #1032 names, built at run time so no line of this file looks
    /// like a real credential: a GitHub PAT, an AWS key id and secret, a bearer token and
    /// a PEM key's body.
    fn secrets() -> Vec<String> {
        let mixed = |n: usize| -> String {
            "aB3dE5fG7hJ9kL2mN4pQ6rS8tU0vW1xY"
                .chars()
                .cycle()
                .take(n)
                .collect()
        };
        vec![
            format!("{}{}", "gh", format_args!("p_{}", mixed(36))),
            format!("{}{}", "AK", format_args!("IA{}", mixed(16).to_uppercase())),
            mixed(40).replace('9', "/"),
            mixed(48),
            mixed(64),
        ]
    }

    fn pem(body: &str) -> String {
        format!(
            "-----BEGIN {k}-----\n{body}\n{body}\n-----END {k}-----",
            k = ["PRIVATE", "KEY"].join(" ")
        )
    }

    fn base64(bytes: &[u8]) -> String {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for c in bytes.chunks(3) {
            let n = (u32::from(c[0]) << 16)
                | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
                | u32::from(*c.get(2).unwrap_or(&0));
            for i in 0..4 {
                if i <= c.len() {
                    out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    /// The first secret that shows in `text` in a run of 8 or more characters.
    fn any_leak(text: &str, secrets: &[String]) -> Option<String> {
        secrets.iter().find_map(|s| leaked(text, s, 8))
    }

    #[test]
    fn previews_hide_token_shaped_secrets_in_args_and_output() {
        let s = secrets();
        let args = json!({
            "command": format!("git push https://x:{}@github.com/a/b", s[0]),
            "env": { "AWS_ACCESS_KEY_ID": s[1], "AWS_SECRET_ACCESS_KEY": s[2] },
            "header": format!("Authorization: Bearer {}", s[3]),
        });
        let output = json!({
            "ok": true,
            "stdout": format!("key id {}\nsecret {}\n{}\n", s[1], s[2], pem(&s[4])),
            "note": format!("curl -H 'Authorization: Bearer {}' https://api", s[3]),
        });
        for v in [&args, &output] {
            let p = preview(v, 512).unwrap();
            assert_eq!(any_leak(&p, &s), None, "{p}");
            assert!(p.contains(REDACTED), "{p}");
        }
    }

    #[test]
    fn previews_of_normal_calls_are_unchanged() {
        let normal = [
            json!({ "path": "src/main.c", "line": 42, "condition": "i == 3" }),
            json!({
                "ok": true, "pid": 36, "addr": "0x401136",
                "regs": { "rip": "0x401136", "rsp": "0x7ffd5f1c2e40" },
                "stdout": "Compiling demo v0.1.0\nerror[E0308]: mismatched types\n --> src/main.rs:3:5",
            }),
            json!({ "stdout": "line\n".repeat(300), "exit_code": 2 }),
            json!(["a", 1, null, true]),
        ];
        for v in normal {
            let raw = serde_json::to_string(&v).unwrap();
            let mut old: String = raw.chars().take(512).collect();
            if raw.chars().count() > 512 {
                old.push_str("...");
            }
            assert_eq!(preview(&v, 512).unwrap(), old);
        }
        assert_eq!(
            preview_text("denied by the person: not now", 512).unwrap(),
            "denied by the person: not now"
        );
        assert_eq!(shown_name("workspace_patch"), "workspace_patch");
        assert_eq!(shown_name("read_memory"), "read_memory");
    }

    /// Self-attack (#1032): a secret across the 512-character cut, a secret JSON-escaped
    /// or base64-wrapped, and one in an argument's key or in the tool's name.
    #[test]
    fn previews_hide_secrets_at_the_cut_escaped_wrapped_and_in_names() {
        let s = secrets();
        let at_cut = |pad: usize| json!({ "stdout": format!("{}{}", "x ".repeat(pad), s[0]) });
        for pad in 240..262 {
            let p = preview(&at_cut(pad), 512).unwrap();
            assert_eq!(leaked(&p, &s[0], 6), None, "pad {pad}: {p}");
        }
        // A secret the 4 KiB scrub window's edge cuts, after redactions that shorten the
        // text before it.
        let many: String = (0..300).map(|_| format!("{} ", s[3])).collect();
        let p = preview(&json!({ "a": many, "b": s[0] }), 512).unwrap();
        assert_eq!(any_leak(&p, &s), None, "{p}");

        let escaped = json!({ "stdout": format!("say \"{}\" now", s[0]) });
        let p = preview(&escaped, 512).unwrap();
        assert!(p.contains("say \\\"[redacted]\\\" now"), "{p}");

        let wrapped = base64(format!("token={}", s[0]).as_bytes());
        let p = preview(&json!({ "blob": wrapped }), 512).unwrap();
        assert_eq!(leaked(&p, &wrapped, 8), None, "{p}");

        let p = preview(&json!({ s[0].clone(): 1, "password": "hunter2pw" }), 512).unwrap();
        assert_eq!(any_leak(&p, &s), None, "{p}");
        assert!(!p.contains("hunter2pw"), "{p}");
        assert_eq!(shown_name(&s[0]), REDACTED);
        assert_eq!(shown_name(&format!("run {}", s[3])), REDACTED);
    }
}

/// #1032 (a4e7's round-4 re-test): the escape passes against a plain reference that
/// checks every run between escapes and every span with an escape on its own, one
/// `redact_text` call each. A prefilter that skips runs (round 4 leaked through one) or a
/// batching of calls must give the same text on every line, or these fail.
#[cfg(test)]
mod escape_reference_tests {
    use super::*;

    fn ref_redact(s: &str) -> String {
        text_guard::redact_text(s, usize::MAX / 8)
    }

    fn ref_run(run: &str) -> String {
        let core = run.trim();
        if core.is_empty() {
            return run.to_string();
        }
        let redacted = ref_redact(core);
        if redacted.matches(REDACTED).count() <= core.matches(REDACTED).count() {
            return run.to_string();
        }
        let lead = &run[..run.len() - run.trim_start().len()];
        let trail = &run[run.trim_end().len()..];
        format!("{lead}{redacted}{trail}")
    }

    fn ref_spans(s: &str) -> String {
        let mut out = String::new();
        let mut span_start: Option<usize> = None;
        let flush = |out: &mut String, span: &str| {
            if !span.contains('\\') {
                out.push_str(span);
                return;
            }
            let decoded = decode_escapes(span);
            let redacted = ref_redact(&decoded);
            if redacted.matches(REDACTED).count() > decoded.matches(REDACTED).count() {
                out.push_str(REDACTED);
            } else {
                out.push_str(span);
            }
        };
        let mut i = 0;
        while i < s.len() {
            let c = s[i..].chars().next().unwrap_or(' ');
            if c == '\\' {
                span_start.get_or_insert(i);
                i += escape_len(&s[i..]);
                continue;
            }
            if c.is_whitespace() || matches!(c, '"' | ',' | ':' | '{' | '}' | '[' | ']') {
                if let Some(st) = span_start.take() {
                    flush(&mut out, &s[st..i]);
                }
                out.push(c);
            } else {
                span_start.get_or_insert(i);
            }
            i += c.len_utf8();
        }
        if let Some(st) = span_start {
            flush(&mut out, &s[st..]);
        }
        out
    }

    fn ref_escapes(s: &str) -> String {
        if !s.contains('\\') {
            return s.to_string();
        }
        let mut out = String::new();
        let (mut start, mut i) = (0, 0);
        while let Some(at) = s[i..].find('\\') {
            let at = i + at;
            let len = escape_len(&s[at..]);
            out.push_str(&ref_run(&s[start..at]));
            out.push_str(&s[at..at + len]);
            i = at + len;
            start = i;
        }
        out.push_str(&ref_run(&s[start..]));
        ref_spans(&out)
    }

    /// What `scrub_line` gives by the reference.
    fn ref_line(line: &str) -> String {
        let rest = line.trim_start();
        if rest.is_empty() {
            return String::new();
        }
        let lead: String = line[..line.len() - rest.len()]
            .chars()
            .map(|c| if c == '\t' { c } else { ' ' })
            .collect();
        format!("{lead}{}", ref_escapes(&ref_redact(rest)))
    }

    /// #1040: a 16 MiB string that scrubs short (a token glued with `\u` escapes,
    /// repeated; blank space) is scrubbed only to [`PREVIEW_CEILING`], not whole: the
    /// preview is quick, shows the omitted marker, and no part of the token.
    #[test]
    fn a_preview_of_a_string_that_scrubs_short_is_bounded() {
        let unit = "Zq7Lm2Rx9Tb4\\u004b";
        let big = unit.repeat((16 << 20) / unit.len());
        for (name, v) in [
            ("token", json!({ "o": big })),
            ("spaces", json!({ "o": " ".repeat(16 << 20), "k": "v" })),
        ] {
            let started = std::time::Instant::now();
            let p = preview(&v, 512).unwrap();
            let took = started.elapsed();
            // Scrubbed whole, the token shape took 6.4 s in release; capped, under 30 ms.
            let bound =
                std::time::Duration::from_millis(if cfg!(debug_assertions) { 10_000 } else { 100 });
            assert!(took < bound, "{name}: {took:?}");
            assert!(!p.contains("Zq7Lm2Rx"), "{name}: {p}");
            assert!(p.contains("bytes omitted"), "{name}: {p}");
        }
        let t = preview_text(&format!("x {big}"), 512).unwrap();
        assert!(
            !t.contains("Zq7Lm2Rx") && t.contains("bytes omitted"),
            "{t}"
        );
        // A short string, and one that scrubs long enough, are as before.
        assert_eq!(scrub_prefix("plain text", 512), "plain text");
        let long = "word ".repeat(100_000);
        assert!(!scrub_prefix(&long, 512).contains("omitted"));
    }

    /// a4e7's 18 leaks of the round-4 prefilter, more of its probes, a weak key or an
    /// auth scheme left open before the next run, and one secret among 200 runs: each
    /// gives the reference's text.
    #[test]
    fn hand_cases_match_the_reference() {
        let tok = format!("{}{}", "Zq7Lm2Rx9Tb4", "Kd8Wf3Hs6Jn1");
        let nodigit = "AbCdEfGhIjKlMnOpQrStUvWx";
        let mut cases: Vec<(&str, String, Option<&str>)> = vec![
            (
                "tab_bearer_short",
                "x\\tBearer abc123".into(),
                Some("abc123"),
            ),
            (
                "tab_bearer_nodigit",
                format!("x\\tBearer {nodigit}"),
                Some("AbCdEfGh"),
            ),
            (
                "tab_basic",
                "x\\tBasic dXNlcjpwYXNz".into(),
                Some("dXNlcjpw"),
            ),
            ("tab_pin", "x\\tpin 4829".into(), Some("4829")),
            ("tab_key", "x\\tkey hunter".into(), Some("hunter")),
            ("tab_otp", "x\\totp code 482913".into(), Some("482913")),
            ("tab_pass", "x\\tpass hunter2".into(), Some("hunter2")),
            ("tab_pin_arrow", "x\\tpin -> 4829".into(), Some("4829")),
            (
                "pw_tab_val",
                "{\"o\":\"password\\thunter2\"}".into(),
                Some("hunter2"),
            ),
            (
                "bearer_tab_val",
                "{\"o\":\"Bearer\\tabc123\"}".into(),
                Some("abc123"),
            ),
            (
                "pw_b_val",
                "{\"o\":\"password\\bhunter2\"}".into(),
                Some("hunter2"),
            ),
            (
                "pw_f_val",
                "{\"o\":\"password\\fhunter2\"}".into(),
                Some("hunter2"),
            ),
            (
                "pw_r_val",
                "{\"o\":\"password\\rhunter2\"}".into(),
                Some("hunter2"),
            ),
            ("u_colon_pin", "x pin\\u003a1234 y".into(), Some("1234")),
            ("u_eq_token", "x token\\u003dabc y".into(), Some("abc")),
            (
                "u_space_pw",
                "x password\\u0020hunter2 y".into(),
                Some("hunter2"),
            ),
            (
                "u_tab_pw",
                "x password\\u0009hunter2 y".into(),
                Some("hunter2"),
            ),
            (
                "u_space_bearer",
                "x Bearer\\u0020abc123 y".into(),
                Some("abc123"),
            ),
            (
                "auth_tab_bearer",
                "{\"o\":\"Authorization:\\tBearer\\tabc123\"}".into(),
                Some("abc123"),
            ),
            (
                "pw_bs_val",
                "{\"o\":\"password\\\\hunter2\"}".into(),
                // `password\hunter2` with a real backslash reads as a path, not a key and
                // its value: neither pass takes it.
                None,
            ),
            (
                "u_eq_short",
                "x pw\\u003dabc y".into(),
                // `text_guard` keeps `pw=abc` unescaped too (`pin=`, `token=` go): a gap
                // of its own, not of the escapes.
                None,
            ),
            (
                "slash_tok",
                format!("x {}\\/{} y", &tok[..10], &tok[10..]),
                Some("Zq7Lm2Rx9T"),
            ),
            (
                "bs_alone_tok",
                format!("x {}\\{} y", &tok[..11], &tok[11..]),
                Some("Zq7Lm2Rx9T"),
            ),
            (
                "short_tok_esc",
                format!("x \\\"{}\\\" y", &tok[..18]),
                // 18 characters: short of a token's 20, in plain text too.
                None,
            ),
            (
                "jwt_esc",
                "x \\\"eyJhbGciOi.eyJzdWIiOi.SflKxwRJSM\\\" y".into(),
                Some("SflKxwRJSM"),
            ),
            (
                "pct_esc",
                "x \\\"pw%3Dhunter2\\\" y".into(),
                // The `pw=` gap of `text_guard` again (see `u_eq_short`).
                None,
            ),
            (
                "url_esc",
                "x \\\"https://bob:pw@h.example/x\\\" y".into(),
                Some("bob:pw"),
            ),
            (
                "q_key_val",
                "x \\\"pin\\\":\\\"4829\\\" y".into(),
                Some("4829"),
            ),
            (
                "weak_key_then_glued_token",
                format!("x\\pass\\{tok}9:"),
                Some("Zq7Lm2Rx9T"),
            ),
            (
                "bearer_then_token_run",
                format!("a\\Bearer\\{tok}"),
                Some("Zq7Lm2Rx9T"),
            ),
            (
                "key_eq_then_run",
                "a\\pw=\\hunter2".into(),
                // The key and its value in different runs, and `pw=` the gap above: a
                // check that no run carries state into the next, not of the value.
                None,
            ),
            (
                "open_bracket_then_run",
                "a\\secret {\\hunter2".into(),
                Some("hunter2"),
            ),
        ];
        let mut one_secret = String::new();
        let mut one_token = String::new();
        for i in 0..200 {
            one_secret.push_str(&match i {
                137 => "\\tpin=hunter2".to_string(),
                _ => format!("\\tabcdefghijklmn{i:03}"),
            });
            one_token.push_str(&match i {
                70 => format!("\\t{tok}"),
                _ => format!("\\tabcdefghijklmn{i:03}"),
            });
        }
        cases.push(("batch_one_secret", one_secret, Some("hunter2")));
        cases.push(("batch_one_token", one_token, Some("Zq7Lm2Rx9T")));
        // a4e7's last two: credentials in an escaped URL, a token cut twice by `\\u`.
        cases.push((
            "url_creds_esc",
            "x \\\"https://bob:pw77@h.example/x\\\" y".into(),
            Some("pw77"),
        ));
        cases.push((
            "u_split_tok_twice",
            format!(
                "x {}\\u0041{}\\u0042{} y",
                &tok[..8],
                &tok[8..16],
                &tok[16..]
            ),
            Some("Zq7Lm2Rx"),
        ));
        for (name, line, secret) in &cases {
            let out = scrub_line(line);
            assert_eq!(out, ref_line(line), "{name}: {line}");
            // Not only as the reference: the value itself is gone (#1040).
            if let Some(secret) = secret {
                assert!(!out.contains(secret), "{name}: {line} -> {out}");
            }
        }
    }

    /// a4e7's differential fuzz, seeded: 20k lines of secret words, values, tokens and
    /// every kind of escape, a tenth of them 60+ pieces long; the escape passes give the
    /// reference's text on every one.
    #[test]
    fn scrub_matches_the_unbatched_reference() {
        let frags: &[&str] = &[
            "password",
            "pw",
            "pin",
            "key",
            "token",
            "Bearer",
            "Basic",
            "otp",
            "auth",
            "session",
            "api_key",
            "secret",
            "is",
            "hunter2",
            "abc",
            "4829",
            "x",
            "Zq7Lm2Rx9Tb4Kd8Wf3Hs",
            "AbCdEfGhIjKlMnOpQrSt",
            "eyJhbGciOi.eyJzdWIiOi.SflKxwRJSM",
            "dXNlcjpwYXNz",
            "https://u:p@h/x",
            "%3D",
            "=",
            ":",
            "->",
            " ",
            " ",
            "\t",
            "\\t",
            "\\n",
            "\\\"",
            "\\\\",
            "\\/",
            "\\u0041",
            "\\u003d",
            "\\u003a",
            "\\u0020",
            "\\u0009",
            "\\x",
            "\\é",
            "\"",
            "'",
            "{",
            "}",
            "[",
            "]",
            ",",
            "\\b",
            "\\f",
            "\\r",
            "\\",
            "abcdefghijklmnop1",
            "zq",
            "(",
            ")",
            "[redacted]",
        ];
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut diffs = Vec::new();
        for n in 0..20_000 {
            let len = if n % 10 == 0 {
                60 + (next() % 200) as usize
            } else {
                1 + (next() % 14) as usize
            };
            let line: String = (0..len)
                .map(|_| frags[(next() % frags.len() as u64) as usize])
                .collect();
            let (got, want) = (scrub_line(&line), ref_line(&line));
            if got != want && diffs.len() < 5 {
                diffs.push(format!("in={line:?}\n got={got:?}\nwant={want:?}"));
            }
        }
        assert!(diffs.is_empty(), "{}", diffs.join("\n"));
    }
}
