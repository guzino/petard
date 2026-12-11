// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Text that reaches op events from agents or external servers (#855): hidden
//! characters stripped, secret shapes redacted, lengths bounded, paths kept inside the
//! project. No dependencies: petard-host includes this file too (`#[path]`), so both
//! sides redact the same way.

/// The longest workspace path a focus keeps.
const MAX_PATH: usize = 512;

/// Characters a summary or focus string never shows: control characters and the
/// invisible ones that reorder or hide text (bidi overrides and isolates, zero-width
/// marks, the BOM).
pub fn is_hidden_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}'
        )
}

/// `s` with hidden characters gone (a control character becomes a space), at most
/// `max` characters, `...` marking a cut.
pub fn clean_text(s: &str, max: usize) -> String {
    let mut out = String::new();
    for (n, c) in s.chars().enumerate() {
        if n >= max {
            out.push_str("...");
            break;
        }
        if c.is_control() {
            out.push(' ');
        } else if !is_hidden_char(c) {
            out.push(c);
        }
    }
    out.trim().to_string()
}

/// Words that name a secret, as the last `-`/`_`/`.` part of a key (`X-Api-Key`,
/// `db_pass`). Longer ones also count inside a word (`aws_secret_access_key`).
const SECRET_WORDS: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "pass",
    "pwd",
    "key",
    "apikey",
    "bearer",
    "authorization",
    "auth",
    "credential",
    "credentials",
    "cookie",
    "session",
    "otp",
    "pin",
];

/// Does `word` (a key, or a word of text) name a secret?
pub fn names_secret(word: &str) -> bool {
    let w = word
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_ascii_lowercase();
    let last = w.rsplit(['-', '_', '.']).next().unwrap_or("");
    SECRET_WORDS.contains(&last) || SECRET_WORDS.iter().any(|h| h.len() >= 5 && w.contains(h))
}

/// A run that reads as a key or token rather than a word: 20+ characters of base64,
/// base64url or hex with both letters and numerals. Hex addresses (`0x...`) are not.
pub fn token_shaped(s: &str) -> bool {
    let s = s.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ')' | '(' | '.'));
    s.len() >= 20
        && !s.starts_with("0x")
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '/' | '='))
        && s.chars().any(|c| c.is_ascii_alphabetic())
        && s.chars()
            .any(|c| c.is_ascii_alphanumeric() && !c.is_ascii_alphabetic())
}

const REDACTED: &str = "[redacted]";

/// One word of free text, redacted: a URL keeps scheme, host and path (no userinfo,
/// query or fragment); a `key=value` or `key:value` whose key names a secret keeps the
/// key; a token-shaped run or a JWT-shaped one (three dot-joined runs of 8+) is gone.
fn redact_word(w: &str) -> String {
    if let Some(i) = w.find("://") {
        let rest = &w[i + 3..];
        let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let host = rest[..auth_end]
            .rsplit_once('@')
            .map_or(&rest[..auth_end], |(_, h)| h);
        let path = rest[auth_end..].split(['?', '#']).next().unwrap_or("");
        return format!("{}://{host}{path}", &w[..i]);
    }
    if let Some((k, v)) = w.split_once(['=', ':']) {
        if names_secret(k) && !v.is_empty() {
            return format!("{k}={REDACTED}");
        }
    }
    if w.split(['=', ':']).any(token_shaped) || w.split('.').filter(|p| p.len() >= 8).count() >= 3 {
        return REDACTED.into();
    }
    w.to_string()
}

/// Free text (an error) with secret-looking parts redacted, then cleaned and capped at
/// `max` characters: each word as `redact_word` does, and the word after one that names
/// a secret (`token ghp_...`, `password: x`, `Bearer x`).
pub fn redact_text(s: &str, max: usize) -> String {
    let flat: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(|c| !is_hidden_char(*c))
        .collect();
    let mut out: Vec<String> = Vec::new();
    let mut value_next = false;
    for w in flat.split_whitespace() {
        out.push(if value_next {
            REDACTED.into()
        } else {
            redact_word(w)
        });
        value_next = !value_next && !w.contains('=') && names_secret(w.trim_end_matches(':'));
    }
    clean_text(&out.join(" "), max)
}

/// A workspace-relative path, or `None` for one that is absolute, home-relative or
/// leaves the project (`..` past its root), or holds a hidden character. Separators
/// become `/`, `.` parts go.
pub fn workspace_relative(path: &str) -> Option<String> {
    let p = path.trim().replace('\\', "/");
    if p.is_empty()
        || p.starts_with('/')
        || p.starts_with('~')
        || p.chars().nth(1) == Some(':')
        || p.len() > MAX_PATH
        || p.chars().any(is_hidden_char)
    {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(if parts.is_empty() {
        ".".into()
    } else {
        parts.join("/")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_text_hides_secret_shapes_and_bounds() {
        let gh = format!("gh{}_{}", "p", "aBcD1234".repeat(5));
        let jwt = ["eyJhbGciOi", "eyJzdWIiOi", "c2lnbmF0dXJl"].join("JIUzI1NiJ9.");
        let cases = [
            (format!("401: bad credentials for token {gh}"), gh.clone()),
            (format!("Authorization: Bearer {jwt}"), jwt.clone()),
            (
                format!("auth failed (password: {})", "hunter2"),
                "hunter2".into(),
            ),
            (
                format!("fetch https://bob:{}@db.example/x?q=1", "pw9secret"),
                "pw9secret".into(),
            ),
            (format!("GET /x?token={}", "abc123"), "abc123".into()),
            (
                format!("api_key={} rejected", "plainpass"),
                "plainpass".into(),
            ),
            (format!("value {gh}{gh}"), gh.clone()),
        ];
        for (input, secret) in cases {
            let out = redact_text(&input, 200);
            assert!(!out.contains(&secret), "{input} -> {out}");
        }
        // Ordinary errors stay readable.
        assert_eq!(
            redact_text("exit 2: src/main.c:4: error: expected ';'", 200),
            "exit 2: src/main.c:4: error: expected ';'"
        );
        assert_eq!(
            redact_text("read failed at 0x7ffff7a2d000", 200),
            "read failed at 0x7ffff7a2d000"
        );
        let long = redact_text(&format!("a\nb\u{1b}[31m{}", "x ".repeat(500)), 50);
        assert!(
            long.chars().count() <= 53 && !long.contains(['\n', '\u{1b}']),
            "{long}"
        );
    }
}
