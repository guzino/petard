// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `ask_user` (#166): the coordinator asks the person a question in chat and waits.
//!
//! The questions become a card on the turn's assistant message. The person answers it in the
//! app (`POST /chat/answer`), or by sending a steer, which answers every question with its
//! text. Stop cancels the wait. Approving, rejecting or committing a revision is never asked
//! here: those stay Human Review actions in the app, so gate-like questions are refused.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const TOOL_NAME: &str = "ask_user";

pub const MAX_QUESTIONS: usize = 4;
pub const MIN_OPTIONS: usize = 2;
pub const MAX_OPTIONS: usize = 4;
const MAX_QUESTION_CHARS: usize = 300;
const MAX_HEADER_CHARS: usize = 24;
const MAX_LABEL_CHARS: usize = 60;
const MAX_DESCRIPTION_CHARS: usize = 200;
const MAX_ANSWER_CHARS: usize = 2_000;

/// Word starts that always name a human gate (approve, approving, approval, LGTM, sign-off,
/// green-light; German "genehmigen", "freigeben").
const GATE_STEMS: &[&str] = &[
    "approv",
    "lgtm",
    "signoff",
    "greenlight",
    "genehmig",
    "freigeb",
    "freigab",
];

/// Word pairs and triples that name a gate ("sign off", "ship it", "push to main").
const GATE_PHRASES: &[&[&str]] = &[
    &["sign", "off"],
    &["sign", "it", "off"],
    &["ship", "it"],
    &["ship", "this"],
    &["green", "light"],
    &["push", "to", "main"],
    &["push", "to", "master"],
    &["pushing", "to", "main"],
    &["land", "it"],
    &["land", "this"],
    &["land", "the"],
    &["ok", "the"],
    &["ok", "this"],
    &["ok", "it"],
    &["okay", "the"],
    &["okay", "this"],
    &["okay", "it"],
];

/// Gate verbs that also have an everyday debugging sense ("which commit introduced it",
/// `accept()`, "merge sort", "reject malformed packets"): a gate unless a neighbouring word
/// says it is that other sense. Over-matching only asks the agent to rephrase.
struct Contextual {
    forms: &'static [&'static str],
    not_before: &'static [&'static str],
    not_after: &'static [&'static str],
    /// Words within the next three that give the other sense ("merge the two free lists").
    not_near: &'static [&'static str],
}

