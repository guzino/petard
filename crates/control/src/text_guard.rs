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
/// `db_pass`). Longer ones also count inside a word (`aws_secret_access_key`,
/// `DB_PASSPHRASE`, `PGPASSWORD`).
const SECRET_WORDS: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "passphrase",
    "passcode",
    "pass",
    "pwd",
    "key",
    "apikey",
    "privatekey",
    "private_key",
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

/// A character that reads as an ASCII letter or sign, as that one: full-width ASCII
/// (`\u{FF50}` is `p`) and the Cyrillic and Greek letters that look Latin
/// (`t\u{043E}ken`). For matching only; text is shown as it came.
fn fold_confusable(c: char) -> char {
    match c {
        '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
        '\u{0430}' | '\u{0410}' | '\u{03B1}' | '\u{0391}' => 'a',
        '\u{0412}' | '\u{0392}' => 'b',
        '\u{0441}' | '\u{0421}' | '\u{03F2}' => 'c',
        '\u{0435}' | '\u{0415}' | '\u{0451}' | '\u{0395}' => 'e',
        '\u{043D}' | '\u{041D}' | '\u{0397}' => 'h',
        '\u{0456}' | '\u{0406}' | '\u{0399}' | '\u{03B9}' => 'i',
        '\u{0458}' | '\u{0408}' => 'j',
        '\u{043A}' | '\u{041A}' | '\u{039A}' | '\u{03BA}' => 'k',
        '\u{043C}' | '\u{041C}' | '\u{039C}' => 'm',
        '\u{039D}' => 'n',
        '\u{043E}' | '\u{041E}' | '\u{03BF}' | '\u{039F}' => 'o',
        '\u{0440}' | '\u{0420}' | '\u{03C1}' | '\u{03A1}' => 'p',
        '\u{0455}' | '\u{0405}' => 's',
        '\u{0442}' | '\u{0422}' | '\u{03A4}' | '\u{03C4}' => 't',
        '\u{0443}' | '\u{0423}' | '\u{03A5}' => 'y',
        '\u{0445}' | '\u{0425}' | '\u{03A7}' | '\u{03C7}' => 'x',
        _ => c,
    }
}

/// `word` without its leading and trailing signs, confusables folded, lower case.
fn key_form(word: &str) -> String {
    word.chars()
        .map(fold_confusable)
        .collect::<String>()
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_ascii_lowercase()
}

/// Does `word` (a key, or a word of text) name a secret?
pub fn names_secret(word: &str) -> bool {
    let w = key_form(word);
    let last = w.rsplit(['-', '_', '.']).next().unwrap_or("");
    SECRET_WORDS.contains(&last) || SECRET_WORDS.iter().any(|h| h.len() >= 5 && w.contains(h))
}

