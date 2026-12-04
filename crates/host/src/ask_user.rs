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

/// Words that make a question a human gate (Human Review approve / reject, git actions).
/// Word starts that name a human gate (approve, approving, approval, rejected, committed,
/// merging, accept...). Over-matching only asks the agent to rephrase; a gate slipping
/// through would let it ask for an approval in chat.
const GATE_STEMS: &[&str] = &[
    "approv", "reject", "commit", "merg", "accept", "lgtm", "signoff",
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

/// Whether `text` names a human gate: a word starting with a [`GATE_STEMS`] entry, after
/// look-alike letters are folded and invisible characters dropped. A word that still mixes
/// Latin with other letters is refused too (a look-alike this table does not know).
fn names_a_gate(text: &str) -> bool {
    let visible: String = text
        .chars()
        .filter(|c| {
            !matches!(
                c,
                '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{feff}' | '\u{00ad}'
            )
        })
        .collect();
    visible
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .any(|w| {
            let mixed = w.chars().any(|c| c.is_ascii_alphabetic())
                && w.chars().any(|c| c.is_alphabetic() && !c.is_ascii());
            let folded: String = w
                .chars()
                .map(fold_lookalike)
                .flat_map(char::to_lowercase)
                .collect();
            mixed || GATE_STEMS.iter().any(|stem| folded.starts_with(stem))
        })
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
        // Ordinary words, and non-Latin text that names no gate, are fine.
        for ok in [
            "Which emerging pattern should I chase first?",
            "\u{413}\u{434}\u{435} \u{43f}\u{430}\u{434}\u{430}\u{435}\u{442}?",
            "Which build?",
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