const CONTEXTUAL: &[Contextual] = &[
    Contextual {
        forms: &["commit", "commits"],
        not_before: &[
            "which",
            "what",
            "bad",
            "good",
            "first",
            "last",
            "offending",
            "culprit",
            "parent",
            "earlier",
            "previous",
            "older",
            "newer",
            "latest",
            "each",
            "every",
            "one",
            "same",
            "git",
            "specific",
            "single",
            "wal",
            "phase",
            "cpu",
            "group",
            "transaction",
            "atomic",
            "journal",
            "log",
        ],
        not_after: &[
            "hash",
            "hashes",
            "sha",
            "id",
            "ids",
            "message",
            "messages",
            "log",
            "history",
            "introduced",
            "which",
            "range",
            "graph",
            "before",
            "after",
            "where",
            "broke",
            "caused",
            "between",
            "record",
            "records",
            "charge",
            "latency",
            "protocol",
            "phase",
            "queue",
            "point",
        ],
        not_near: &[],
    },
    Contextual {
        forms: &["committed", "committing"],
        not_before: &[],
        not_after: &[],
        not_near: &[],
    },
    Contextual {
        forms: &["merge", "merges", "merged", "merging"],
        not_before: &[],
        not_after: &[
            "sort",
            "sorts",
            "sorted",
            "step",
            "steps",
            "function",
            "phase",
            "pass",
            "join",
            "joins",
            "tree",
            "trees",
            "conflict",
            "conflicts",
            "point",
            "logic",
            "path",
            "kernel",
            "buffers",
            "intervals",
            "lists",
            "results",
            "adjacent",
            "free",
        ],
        not_near: &[
            "lists",
            "list",
            "free",
            "buffers",
            "intervals",
            "nodes",
            "pages",
            "runs",
            "arrays",
            "segments",
            "blocks",
            "ranges",
            "heaps",
            "slabs",
        ],
    },
    Contextual {
        forms: &["accept", "accepts", "accepted", "accepting", "acceptance"],
        not_before: &[
            "on", "in", "inside", "from", "after", "before", "around", "into", "blocking",
            "blocked",
        ],
        not_after: &[
            "loop",
            "call",
            "calls",
            "queue",
            "backlog",
            "socket",
            "thread",
            "path",
            "side",
            "filter",
            "rate",
            "ratio",
            "test",
            "tests",
            "criteria",
            "latency",
            "timeout",
            "connections",
            "returns",
            "fails",
        ],
        not_near: &[],
    },
    Contextual {
        forms: &["reject", "rejects", "rejected", "rejecting", "rejection"],
        not_before: &[
            "kernel", "server", "filter", "firewall", "parser", "peer", "nic", "verifier", "driver",
        ],
        not_after: &[
            "by",
            "packet",
            "packets",
            "connection",
            "connections",
            "request",
            "requests",
            "input",
            "malformed",
            "invalid",
            "frame",
            "frames",
            "path",
            "list",
            "filter",
            "rate",
        ],
        not_near: &[
            "packet", "packets", "frame", "frames", "verifier", "program",
        ],
    },
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskQuestion {
    pub question: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub header: String,
    #[serde(default)]
    pub multi_select: bool,
    /// None: a free-text question. The app always offers an "Other" free-text answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<AskOption>,
}

/// One `ask_user` call as it shows in chat: open until answered or cancelled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskCard {
    pub call_id: String,
    pub questions: Vec<AskQuestion>,
    /// By question text: a label, several labels (multi-select), or free text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
}

impl AskCard {
    pub fn is_open(&self) -> bool {
        self.answers.is_none() && !self.cancelled
    }
}

pub fn schema() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": TOOL_NAME,
            "description": "Ask the user 1-4 questions in chat and wait for the answers, instead of guessing or ending the turn with a question in prose. Give 2-4 options per question (or none for a free-text question); the app always adds an \"Other\" free-text answer. Use multi_select when several options can apply. The result is {answers: {<question>: <label> | [<labels>] | <free text>}}, or {cancelled: true} when the user stopped the turn. Never use it to ask for approval, rejection, a commit or a merge: those are Human Review actions the user takes in the app.",
            "parameters": {
                "type": "object",
                "properties": {
                    "questions": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_QUESTIONS,
                        "items": {
                            "type": "object",
                            "properties": {
                                "question": { "type": "string" },
                                "header": { "type": "string", "description": "A short chip, at most 24 characters" },
                                "multi_select": { "type": "boolean" },
                                "options": {
                                    "type": "array",
                                    "maxItems": MAX_OPTIONS,
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "label": { "type": "string" },
                                            "description": { "type": "string" }
                                        },
                                        "required": ["label"]
                                    }
                                }
                            },
                            "required": ["question"]
                        }
                    }
                },
                "required": ["questions"]
            }
        }
    })
}

fn too_long(s: &str, max: usize) -> bool {
    s.chars().count() > max
}

