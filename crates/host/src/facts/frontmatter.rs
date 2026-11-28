// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Lossless parser for the small YAML subset agent rule files use in their `---` header.
//!
//! Each top-level key keeps its exact source lines (`raw`), so a later writer can re-emit
//! unknown vendor keys byte-for-byte. Unsupported YAML (nested maps, block scalars) is kept
//! as raw text with an `info` diagnostic and never fails the file.

use super::model::Diagnostic;

/// Closing fence must appear within this many lines / bytes of the opening fence.
const MAX_FM_LINES: usize = 200;
const MAX_FM_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FmValue {
    Str(String),
    List(Vec<String>),
    /// Anything outside the subset; the source text after `key:` (and continuation lines).
    Raw(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FmEntry {
    /// Empty for lines that are not `key: value` (kept so nothing is lost).
    pub key: String,
    pub value: FmValue,
    /// Exact source lines of this entry, including line endings and trailing comments.
    pub raw: String,
    /// 1-based line number in the file (after the BOM).
    pub line: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Frontmatter {
    pub entries: Vec<FmEntry>,
    /// Exact text between the fences.
    pub raw: String,
}

#[derive(Debug, Clone, Default)]
pub struct Parsed<'a> {
    pub frontmatter: Option<Frontmatter>,
    /// Text after the closing fence line (or the whole input when there is no header).
    pub body: &'a str,
    pub diagnostics: Vec<Diagnostic>,
}

impl Frontmatter {
    pub fn get(&self, key: &str) -> Option<&FmValue> {
        self.entries.iter().find(|e| e.key == key).map(|e| &e.value)
    }

    pub fn get_str(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            FmValue::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn get_bool(&self, key: &str) -> Option<bool> {
        match self.get_str(key)?.to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" => Some(true),
            "false" | "no" | "off" => Some(false),
            _ => None,
        }
    }

    /// A list value, or a comma-separated string (Cursor `globs`, Copilot `applyTo`).
    pub fn get_list(&self, key: &str) -> Vec<String> {
        match self.get(key) {
            Some(FmValue::List(items)) => items.clone(),
            Some(FmValue::Str(s)) => s
                .split(',')
                .map(|p| unquote(p.trim()).to_string())
                .filter(|p| !p.is_empty())
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Exact source text of every entry whose key is not in `known`, in file order.
    pub fn extra_raw(&self, known: &[&str]) -> String {
        self.entries
            .iter()
            .filter(|e| !known.contains(&e.key.as_str()))
            .map(|e| e.raw.as_str())
            .collect()
    }
}

/// Splits `text` (BOM already stripped) into an optional header and the body.
pub fn parse(text: &str) -> Parsed<'_> {
    let Some(first_len) = fence_len(text) else {
        return Parsed {
            frontmatter: None,
            body: text,
            diagnostics: Vec::new(),
        };
    };
    let inner_start = first_len;
    let mut pos = inner_start;
    let mut line_no = 1usize;
    let mut close: Option<(usize, usize)> = None;
    while pos < text.len() && line_no <= MAX_FM_LINES && pos - inner_start <= MAX_FM_BYTES {
        line_no += 1;
        let line_end = text[pos..]
            .find('\n')
            .map(|i| pos + i + 1)
            .unwrap_or(text.len());
        if text[pos..line_end].trim_end_matches(['\n', '\r']) == "---" {
            close = Some((pos, line_end));
            break;
        }
        pos = line_end;
    }
    let Some((inner_end, body_start)) = close else {
        return Parsed {
            frontmatter: None,
            body: text,
            diagnostics: vec![Diagnostic::warn(
                "frontmatter_parse",
                "opening --- has no closing --- within 200 lines; treated as body",
                Some(1),
            )],
        };
    };
    let raw = &text[inner_start..inner_end];
    let mut diagnostics = Vec::new();
    let entries = parse_entries(raw, &mut diagnostics);
    Parsed {
        frontmatter: Some(Frontmatter {
            entries,
            raw: raw.to_string(),
        }),
        body: &text[body_start..],
        diagnostics,
    }
}

fn fence_len(text: &str) -> Option<usize> {
    if text.starts_with("---\n") {
        Some(4)
    } else if text.starts_with("---\r\n") {
        Some(5)
    } else {
        None
    }
}

/// Lines of `s`, each with its own line ending.
fn lines_with_endings(s: &str) -> Vec<&str> {
    s.split_inclusive('\n').collect()
}

fn parse_entries(raw: &str, diags: &mut Vec<Diagnostic>) -> Vec<FmEntry> {
    let lines = lines_with_endings(raw);
    let mut entries: Vec<FmEntry> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        // File line: opening fence is line 1, so inner line i is file line i + 2.
        let file_line = (i + 2) as u32;
        let line = lines[i];
        let content = line.trim_end_matches(['\n', '\r']);
        let trimmed = content.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            // Blank and comment lines stay with the entry above (or a keyless lead entry).
            match entries.last_mut() {
                Some(e) => e.raw.push_str(line),
                None => entries.push(FmEntry {
                    key: String::new(),
                    value: FmValue::Raw(String::new()),
                    raw: line.to_string(),
                    line: file_line,
                }),
            }
            i += 1;
            continue;
        }
        let indented = content.starts_with([' ', '\t']);
        let key_split = (!indented && !content.starts_with('-'))
            .then(|| content.split_once(':'))
            .flatten()
            .filter(|(k, _)| is_key(k.trim()));
        let Some((key, rest)) = key_split else {
            diags.push(Diagnostic::warn(
                "frontmatter_parse",
                format!("line {file_line} is not `key: value`; kept verbatim"),
                Some(file_line),
            ));
            entries.push(FmEntry {
                key: String::new(),
                value: FmValue::Raw(content.to_string()),
                raw: line.to_string(),
                line: file_line,
            });
            i += 1;
            continue;
        };
        let key = unquote(key.trim()).to_string();
        let rest = strip_comment(rest.trim());
        let mut raw_text = line.to_string();
        i += 1;
        // Continuation lines: indented or list items under this key.
        let mut cont: Vec<&str> = Vec::new();
        while i < lines.len() {
            let c = lines[i].trim_end_matches(['\n', '\r']);
            let ct = c.trim_start();
            if c.starts_with([' ', '\t']) || ct.starts_with("- ") || ct == "-" {
                cont.push(c);
                raw_text.push_str(lines[i]);
                i += 1;
            } else {
                break;
            }
        }
        let value = if rest.is_empty() {
            if cont.is_empty() {
                FmValue::Str(String::new())
            } else if cont.iter().all(|c| {
                let t = c.trim_start();
                t.starts_with("- ") || t == "-" || t.is_empty()
            }) {
                FmValue::List(
                    cont.iter()
                        .map(|c| c.trim_start().trim_start_matches('-').trim())
                        .map(|v| unquote(strip_comment(v)).to_string())
                        .filter(|v| !v.is_empty())
                        .collect(),
                )
            } else {
                diags.push(Diagnostic::info(
                    "unsupported_yaml",
                    format!("`{key}` uses nested YAML; kept verbatim"),
                    Some(file_line),
                ));
                FmValue::Raw(cont.join("\n"))
            }
        } else if rest.starts_with('[') && rest.ends_with(']') {
            FmValue::List(
                rest[1..rest.len() - 1]
                    .split(',')
                    .map(|p| unquote(p.trim()).to_string())
                    .filter(|p| !p.is_empty())
                    .collect(),
            )
        } else if rest.starts_with(['|', '>']) || !cont.is_empty() {
            diags.push(Diagnostic::info(
                "unsupported_yaml",
                format!("`{key}` uses a block scalar or continuation; kept verbatim"),
                Some(file_line),
            ));
            let mut v = rest.to_string();
            for c in &cont {
                v.push('\n');
                v.push_str(c);
            }
            FmValue::Raw(v)
        } else {
            FmValue::Str(unquote(rest).to_string())
        };
        entries.push(FmEntry {
            key,
            value,
            raw: raw_text,
            line: file_line,
        });
    }
    entries
}

fn is_key(k: &str) -> bool {
    let k = unquote(k);
    !k.is_empty()
        && k.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn unquote(s: &str) -> &str {
    let b = s.as_bytes();
    if b.len() >= 2
        && ((b[0] == b'"' && b[b.len() - 1] == b'"') || (b[0] == b'\'' && b[b.len() - 1] == b'\''))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

/// Drops a trailing ` # comment` outside quotes.
fn strip_comment(s: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut prev_space = true;
    for (i, c) in s.char_indices() {
        match (quote, c) {
            (None, '"' | '\'') if prev_space || i == 0 => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, '#') if prev_space => return s[..i].trim_end(),
            _ => {}
        }
        prev_space = c == ' ' || c == '\t';
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_header_means_whole_text_is_body() {
        let p = parse("# Title\n\nbody\n");
        assert!(p.frontmatter.is_none());
        assert_eq!(p.body, "# Title\n\nbody\n");
        assert!(p.diagnostics.is_empty());
    }

    #[test]
    fn cursor_mdc_header_parses_scalars_bools_and_comma_globs() {
        let src = "---\ndescription: Enforce layers\nglobs: src/**/*.rs, tests/*.rs\nalwaysApply: false\n---\n# Body\n";
        let p = parse(src);
        let fm = p.frontmatter.unwrap();
        assert_eq!(fm.get_str("description"), Some("Enforce layers"));
        assert_eq!(fm.get_bool("alwaysApply"), Some(false));
        assert_eq!(fm.get_list("globs"), vec!["src/**/*.rs", "tests/*.rs"]);
        assert_eq!(p.body, "# Body\n");
    }

    #[test]
    fn inline_and_block_lists_and_quotes() {
        let src = "---\nname: \"review-pr\"\ntags: [a, 'b', \"c\"]\nglobs:\n  - \"*.ts\"\n  - src/**  # trailing\n---\n";
        let fm = parse(src).frontmatter.unwrap();
        assert_eq!(fm.get_str("name"), Some("review-pr"));
        assert_eq!(fm.get_list("tags"), vec!["a", "b", "c"]);
        assert_eq!(fm.get_list("globs"), vec!["*.ts", "src/**"]);
    }

    #[test]
    fn unknown_keys_and_nested_yaml_are_preserved_byte_exact() {
        let extra = "x-vendor:\r\n  nested: 1\r\n  other: [2]\r\n# keep me\r\nlicense: MIT # c\r\n";
        let src = format!("---\r\ndescription: d\r\n{extra}alwaysApply: true\r\n---\r\nbody\r\n");
        let p = parse(&src);
        let fm = p.frontmatter.unwrap();
        assert_eq!(fm.extra_raw(&["description", "alwaysApply"]), extra);
        assert_eq!(fm.get_bool("alwaysApply"), Some(true));
        assert_eq!(fm.get_str("license"), Some("MIT"));
        assert!(p
            .diagnostics
            .iter()
            .any(|d| d.code == "unsupported_yaml" && d.line == Some(3)));
        assert_eq!(p.body, "body\r\n");
        let rebuilt: String = fm.entries.iter().map(|e| e.raw.as_str()).collect();
        assert_eq!(rebuilt, fm.raw, "entries tile the header exactly");
    }

    #[test]
    fn block_scalar_is_raw_and_bad_line_is_kept_with_warning() {
        let src = "---\ndescription: |\n  multi\n  line\njust words\n---\nB";
        let p = parse(src);
        let fm = p.frontmatter.unwrap();
        assert!(matches!(fm.get("description"), Some(FmValue::Raw(_))));
        assert!(p
            .diagnostics
            .iter()
            .any(|d| d.code == "frontmatter_parse" && d.line == Some(5)));
        assert_eq!(p.body, "B");
    }

    #[test]
    fn unclosed_header_is_body_with_warning() {
        let src = "---\ndescription: x\nno closing fence\n";
        let p = parse(src);
        assert!(p.frontmatter.is_none());
        assert_eq!(p.body, src);
        assert_eq!(p.diagnostics[0].code, "frontmatter_parse");
    }

    #[test]
    fn hash_inside_quotes_is_not_a_comment() {
        let fm = parse("---\ndescription: \"use # carefully\"\n---\n")
            .frontmatter
            .unwrap();
        assert_eq!(fm.get_str("description"), Some("use # carefully"));
    }
}