/// `names_secret`, by the last part only: a word that is a key, not one that only
/// holds a secret word (`mytoken123` could be the value).
fn is_secret_key(word: &str) -> bool {
    let w = key_form(word);
    SECRET_WORDS.contains(&w.rsplit(['-', '_', '.']).next().unwrap_or(""))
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

/// Characters that end a word of free text besides whitespace: brackets, quotes and the
/// separators of JSON, Python dicts, queries and argument lists.
const WORD_ENDS: &str = "{}[]()'\"`,&?;<>";

/// A URL with scheme, host and path only: no userinfo, query or fragment.
fn redact_url(u: &str) -> String {
    let Some(i) = u.find("://") else {
        return u.to_string();
    };
    let rest = &u[i + 3..];
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let host = rest[..auth_end]
        .rsplit_once('@')
        .map_or(&rest[..auth_end], |(_, h)| h);
    let path = rest[auth_end..].split(['?', '#']).next().unwrap_or("");
    format!("{}://{host}{path}", &u[..i])
}

/// Characters that end a URL besides whitespace (not `?` and `&`: its query goes whole).
const URL_ENDS: &str = "{}[]()'\"`,;<>";

/// `s` with each URL (`scheme://...` up to whitespace or a quote or bracket) as
/// `redact_url` leaves it.
fn redact_urls(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("://") {
        let start = rest[..i]
            .char_indices()
            .rev()
            .take_while(|(_, c)| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
            .last()
            .map_or(i, |(j, _)| j);
        let end = rest[i + 3..]
            .find(|c: char| c.is_whitespace() || URL_ENDS.contains(c))
            .map_or(rest.len(), |j| i + 3 + j);
        out.push_str(&rest[..start]);
        out.push_str(&redact_url(&rest[start..end]));
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// `s` with `%XX` escapes decoded (a copy to check, never shown).
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A word that only joins a key to its value: `=`, `:`, `=>`, `:=`, `->`.
fn is_separator(w: &str) -> bool {
    w.chars().all(|c| matches!(c, '=' | ':' | '>' | '-'))
}

/// An HTTP authorization scheme: the word after it is the credential, whatever its
/// length (`Bearer abc`, `Basic dXNl...`).
fn is_auth_scheme(w: &str) -> bool {
    key_form(w) == "bearer" || w == "Basic"
}

/// One word of free text, redacted. `value_next`: the word before named a secret, so
/// this one is its value (separators, an auth scheme and `is` between them pass).
/// A `key=value` or `key:value` (also `a=key=value`, also percent-encoded) whose key
/// names a secret keeps the key; a token-shaped run or a JWT-shaped one (three
/// dot-joined runs of 8+) is gone.
fn redact_word(w: &str, value_next: &mut bool) -> String {
    if is_separator(w) {
        return w.to_string();
    }
    let d = percent_decode(w);
    let parts: Vec<&str> = d.split(['=', ':']).collect();
    if let Some(i) = parts.iter().position(|p| names_secret(p)) {
        if parts[i + 1..].iter().any(|p| !p.is_empty()) {
            *value_next = false;
            return format!("{}={REDACTED}", parts[..=i].join("="));
        }
    }
    if *value_next {
        // `redacted`: a value an earlier pass took (the host's, on an auth scheme too),
        // so the credential may still follow.
        if is_auth_scheme(w) || matches!(key_form(w).as_str(), "is" | "was" | "redacted") {
            return w.to_string();
        }
        // A key right after a key (`"api key","key":"x"`): its value is next.
        *value_next = is_secret_key(&d);
        return REDACTED.into();
    }
    let last = parts.iter().rev().find(|p| !p.is_empty());
    if last.is_some_and(|p| names_secret(p)) || is_auth_scheme(w) {
        *value_next = true;
        return w.to_string();
    }
    if d.split(['=', ':']).any(token_shaped) || d.split('.').filter(|p| p.len() >= 8).count() >= 3 {
        return REDACTED.into();
    }
    w.to_string()
}

/// Free text (an error, a summary) with secret-looking parts redacted, then cleaned and
/// capped at `max` characters. URLs lose userinfo, query and fragment; the rest is cut
/// into words at whitespace, brackets, quotes and `,&?;`, each as `redact_word` does, so
/// JSON (`{"password": "x"}`), Python dicts, queries (`?a=1&token=x`), spaced separators
/// (`password = x`), `Bearer x` and `password is x` lose their values.
pub fn redact_text(s: &str, max: usize) -> String {
    let flat: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(|c| !is_hidden_char(*c))
        .collect();
    let flat = redact_urls(&flat);
    let mut out = String::with_capacity(flat.len());
    let mut word = String::new();
    let mut value_next = false;
    for c in flat.chars() {
        if c.is_whitespace() || WORD_ENDS.contains(c) {
            if word == "redacted" && (out.ends_with("=[") || out.ends_with(":[")) {
                // `KEY=[redacted]` from an earlier pass: that was the value.
                out.push_str(&word);
                value_next = false;
                word.clear();
            } else if !word.is_empty() {
                out.push_str(&redact_word(&word, &mut value_next));
                word.clear();
            }
            out.push(c);
        } else {
            word.push(c);
        }
    }
    if !word.is_empty() {
        out.push_str(&redact_word(&word, &mut value_next));
    }
    clean_text(&out, max)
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
        // Readable around what goes.
        assert_eq!(
            redact_text("Authorization: Bearer abc", 200),
            "Authorization: Bearer [redacted]"
        );
        assert_eq!(
            redact_text(
                &format!("{{\"password\": \"{}\", \"user\": \"bob\"}}", "x1"),
                200
            ),
            "{\"password\": \"[redacted]\", \"user\": \"bob\"}"
        );
        assert_eq!(
            redact_text("{\"ok\": false, \"count\": 3, \"path\": \"src/a.rs\"}", 200),
            "{\"ok\": false, \"count\": 3, \"path\": \"src/a.rs\"}"
        );
        assert_eq!(
            redact_text(
                "GET https://h.example/a/b?q=1&r=2 failed: 404 (not found)",
                200
            ),
            "GET https://h.example/a/b failed: 404 (not found)"
        );
        let long = redact_text(&format!("a\nb\u{1b}[31m{}", "x ".repeat(500)), 50);
        assert!(
            long.chars().count() <= 53 && !long.contains(['\n', '\u{1b}']),
            "{long}"
        );
    }

    /// #855 re-test: common, non-adversarial shapes that kept their value. The secrets
    /// are built at run time, so the source holds no secret-shaped literal.
    #[test]
    fn redact_text_covers_json_dicts_queries_and_spacing() {
        let s = format!("hunter{}pw", 2);
        let long = format!("gh{}_{}", "p", "aBcD1234".repeat(5));
        let short_basic = ["dXNlcjpw", "YXNz"].concat();
        let short_bearer = format!("abc{}def456", 123);
        let cases: Vec<(String, String)> = vec![
            (format!("password = {s}"), s.clone()),
            (format!("{{\"password\": \"{s}\"}}"), s.clone()),
            (format!("\"password\" : \"{s}\""), s.clone()),
            (format!("access_token%3D{s}"), s.clone()),
            (format!("access_token%3d{s}"), s.clone()),
            (format!("GET /cb?code=x&access_token={s} failed"), s.clone()),
            (
                format!("Authorization: Basic {short_basic}"),
                short_basic.clone(),
            ),
            (
                format!("Authorization: Bearer {short_bearer}"),
                short_bearer.clone(),
            ),
            (format!("bearer {short_bearer}"), short_bearer.clone()),
            (format!("t\u{043e}ken={s}"), s.clone()),
            (
                format!("\u{FF50}\u{FF41}\u{FF53}\u{FF53}\u{FF57}\u{FF4F}\u{FF52}\u{FF44}={s}"),
                s.clone(),
            ),
            (format!("\u{0440}assword: {s}"), s.clone()),
            (format!("DB_PASSPHRASE={s}"), s.clone()),
            (format!("DB_PASS={s}"), s.clone()),
            (format!("pass={s}"), s.clone()),
            (format!("MYSQL_PWD={s} PGPASSWORD={s}"), s.clone()),
            (format!("CLIENT_SECRET={s} PRIVATE_KEY={s}"), s.clone()),
            (format!("Cookie: sid={s}"), s.clone()),
            (format!("session {s}"), s.clone()),
            (format!("credentials: {s}"), s.clone()),
            (format!("otp => {s}"), s.clone()),
            (format!("DATABASE_URL=postgres://u:{s}@h/db"), s.clone()),
            (format!("error:\npassword:\n{s}"), s.clone()),
            (format!("my password is {s}"), s.clone()),
            (format!("{}{long}", "x ".repeat(95)), long.clone()),
            (format!("{}{long}", "y".repeat(190)), long.clone()),
            (format!("--password {s}"), s.clone()),
            (format!("pass\u{200D}word: {s}"), s.clone()),
            (
                format!("traceback: env={{'API_KEY': '{s}', 'HOME': '/root'}}"),
                s.clone(),
            ),
            (
                format!("{{\"error\":{{\"message\":\"invalid api key\",\"key\":\"{s}\"}}}}"),
                s.clone(),
            ),
            (format!("secret\t{s}"), s.clone()),
            (format!("token={}", &long[..12]), long[..12].to_string()),
            (format!("filter=password={s}"), s.clone()),
            (format!("[\"--token\", \"{s}\"]"), s.clone()),
            (format!("(api_key={s})"), s.clone()),
        ];
        for (input, secret) in cases {
            let out = redact_text(&input, 200);
            assert!(!out.contains(&secret), "{input:?} -> {out:?}");
        }
        // The prefix and the shape stay.
        assert_eq!(
            redact_text(&format!("env={{'API_KEY': '{s}', 'HOME': '/root'}}"), 200),
            "env={'API_KEY': '[redacted]', 'HOME': '/root'}"
        );
        assert_eq!(
            redact_text(&format!("password = {s}"), 200),
            "password = [redacted]"
        );
        assert_eq!(
            redact_text(&format!("q=1&access_token={s}&r=2"), 200),
            "q=1&access_token=[redacted]&r=2"
        );
        // A value an earlier pass took is kept as it is, and what follows still goes.
        assert_eq!(
            redact_text(&format!("Authorization: [redacted] {s}"), 200),
            "Authorization: [redacted] [redacted]"
        );
        assert_eq!(
            redact_text("PGPASSWORD=[redacted] psql -h db", 200),
            "PGPASSWORD=[redacted] psql -h db"
        );
        assert_eq!(
            redact_text(
                &format!("url=https://api.example/v1?api_key={s}&q=1 x"),
                200
            ),
            "url=https://api.example/v1 x"
        );
    }
}