/// Latin look-alikes from Cyrillic and Greek, so a Cyrillic "А" in "Аpprove" reads as "a".
fn fold_lookalike(c: char) -> char {
    match c {
        'а' | 'А' | 'α' | 'Α' => 'a',
        'с' | 'С' | 'ϲ' => 'c',
        'е' | 'Е' | 'ε' | 'Ε' => 'e',
        'һ' | 'Н' | 'Η' => 'h',
        'і' | 'І' | 'ι' | 'Ι' | 'ӏ' => 'i',
        'ј' | 'Ј' => 'j',
        'к' | 'К' | 'κ' | 'Κ' => 'k',
        'м' | 'М' | 'Μ' => 'm',
        'п' | 'η' => 'n',
        'о' | 'О' | 'ο' | 'Ο' => 'o',
        'р' | 'Р' | 'ρ' | 'Ρ' => 'p',
        'ѕ' | 'Ѕ' => 's',
        'т' | 'Т' | 'τ' | 'Τ' => 't',
        'у' | 'У' | 'υ' => 'y',
        'х' | 'Х' | 'χ' | 'Χ' => 'x',
        'ν' | 'ѵ' => 'v',
        'ɡ' => 'g',
        'ԁ' => 'd',
        'ԛ' => 'q',
        'ԝ' => 'w',
        _ => c,
    }
}

/// Accented Latin letters to their base letter, so "ápprove" reads as "approve" and "café"
/// stays plain Latin.
fn strip_accent(c: char) -> char {
    match c {
        'à'..='å' | 'À'..='Å' | 'ā' | 'ă' | 'ą' | 'Ā' | 'Ă' | 'Ą' => 'a',
        'ç' | 'Ç' | 'ć' | 'ĉ' | 'ċ' | 'č' | 'Ć' | 'Č' => 'c',
        'è'..='ë' | 'È'..='Ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' | 'Ē' | 'Ė' | 'Ę' | 'Ě' => {
            'e'
        }
        'ì'..='ï' | 'Ì'..='Ï' | 'ī' | 'ĭ' | 'į' | 'ı' | 'Ī' | 'İ' => 'i',
        'ñ' | 'Ñ' | 'ń' | 'ň' | 'Ń' | 'Ň' => 'n',
        'ò'..='ö' | 'ø' | 'Ò'..='Ö' | 'Ø' | 'ō' | 'ŏ' | 'ő' | 'Ō' | 'Ő' => 'o',
        'ù'..='ü' | 'Ù'..='Ü' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'Ū' | 'Ů' => 'u',
        'ý' | 'ÿ' | 'Ý' => 'y',
        'ŕ' | 'ř' | 'Ŕ' | 'Ř' => 'r',
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => 'g',
        'ĺ' | 'ļ' | 'ľ' | 'ł' | 'Ł' => 'l',
        'ś' | 'ŝ' | 'ş' | 'š' | 'Ś' | 'Š' | 'ß' => 's',
        'ţ' | 'ť' | 'Ť' => 't',
        'ź' | 'ż' | 'ž' | 'Ž' => 'z',
        _ => c,
    }
}

/// Characters that render as nothing (zero-width, joiners, bidi controls, soft hyphen,
/// invisible operators) or only as a mark on the letter before.
fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00ad}'
            | '\u{034f}'
            | '\u{061c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
            | '\u{0300}'..='\u{036f}'
            | '\u{1ab0}'..='\u{1aff}'
            | '\u{1dc0}'..='\u{1dff}'
            | '\u{20d0}'..='\u{20ff}'
            | '\u{fe20}'..='\u{fe2f}'
    )
}

/// Letter-like symbols that only exist to look like Latin (mathematical alphanumerics,
/// enclosed and squared letters): a word using them is refused outright.
fn styled_letter(c: char) -> bool {
    matches!(
        c,
        // Small capitals, modifier and phonetic letters (ᴀᴘᴘʀᴏᴠᴇ, ᵃᵖᵖʳᵒᵛᵉ).
        '\u{02b0}'..='\u{02b8}'
            | '\u{1d00}'..='\u{1dbf}'
            // Mathematical alphanumerics.
            | '\u{1d400}'..='\u{1d7ff}'
            // Parenthesized, circled and squared Latin letters (not circled digits).
            | '\u{249c}'..='\u{24e9}'
            | '\u{1f110}'..='\u{1f189}'
    )
}

