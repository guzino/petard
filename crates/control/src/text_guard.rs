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

/// Words that name a secret wherever they are a part of a key (split at `-`, `_`, `.`),
/// or end one: `aws_secret_access_key`, `PGPASSWORD`, `clientsecret`. Alone in prose
/// (`password hunter2`) the next word is taken as their value.
const STRONG_SECRET_WORDS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "passcode",
    "secret",
    "credential",
    "credentials",
    "apikey",
    "privatekey",
    "authorization",
    "cookie",
];

/// Words that name a secret only as the last part of a key (`X-Api-Key`, `db_pass`,
/// `access_token`; `token` also ends one: `accessToken`), never inside an identifier
/// (`tokenizer`, `max_tokens`, `session_id_roundtrip`). Alone in prose (`unexpected
/// token`, `duplicate key value`) they take a value only with a separator after them
/// (`token: x`, `key = x`).
const WEAK_SECRET_WORDS: &[&str] = &[
    "token", "pass", "pwd", "key", "auth", "bearer", "session", "otp", "pin",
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

/// Does `word` name a strong secret word (`STRONG_SECRET_WORDS`) as a part or a part's end?
fn names_strong_secret(word: &str) -> bool {
    key_form(word)
        .split(['-', '_', '.'])
        .any(|p| STRONG_SECRET_WORDS.iter().any(|s| p.ends_with(s)))
}

/// Does `word` (a key, or a word of text) name a secret?
pub fn names_secret(word: &str) -> bool {
    let w = key_form(word);
    let last = w.rsplit(['-', '_', '.']).next().unwrap_or("");
    names_strong_secret(&w) || WEAK_SECRET_WORDS.contains(&last) || last.ends_with("token")
}

/// A word that is itself a key naming a secret, by its last part (`mytoken123` could
/// be the value).
fn is_secret_key(word: &str) -> bool {
    let w = key_form(word);
    let last = w.rsplit(['-', '_', '.']).next().unwrap_or("");
    WEAK_SECRET_WORDS.contains(&last) || STRONG_SECRET_WORDS.contains(&last)
}

/// A part of a `a:b` or `a=b` word that is a path or a file name, never a key:
/// `src/lexer/token.rs` in `src/lexer/token.rs:12:5`, `auth.example.com` in
/// `auth.example.com:443`. An extension that is itself a secret word (`db.pass`) keeps
/// it a key.
fn is_path_like(part: &str) -> bool {
    // Escapes around a key (`\"password\"`) are not part of it.
    let part = part.trim_matches(|c: char| !c.is_alphanumeric());
    if part.contains(['/', '\\']) {
        return true;
    }
    let Some((_, ext)) = part.rsplit_once('.') else {
        return false;
    };
    (1..=4).contains(&ext.len())
        && ext.chars().all(|c| c.is_ascii_alphanumeric())
        && !is_secret_key(ext)
}

/// A part of a `key=value` word that is a key naming a secret.
fn secret_key_part(part: &str) -> bool {
    !is_path_like(part) && names_secret(part)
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

/// A word that only joins a key to its value: `=`, `:`, `=>`, `:=`, `->`, also with the
/// backslashes of escaped JSON (`\"password\":\"x\"`).
fn is_separator(w: &str) -> bool {
    w.chars().all(|c| matches!(c, '=' | ':' | '>' | '-' | '\\'))
}

/// An HTTP authorization scheme: the word after it is the credential, whatever its
/// length (`Bearer abc`, `Basic dXNl...`). `Basic` in other cases (`basic`, `BASIC`) is
/// one only right after a key (`Authorization: basic x`): alone it is a word.
fn is_auth_scheme(w: &str) -> bool {
    key_form(w) == "bearer" || w == "Basic" || w == "BASIC"
}

/// An auth scheme after a key, in any case.
fn is_auth_scheme_after_key(w: &str) -> bool {
    matches!(
        key_form(w).as_str(),
        "bearer" | "basic" | "digest" | "negotiate" | "token"
    )
}

/// Where `redact_text` is between words.
#[derive(Default)]
struct WordState {
    /// The word before named a secret: this one is its value (separators, an auth
    /// scheme and `is` between them pass).
    value_next: bool,
    /// The word before was a weak secret word alone (`key`, `token`): a separator next
    /// makes the word after it a value (`key = x`, `"key": "x"`), and so does a
    /// `k=v` next (`pass word=x`); anything else does not (`duplicate key value`).
    weak_key: bool,
    /// Inside brackets that opened right after a key (`"secret": {"value": "x"}`): every
    /// word is the value, down to the matching close.
    depth: usize,
}

/// One word of free text, redacted. A `key=value` or `key:value` (also `a=key=value`,
/// also percent-encoded) whose key names a secret keeps the key; a token-shaped run or
/// a JWT-shaped one (three dot-joined runs of 8+) is gone.
fn redact_word(w: &str, st: &mut WordState) -> String {
    if st.depth > 0 {
        return if is_separator(w) {
            w.to_string()
        } else {
            REDACTED.into()
        };
    }
    if is_separator(w) {
        if std::mem::take(&mut st.weak_key) {
            st.value_next = true;
        }
        return w.to_string();
    }
    let weak_key = std::mem::take(&mut st.weak_key);
    let d = percent_decode(w);
    let parts: Vec<&str> = d.split(['=', ':']).collect();
    if weak_key && parts.len() > 1 && parts[1..].iter().any(|p| !p.is_empty()) {
        // `pass word=x`: the value after the weak word's key.
        return format!("{}={REDACTED}", parts[0]);
    }
    if let Some(i) = parts.iter().position(|p| secret_key_part(p)) {
        if parts[i + 1..].iter().any(|p| !p.is_empty()) {
            st.value_next = false;
            return format!("{}={REDACTED}", parts[..=i].join("="));
        }
    }
    if st.value_next {
        if is_auth_scheme_after_key(w) || matches!(key_form(w).as_str(), "is" | "was") {
            return w.to_string();
        }
        // A key right after a key (`"api key","key":"x"`): its value is next.
        st.value_next = is_secret_key(&d);
        return REDACTED.into();
    }
    let last = parts.iter().rev().find(|p| !p.is_empty());
    if last.is_some_and(|p| secret_key_part(p)) || is_auth_scheme(w) {
        // Glued to a separator (`token:`), a flag (`--token`), a strong word
        // (`password`) or an auth scheme: the next word is the value. A weak word alone
        // waits for a separator.
        let glued = parts.len() > 1 && parts.last().is_some_and(|p| p.is_empty());
        if glued
            || w.starts_with('-')
            || is_auth_scheme(w)
            || last.is_some_and(|p| names_strong_secret(p))
        {
            st.value_next = true;
        } else {
            st.weak_key = true;
        }
        return w.to_string();
    }
    if d.split(['=', ':']).any(token_shaped) || d.split('.').filter(|p| p.len() >= 8).count() >= 3 {
        return REDACTED.into();
    }
    w.to_string()
}

/// `s` cut to at most `n` characters, back to the last whitespace when cut, so a word
/// (a token) is never cut in two. `redact_text` and the host's redaction cut what they
/// are given to a few times what they show (#887).
pub fn cut_input(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        None => s,
        Some((end, _)) => {
            let head = &s[..end];
            head.rfind(char::is_whitespace).map_or(head, |i| &head[..i])
        }
    }
}

/// Free text (an error, a summary) with secret-looking parts redacted, then cleaned and
/// capped at `max` characters. URLs lose userinfo, query and fragment; the rest is cut
/// into words at whitespace, brackets, quotes and `,&?;`, each as `redact_word` does, so
/// JSON (`{"password": "x"}`), Python dicts, queries (`?a=1&token=x`), spaced separators
/// (`password = x`), `Bearer x` and `password is x` lose their values.
pub fn redact_text(s: &str, max: usize) -> String {
    // Only the first `max` characters show: redacting far past them is wasted (#887).
    let s = cut_input(s, max.saturating_mul(4).max(256));
    let flat: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(|c| !is_hidden_char(*c))
        .collect();
    let flat = redact_urls(&flat);
    let mut out = String::with_capacity(flat.len());
    let mut word = String::new();
    let mut st = WordState::default();
    for (i, c) in flat.char_indices() {
        if c.is_whitespace() || WORD_ENDS.contains(c) {
            if word == "redacted" && out.ends_with('[') && c == ']' {
                // `[redacted]` from an earlier pass: that was the value, so a second
                // pass changes nothing (#887).
                out.push_str(&word);
                if st.depth == 0 {
                    st = WordState::default();
                }
                word.clear();
            } else if !word.is_empty() {
                out.push_str(&redact_word(&word, &mut st));
                word.clear();
            }
            let placeholder = flat[i..].starts_with("[redacted]");
            match c {
                // A value in brackets right after a key: all of it, nested ones too.
                '{' | '[' | '(' if st.depth > 0 => st.depth += 1,
                '{' | '[' | '(' if st.value_next && !placeholder => {
                    st.value_next = false;
                    st.depth = 1;
                }
                // A closing bracket ends what a key before it named (`token '}' at`).
                // Not `>`: it is the arrow of `otp => x` as often as a bracket.
                '}' | ']' | ')' => {
                    if st.depth > 1 {
                        st.depth -= 1;
                    } else {
                        st = WordState::default();
                    }
                }
                _ => {}
            }
            out.push(c);
        } else {
            word.push(c);
        }
    }
    if !word.is_empty() {
        out.push_str(&redact_word(&word, &mut st));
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
            (format!("session: {s}"), s.clone()),
            (format!("session={s}"), s.clone()),
            (format!("token: {s}"), s.clone()),
            (format!("key = {s}"), s.clone()),
            (format!("--token {s}"), s.clone()),
            (format!("accessToken={s}"), s.clone()),
            (format!("db.pass={s}"), s.clone()),
            (format!("x-api-key:{s}"), s.clone()),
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

    /// #887: identifiers, paths and prose that only hold a secret word keep their text.
    #[test]
    fn redact_text_leaves_identifiers_paths_and_prose_alone() {
        for text in [
            "src/lexer/token.rs:12:5: error[E0308]: mismatched types",
            "panicked at crates/x/src/key.rs:41:9: called unwrap on None",
            "token.rs:12 expected one of",
            "connect auth.example.com:443 refused",
            "tokenizer::parse failed at col 4",
            "max_tokens=4096 exceeds the limit",
            "unexpected token '}' at line 3",
            "duplicate key value violates unique constraint",
            "key not found: foo",
            "3 tests pass, 0 fail",
            "test session_id_roundtrip ... FAILED",
            "tokens: 12 of 40 used",
            "the pin count is 3",
        ] {
            assert_eq!(redact_text(text, 200), text);
        }
    }

    /// #887: a second pass (control redacts what the host already did) changes nothing,
    /// and takes no word after a value an earlier pass took.
    #[test]
    fn redact_text_twice_is_redact_text_once() {
        let s = format!("hunter{}pw", 2);
        let gh = format!("gh{}_{}", "p", "aBcD1234".repeat(5));
        for input in [
            format!("auth failed: password {s} for user bob"),
            format!("Authorization: Bearer {s} then retry"),
            format!("{{\"password\": \"{s}\", \"user\": \"bob\"}}"),
            format!("{{\"secret\": {{\"value\": \"{s}\", \"n\": [1, 2]}}, \"ok\": true}}"),
            format!("request failed: \"{{\\\"password\\\":\\\"{s}\\\"}}\""),
            format!("Authorization: basic {s}"),
            format!("pass word={s}"),
            format!("env={{'API_KEY': '{s}', 'HOME': '/root'}}"),
            format!("token {gh} rejected by host"),
            format!("PGPASSWORD={s} psql -h db"),
            format!("GET /cb?code=x&access_token={s} failed"),
        ] {
            let once = redact_text(&input, 200);
            assert!(
                !once.contains(&s) && !once.contains(&gh),
                "{input} -> {once}"
            );
            assert_eq!(redact_text(&once, 200), once, "{input}");
        }
        assert_eq!(
            redact_text(&format!("auth failed: password {s} for user bob"), 200),
            "auth failed: password [redacted] for user bob"
        );
        assert_eq!(
            redact_text("password [redacted] for user bob", 200),
            "password [redacted] for user bob"
        );
        // A bracketed value goes whole; what follows its close stays.
        assert_eq!(
            redact_text(
                &format!("{{\"secret\": {{\"value\": \"{s}\"}}, \"ok\": true}}"),
                200
            ),
            "{\"secret\": {\"[redacted]\": \"[redacted]\"}, \"ok\": true}"
        );
    }

    /// #887: the input is cut before redaction to a few times what shows, at a word
    /// boundary, so a long input costs no more than a short one and no token is halved.
    #[test]
    fn redact_text_cuts_long_input_first() {
        let gh = format!("gh{}_{}", "p", "aBcD1234".repeat(5));
        assert_eq!(cut_input("abc def", 100), "abc def");
        assert_eq!(cut_input("abc def ghi", 9), "abc def");
        assert_eq!(cut_input("abcdefghij", 4), "abcd");
        let big = format!("{} {gh} {}", "word ".repeat(1000), "x".repeat(4_000_000));
        let head = cut_input(&big, 800);
        assert!(
            head.chars().count() <= 800 && !head.ends_with(' '),
            "{}",
            head.len()
        );
        let out = redact_text(&big, 200);
        assert_eq!(out, redact_text(head, 200));
        assert!(out.chars().count() <= 203, "{out}");
        // Bounded work: a 7 MB input of secret-shaped words takes what 800 characters
        // do. Seconds without the cut in a debug build; the bound only catches that.
        let heavy = "password = hunter2 ".repeat(400_000);
        let t = std::time::Instant::now();
        let out = redact_text(&heavy, 200);
        let took = t.elapsed();
        assert!(took < std::time::Duration::from_secs(2), "{took:?}");
        assert!(!out.contains("hunter2"), "{out}");
        // A token right at the cut is whole or gone, never half shown.
        let at_cut = format!("{}{gh}", "w ".repeat(399));
        assert!(at_cut.chars().count() > 800);
        let out = redact_text(&at_cut, 200);
        assert!(!out.contains(&gh[..6]), "{out}");
    }
}