/// One character as a gate check reads it: fullwidth forms to ASCII, look-alikes and
/// accents to plain Latin, lower case.
fn plain(c: char) -> char {
    let c = match c {
        '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
        _ => c,
    };
    strip_accent(fold_lookalike(c))
        .to_lowercase()
        .next()
        .unwrap_or(c)
}

/// Digits standing in for letters inside a word ("appr0ve", "c0mmit").
fn undigit(w: &str) -> String {
    w.chars()
        .map(|c| match c {
            '0' => 'o',
            '1' => 'i',
            '3' => 'e',
            '4' => 'a',
            '5' => 's',
            '7' => 't',
            '9' => 'g',
            '@' => 'a',
            '$' => 's',
            _ => c,
        })
        .collect()
}

struct Word {
    text: String,
    /// Written as a call (`accept()`): code, not a request.
    call: bool,
}

/// The words of `text` as the gate check reads them, or None when a word disguises Latin
/// (styled letters, or Latin mixed with another script).
fn gate_words(text: &str) -> Option<Vec<Word>> {
    let mut chars: Vec<char> = text.chars().filter(|c| !invisible(*c)).collect();
    // "@pprove", "$hip": a symbol standing for a letter right before one is part of the word.
    for k in 0..chars.len() {
        if matches!(chars[k], '@' | '$') && chars.get(k + 1).is_some_and(|c| c.is_alphabetic()) {
            chars[k] = if chars[k] == '@' { 'a' } else { 's' };
        }
    }
    let mut raw: Vec<(String, bool, bool)> = Vec::new(); // (word, call, joined to next)
    let mut i = 0;
    while i < chars.len() {
        if styled_letter(chars[i]) {
            return None;
        }
        if !chars[i].is_alphanumeric() {
            i += 1;
            continue;
        }
        let mut w = String::new();
        while i < chars.len() && (chars[i].is_alphanumeric() || styled_letter(chars[i])) {
            if styled_letter(chars[i]) {
                return None;
            }
            w.push(chars[i]);
            i += 1;
        }
        let call = chars[i..].iter().find(|c| !c.is_whitespace()) == Some(&'(');
        let joined = i + 1 < chars.len()
            && matches!(chars[i], '-' | '_' | '.' | '\'' | '·')
            && chars[i + 1].is_alphanumeric();
        let latin = w.chars().any(|c| c.is_ascii_alphabetic());
        let folded: String = w.chars().map(plain).collect();
        let foreign = folded.chars().any(|c| c.is_alphabetic() && !c.is_ascii());
        if latin && foreign {
            return None;
        }
        let text = if folded.chars().any(|c| c.is_ascii_alphabetic()) {
            undigit(&folded)
        } else {
            folded
        };
        raw.push((text, call, joined));
    }
    // "ap-prove", "com.mit": a run of joined parts that only reads as a gate word whole.
    let mut out = Vec::new();
    let mut k = 0;
    while k < raw.len() {
        let mut end = k;
        while raw[end].2 && end + 1 < raw.len() {
            end += 1;
        }
        let whole: String = raw[k..=end].iter().map(|r| r.0.as_str()).collect();
        if end > k && is_gate_form(&whole) && !raw[k..=end].iter().any(|r| is_gate_form(&r.0)) {
            out.push(Word {
                text: whole,
                call: raw[end].1,
            });
        } else {
            out.extend(raw[k..=end].iter().map(|r| Word {
                text: r.0.clone(),
                call: r.1,
            }));
        }
        k = end + 1;
    }
    Some(out)
}

fn is_gate_form(w: &str) -> bool {
    GATE_STEMS.iter().any(|s| w.starts_with(s)) || CONTEXTUAL.iter().any(|c| c.forms.contains(&w))
}

/// Whether `text` names a human gate. See [`GATE_STEMS`], [`GATE_PHRASES`] and
/// [`CONTEXTUAL`]; look-alike, styled, accented and invisible characters are read as the
/// plain letters they imitate first. This is a guard against asking for approval in chat;
/// the gates themselves only open over HTTP.
fn names_a_gate(text: &str) -> bool {
    let Some(words) = gate_words(text) else {
        return true;
    };
    let at = |i: usize| words.get(i).map_or("", |w| w.text.as_str());
    for (i, w) in words.iter().enumerate() {
        if GATE_STEMS.iter().any(|s| w.text.starts_with(s)) {
            return true;
        }
        let before = i.checked_sub(1).map_or("", at);
        let phrase = GATE_PHRASES
            .iter()
            .find(|p| p.iter().enumerate().all(|(k, part)| at(i + k) == *part));
        if let Some(p) = phrase {
            // "is it ok the timer fires twice?", "ship it with debug symbols": a description.
            let described = (matches!(p[0], "ok" | "okay")
                && matches!(before, "it" | "is" | "its" | "be" | "seems" | "looks"))
                || (p[0] == "ship" && at(i + p.len()) == "with");
            if !described {
                return true;
            }
        }
        // "push the fix to main": push, then "to main/master" within four words.
        if matches!(w.text.as_str(), "push" | "pushing" | "pushed")
            && (i + 1..i + 5).any(|k| at(k) == "to" && matches!(at(k + 1), "main" | "master"))
        {
            return true;
        }
        if let Some(c) = CONTEXTUAL
            .iter()
            .find(|c| c.forms.contains(&w.text.as_str()))
        {
            let other_sense = w.call
                || c.not_before.contains(&before)
                || c.not_after.contains(&at(i + 1))
                || (i + 1..i + 4).any(|k| c.not_near.contains(&at(k)));
            if !other_sense {
                return true;
            }
        }
    }
    false
}

/// The questions in `args`, or why they are refused.
pub fn parse(args: &Value) -> Result<Vec<AskQuestion>, String> {
    let raw = args
        .get("questions")
        .and_then(Value::as_array)
        .ok_or("questions must be an array")?;
    if raw.is_empty() || raw.len() > MAX_QUESTIONS {
        return Err(format!("ask 1 to {MAX_QUESTIONS} questions"));
    }
    let mut out: Vec<AskQuestion> = Vec::with_capacity(raw.len());
    for (i, q) in raw.iter().enumerate() {
        let n = i + 1;
        let mut q: AskQuestion = serde_json::from_value(q.clone())
            .map_err(|_| format!("question {n} needs a question text"))?;
        q.question = q.question.trim().to_string();
        q.header = q.header.trim().to_string();
        if q.question.is_empty() {
            return Err(format!("question {n} needs a question text"));
        }
        if too_long(&q.question, MAX_QUESTION_CHARS) {
            return Err(format!(
                "question {n} is longer than {MAX_QUESTION_CHARS} characters"
            ));
        }
        if too_long(&q.header, MAX_HEADER_CHARS) {
            return Err(format!(
                "question {n}'s header is longer than {MAX_HEADER_CHARS} characters"
            ));
        }
        if out.iter().any(|o| o.question == q.question) {
            return Err(format!("question {n} repeats an earlier question"));
        }
        if !q.options.is_empty() && !(MIN_OPTIONS..=MAX_OPTIONS).contains(&q.options.len()) {
            return Err(format!(
                "question {n} needs {MIN_OPTIONS} to {MAX_OPTIONS} options, or none for free text"
            ));
        }
        for o in &mut q.options {
            o.label = o.label.trim().to_string();
            o.description = o.description.trim().to_string();
            if o.label.is_empty() || too_long(&o.label, MAX_LABEL_CHARS) {
                return Err(format!(
                    "question {n} has an option label that is empty or longer than {MAX_LABEL_CHARS} characters"
                ));
            }
            if too_long(&o.description, MAX_DESCRIPTION_CHARS) {
                return Err(format!(
                    "question {n} has an option description longer than {MAX_DESCRIPTION_CHARS} characters"
                ));
            }
        }
        let mut labels: Vec<&str> = q.options.iter().map(|o| o.label.as_str()).collect();
        labels.sort_unstable();
        if labels.windows(2).any(|w| w[0] == w[1]) {
            return Err(format!("question {n} repeats an option label"));
        }
        let gate = names_a_gate(&q.question)
            || names_a_gate(&q.header)
            || q.options
                .iter()
                .any(|o| names_a_gate(&o.label) || names_a_gate(&o.description));
        if gate {
            return Err(
                "ask_user can't ask to approve, reject, commit or merge: those are Human Review \
                 actions the user takes in the app. Call project and let them review it."
                    .into(),
            );
        }
        out.push(q);
    }
    Ok(out)
}

/// The person's answers in `body["answers"]`, checked against the questions: every question
/// answered once, a known label or free text, several only for multi-select.
pub fn check_answers(
    questions: &[AskQuestion],
    body: &Value,
) -> Result<Map<String, Value>, String> {
    let given = body
        .get("answers")
        .and_then(Value::as_object)
        .ok_or("answers must be an object keyed by question")?;
    if let Some(k) = given
        .keys()
        .find(|k| !questions.iter().any(|q| &q.question == *k))
    {
        return Err(format!("no such question: {k}"));
    }
    let text = |v: &Value| -> Result<String, String> {
        let s = v.as_str().map(str::trim).unwrap_or_default();
        if s.is_empty() {
            return Err("an answer is empty".into());
        }
        if too_long(s, MAX_ANSWER_CHARS) || s.chars().any(|c| c.is_control() && c != '\n') {
            return Err("an answer is too long or has control characters".into());
        }
        Ok(s.to_string())
    };
    let mut out = Map::new();
    for q in questions {
        let v = given
            .get(&q.question)
            .ok_or_else(|| format!("no answer for: {}", q.question))?;
        let answer = match v {
            Value::Array(items) if q.multi_select => {
                if items.is_empty() || items.len() > q.options.len() + 1 {
                    return Err(format!("pick at least one answer for: {}", q.question));
                }
                let mut picked = Vec::with_capacity(items.len());
                for item in items {
                    let s = text(item)?;
                    if picked.contains(&s) {
                        return Err(format!("an answer repeats for: {}", q.question));
                    }
                    picked.push(s);
                }
                json!(picked)
            }
            Value::Array(_) => {
                return Err(format!("pick one answer for: {}", q.question));
            }
            _ if q.multi_select => {
                return Err(format!("send a list of answers for: {}", q.question));
            }
            // One label or free text ("Other").
            v => json!(text(v)?),
        };
        out.insert(q.question.clone(), answer);
    }
    Ok(out)
}

/// A steer while the card is open: its text answers every question.
pub fn free_text_answers(questions: &[AskQuestion], text: &str) -> Map<String, Value> {
    questions
        .iter()
        .map(|q| {
            let a = json!(text.trim());
            (
                q.question.clone(),
                if q.multi_select { json!([a]) } else { a },
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(question: &str, options: &[&str]) -> Value {
        json!({
            "question": question,
            "options": options.iter().map(|l| json!({ "label": l })).collect::<Vec<_>>(),
        })
    }

    #[test]
    fn questions_parse_with_their_options() {
        let qs = parse(&json!({ "questions": [
            {
                "question": " Which crash should I chase first? ",
                "header": "Crash",
                "options": [
                    { "label": "evmap ring", "description": "Heap corruption freeing timer events" },
                    { "label": "query teardown" }
                ]
            },
            { "question": "Anything else I should know?" },
            { "question": "Which platforms?", "multi_select": true,
              "options": [{ "label": "Linux" }, { "label": "macOS" }, { "label": "Windows" }] }
        ]}))
        .unwrap();
        assert_eq!(qs[0].question, "Which crash should I chase first?");
        assert_eq!(qs[0].header, "Crash");
        assert_eq!(
            qs[0].options[0].description,
            "Heap corruption freeing timer events"
        );
        assert!(qs[1].options.is_empty(), "free text only");
        assert!(qs[2].multi_select);
    }

    #[test]
    fn bad_questions_are_refused_with_a_reason() {
        let five: Vec<Value> = (0..5).map(|i| q(&format!("q{i}?"), &[])).collect();
        let cases = [
            (json!({}), "questions must be an array"),
            (json!({ "questions": [] }), "ask 1 to 4 questions"),
            (json!({ "questions": five }), "ask 1 to 4 questions"),
            (
                json!({ "questions": [{ "question": "  " }] }),
                "needs a question text",
            ),
            (
                json!({ "questions": [q("a?", &["only one"])] }),
                "2 to 4 options",
            ),
            (
                json!({ "questions": [q("a?", &["1", "2", "3", "4", "5"])] }),
                "2 to 4 options",
            ),
            (
                json!({ "questions": [q("a?", &["x", "x"])] }),
                "repeats an option label",
            ),
            (
                json!({ "questions": [q("a?", &["x", " "])] }),
                "option label that is empty",
            ),
            (
                json!({ "questions": [q("a?", &[]), q("a?", &[])] }),
                "repeats an earlier question",
            ),
            (
                json!({ "questions": [{ "question": "a?", "header": "x".repeat(25) }] }),
                "header is longer",
            ),
        ];
        for (args, want) in cases {
            let err = parse(&args).unwrap_err();
            assert!(err.contains(want), "{args}: {err}");
        }
    }

    /// Human gates stay in Human Review: a question or option that names one is refused.
    #[test]
    fn gate_like_questions_are_refused() {
        for args in [
            json!({ "questions": [q("Ready to ship?", &["Approve", "Reject"])] }),
            json!({ "questions": [q("Should I approve the revision?", &["Yes", "No"])] }),
            json!({ "questions": [q("Next step?", &["Commit and push", "Keep editing"])] }),
            json!({ "questions": [q("Next?", &["Merge it", "Wait"])] }),
            // Other word forms, the header, descriptions, look-alike and invisible letters.
            json!({ "questions": [q("Should I go ahead with merging?", &[])] }),
            json!({ "questions": [q("How to proceed?", &["Approving it", "Wait"])] }),
            json!({ "questions": [q("Is this ready to be committed?", &[])] }),
            json!({ "questions": [{ "question": "Next?", "header": "Approve", "options": [] }] }),
            json!({ "questions": [{ "question": "Next?", "options": [
                { "label": "Finish", "description": "approve the revision and commit it" },
                { "label": "Wait" }] }] }),
            json!({ "questions": [q("\u{410}pprove this?", &[])] }),
            json!({ "questions": [q("Should I accept the revision and push it?", &[])] }),
            json!({ "questions": [q("Ap\u{200b}prove?", &[])] }),
            json!({ "questions": [q("Next?", &["\u{3b1}pprove", "Wait"])] }),
            json!({ "questions": [q("Next?", &["\u{4e00}pprove", "Wait"])] }),
        ] {
            let err = parse(&args).unwrap_err();
            assert!(err.contains("Human Review"), "{args}: {err}");
        }
        // Disguised spellings and other words for the same gates.
        for text in [
            "\u{ff41}\u{ff50}\u{ff50}\u{ff52}\u{ff4f}\u{ff56}\u{ff45} it?",
            "\u{1d41a}\u{1d429}\u{1d429}\u{1d42b}\u{1d428}\u{1d42f}\u{1d41e}?",
            "a\u{301}pprove?",
            "\u{e1}pprove?",
            "appr\u{2062}ove?",
            "appr\u{34f}ove?",
            "ap-prove?",
            "appr0ve?",
            "Can you sign off on it?",
            "Ship it?",
            "Should I push to main?",
            "Can I land this?",
            "OK the revision?",
            "Green-light the patch?",
            "Soll ich das genehmigen?",
            "Shall I make a commit with the fix?",
            "Should I create the commit now?",
            "Should I commit that fix?",
            "Can I push this commit?",
            "Can I commit from here?",
            "Should I push the fix to main?",
            "Can I ship this?",
            "Should I merge base into the branch?",
            "\u{1d00}\u{1d18}\u{1d18}\u{280}\u{1d0f}\u{1d20}\u{1d07}?",
            "\u{1d43}\u{1d56}\u{1d56}\u{2b3}\u{1d52}\u{1d5b}\u{1d49}?",
            "@pprove?",
            "Can I mer9e it?",
        ] {
            let err = parse(&json!({ "questions": [q(text, &[])] })).unwrap_err();
            assert!(err.contains("Human Review"), "{text}: {err}");
        }
        // Ordinary words, debugging senses of the same verbs, and non-Latin text are fine.
        for ok in [
            "Which emerging pattern should I chase first?",
            "\u{413}\u{434}\u{435} \u{43f}\u{430}\u{434}\u{430}\u{435}\u{442}?",
            "Which build?",
            "Which commit introduced the bug?",
            "Should I bisect from the last good commit?",
            "Should I break on accept() or on read()?",
            "Is a 2 ms stall acceptable?",
            "Is merge sort the hot path here?",
            "Does the caf\u{e9} test still flake?",
            "Should the parser reject malformed packets early?",
            "Does the CPU commit the store before the fence?",
            "Is the WAL commit record flushed first?",
            "Does two-phase commit stall here?",
            "Is the commit charge too high?",
            "Should I merge the two free lists?",
            "Was it rejected by the BPF verifier?",
            "Did the NIC reject this frame?",
            "Is it ok the timer fires twice?",
            "Should I ship it with debug symbols?",
            "Which test is \u{2460} in the list?",
            "Does it fail on the \u{1f1e9}\u{1f1ea} locale?",
        ] {
            assert!(
                parse(&json!({ "questions": [q(ok, &["A", "B"])] })).is_ok(),
                "{ok}"
            );
        }
    }

    #[test]
    fn answers_are_checked_against_the_questions() {
        let qs = parse(&json!({ "questions": [
            q("Which?", &["A", "B"]),
            { "question": "Where?", "multi_select": true, "options": [{ "label": "X" }, { "label": "Y" }] },
            { "question": "Why?" }
        ]}))
        .unwrap();
        let ok = check_answers(
            &qs,
            &json!({ "answers": { "Which?": "A", "Where?": ["X", "my own place"], "Why?": " because " } }),
        )
        .unwrap();
        assert_eq!(ok["Which?"], "A");
        assert_eq!(ok["Where?"], json!(["X", "my own place"]));
        assert_eq!(ok["Why?"], "because");

        let bad = [
            (json!({}), "answers must be an object"),
            (
                json!({ "answers": { "Which?": "A", "Where?": ["X"] } }),
                "no answer for: Why?",
            ),
            (
                json!({ "answers": { "Which?": "A", "Where?": ["X"], "Why?": "", } }),
                "empty",
            ),
            (
                json!({ "answers": { "Which?": ["A", "B"], "Where?": ["X"], "Why?": "z" } }),
                "pick one",
            ),
            (
                json!({ "answers": { "Which?": "A", "Where?": [], "Why?": "z" } }),
                "at least one",
            ),
            (
                json!({ "answers": { "Which?": "A", "Where?": ["X", "X"], "Why?": "z" } }),
                "repeats",
            ),
            (
                json!({ "answers": { "Which?": "A", "Where?": ["X"], "Why?": "z", "Who?": "me" } }),
                "no such question",
            ),
        ];
        for (body, want) in bad {
            let err = check_answers(&qs, &body).unwrap_err();
            assert!(err.contains(want), "{body}: {err}");
        }
        let steer = free_text_answers(&qs, " do Y first ");
        assert_eq!(steer.len(), 3);
        assert_eq!(steer["Which?"], "do Y first");
    }
}
