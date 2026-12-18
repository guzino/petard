// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Text that reaches op events from agents or external servers (#855): hidden
//! characters stripped, secret shapes redacted, lengths bounded, paths kept inside the
//! project. No dependencies: petard-control and petard-host both use this module from
//! petard-common, so both sides redact the same way.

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
/// (`tokenizer`, `max_tokens`, `session_id_roundtrip`). The last part of a compound key
/// (`api_token`, `X-Auth-Token`, `GITHUB_TOKEN`, `accessToken`) or one in quotes
/// (`"token"`) is a key like a strong word. A bare word in prose takes the next word as
/// its value whatever it is (`otp code 482913`, also `duplicate key value`), past a
/// separator (`token: x`) and `is`; only quotes with no word in them end it
/// (`unexpected token '}'`) (#887).
const WEAK_SECRET_WORDS: &[&str] = &[
    "token",
    "pass",
    "pwd",
    "key",
    "auth",
    "bearer",
    "session",
    "sessionid",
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

/// A key naming a secret whose value is the next word whatever it is: a strong word, or
/// a weak one ending a compound (`api_token`, `X-Auth-Token`, `GITHUB_TOKEN`,
/// `accessToken`). A bare weak word (`token`, `Key`, `TOKEN`) is not (#887).
fn names_secret_firmly(part: &str) -> bool {
    if names_strong_secret(part) {
        return true;
    }
    if !names_secret(part) {
        return false;
    }
    let t: String = part
        .chars()
        .map(fold_confusable)
        .collect::<String>()
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_string();
    let joined = t.contains(['-', '_', '.']);
    let camel = t
        .chars()
        .zip(t.chars().skip(1))
        .any(|(a, b)| a.is_lowercase() && b.is_uppercase());
    joined || camel
}

/// A path-like part (`secrets/db-password`, `/etc/secret`, `secret.txt`) with a secret
/// word in a component or a file's stem: still a key (#887).
fn path_names_secret(part: &str) -> bool {
    part.split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .any(|seg| {
            let stem = seg.rsplit_once('.').map_or(seg, |(s, _)| s);
            names_secret(seg) || names_secret(stem)
        })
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

/// A part of a `key=value` word that is a key naming a secret. A path or file name is
/// one only with a secret word in it (#887).
fn secret_key_part(part: &str) -> bool {
    if is_path_like(part) {
        path_names_secret(part)
    } else {
        names_secret(part)
    }
}

/// A source location's numbers after a path (`token.rs:12:5`): no value.
fn is_location_tail(parts: &[&str]) -> bool {
    parts
        .iter()
        .all(|p| p.is_empty() || p.bytes().all(|b| b.is_ascii_digit()))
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
    /// That key was glued to `=` (`PGPASSWORD=`): a one-word value, so a placeholder
    /// there (`PGPASSWORD=[redacted]`) ends it.
    eq_slot: bool,
    /// The word before was a bare weak secret word (`key`, `token`) or a value an earlier
    /// pass took (`[redacted]`): the next word is the value, whatever it is; a separator
    /// next makes the word after it the value (`key = x`), and so does a `k=v` next
    /// (`pass word=x`).
    weak_key: bool,
    /// After a bare weak word, how many more plain words (letters only) the value may
    /// run on to (`otp code 482913`, `key not found x`): a word of letters may be prose
    /// before the value, so the one after it goes too, up to three words in all.
    soft_words: u8,
    /// The quote that opened a value right after a bare weak word (`token 'x'`): its
    /// close with no word in between (`token '}' at`) ends the slot.
    slot_quote: Option<char>,
    /// Inside brackets that opened right after a key (`"secret": {"value": "x"}`): every
    /// word is the value, down to the matching close.
    depth: usize,
}

/// After a value word went: a word of plain letters after a weak key may be prose
/// before the value, so the slot stays open for the next word while `soft_words` lasts.
fn run_on(st: &mut WordState, d: &str) {
    if !st.value_next && st.soft_words > 0 && d.chars().all(|c| c.is_ascii_alphabetic()) {
        st.soft_words -= 1;
        st.weak_key = true;
    } else {
        st.soft_words = 0;
    }
}

/// One word of free text, redacted. A `key=value` or `key:value` (also `a=key=value`,
/// also percent-encoded) whose key names a secret keeps the key; a token-shaped run or
/// a JWT-shaped one (three dot-joined runs of 8+) is gone. `quoted`: the word stands in
/// quotes (`"token"`), where a weak word is a key.
fn redact_word(w: &str, st: &mut WordState, quoted: bool) -> String {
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
        let rest = &parts[i + 1..];
        // `secret_scanner.rs:10:3` is a place, not a key and its value.
        let location = is_path_like(parts[i]) && is_location_tail(rest);
        if !location && rest.iter().any(|p| !p.is_empty()) {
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
        st.eq_slot = false;
        run_on(st, &d);
        return REDACTED.into();
    }
    let glued = parts.len() > 1 && parts.last().is_some_and(|p| p.is_empty());
    if weak_key {
        if matches!(key_form(w).as_str(), "is" | "was") {
            st.weak_key = true;
            return w.to_string();
        }
        if is_auth_scheme_after_key(w) || glued {
            // `auth token x`, `pass word= x`: a key, its value next.
            st.value_next = true;
            st.eq_slot = glued && d.ends_with('=');
            return w.to_string();
        }
        // Whatever it is: `otp code 482913` is no prose to keep (#887 re-test).
        st.value_next = is_secret_key(&d);
        run_on(st, &d);
        return REDACTED.into();
    }
    let last = parts.iter().rev().find(|p| !p.is_empty());
    if last.is_some_and(|p| secret_key_part(p)) || is_auth_scheme(w) {
        // Glued to a separator (`token:`), a flag (`--token`), a strong word
        // (`password`), a compound or quoted weak one (`api_token`, `"token"`) or an
        // auth scheme: the next word is the value. A bare weak word or a path takes it
        // too, and up to two more after a word of letters (`soft_words`).
        let path = last.is_some_and(|p| is_path_like(p));
        if !path
            && (glued
                || w.starts_with('-')
                || is_auth_scheme(w)
                || quoted
                || last.is_some_and(|p| names_secret_firmly(p)))
        {
            st.value_next = true;
            st.eq_slot = glued && d.ends_with('=');
            // A weak key's value may follow prose (`key: the x`); a strong one's is next.
            st.soft_words = if last.is_some_and(|p| names_strong_secret(p)) || is_auth_scheme(w) {
                0
            } else {
                2
            };
        } else {
            st.weak_key = true;
            st.soft_words = 2;
        }
        return w.to_string();
    }
    if d.split(['=', ':']).any(token_shaped) || jwt_shaped(&d) {
        return REDACTED.into();
    }
    w.to_string()
}

/// Three dot-joined runs of 8+ base64url characters (a JWT) inside `w`, at the start or
/// after a character outside base64url (`x/eyJ...`). A path's dots (`go-cmp@v0.6.0`,
/// `github.com/a/b`) are not one: its runs hold `/` or `@` (#887).
fn jwt_shaped(w: &str) -> bool {
    w.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
        .any(|run| run.split('.').filter(|p| p.len() >= 8).count() >= 3)
}

/// `s` cut to at most `n` characters, back to the last whitespace or word end (a
/// bracket, quote or `,&?;<>`) when cut, so a word (a token) is never cut in two, in
/// prose or minified JSON. `redact_text` and the host's redaction cut what they are
/// given to a few times what they show (#887).
pub fn cut_input(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        None => s,
        Some((end, _)) => {
            let head = &s[..end];
            head.rfind(|c: char| c.is_whitespace() || WORD_ENDS.contains(c))
                .map_or(head, |i| &head[..i])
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
    // The character before the current word, and before the current one.
    let mut word_open: Option<char> = None;
    let mut prev: Option<char> = None;
    for (i, c) in flat.char_indices() {
        if c.is_whitespace() || WORD_ENDS.contains(c) {
            let had_word = !word.is_empty();
            if word == "redacted" && out.ends_with('[') && c == ']' {
                // `[redacted]` from an earlier pass: that was the value. A second pass
                // changes nothing, but the slot stays open past it for a word that is no
                // prose (`password [redacted] hunter2`), unless the key was `k=` (#887).
                out.push_str(&word);
                if st.depth == 0 && std::mem::take(&mut st.value_next) {
                    st.weak_key = !std::mem::take(&mut st.eq_slot);
                    st.soft_words = 0;
                }
                word.clear();
            } else if had_word {
                let quoted = matches!(c, '"' | '\'' | '`') && word_open == Some(c);
                out.push_str(&redact_word(&word, &mut st, quoted));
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
                // A closing bracket ends a bracketed value. Outside one it ends nothing:
                // `password ) x` still has its value next.
                '}' | ']' | ')' if st.depth > 0 => {
                    st.depth -= 1;
                    if st.depth == 0 {
                        st = WordState::default();
                    }
                }
                '"' | '\'' | '`' if st.depth == 0 => {
                    let opening = !had_word
                        && prev.is_none_or(|p| p.is_whitespace() || "=:,;([{<".contains(p));
                    if opening && st.weak_key {
                        // `token 'x'`: the quoted word is the value.
                        st.weak_key = false;
                        st.value_next = true;
                        st.slot_quote = Some(c);
                    } else if !opening && st.slot_quote == Some(c) {
                        // `token '}' at`: an empty value, nothing taken.
                        st.slot_quote = None;
                        st.value_next = false;
                    } else if !opening {
                        // `'Bearer [redacted]' https://x`: the quoted value is closed.
                        st.weak_key = false;
                    }
                }
                _ => {}
            }
            out.push(c);
            word_open = Some(c);
        } else {
            word.push(c);
        }
        prev = Some(c);
    }
    if !word.is_empty() {
        out.push_str(&redact_word(&word, &mut st, false));
    }
    clean_text(&out, max)
}

/// The longest plain prefix an error form shows, and its most words: enough for
/// `connection refused` or `Service Unavailable`, too few to carry a sentence with a
/// password in it (#887).
const MAX_ERROR_PREFIX: usize = 40;
const MAX_ERROR_WORDS: usize = 3;
/// How far into an error its codes and location are looked for.
const ERROR_SCAN: usize = 1024;
/// The longest location an error form shows.
const MAX_LOCATION: usize = 120;

/// Signal names an error form shows.
const SIGNALS: &[&str] = &[
    "SIGABRT", "SIGALRM", "SIGBUS", "SIGFPE", "SIGHUP", "SIGILL", "SIGINT", "SIGKILL", "SIGPIPE",
    "SIGQUIT", "SIGSEGV", "SIGSYS", "SIGTERM", "SIGTRAP", "SIGUSR1", "SIGUSR2", "SIGXCPU",
    "SIGXFSZ",
];

/// Words that drop an error form's prefix besides those naming a secret: an auth scheme
/// and short or non-English names for a password, after which a server puts the
/// credential.
pub fn prefix_word_unsafe(word: &str) -> bool {
    names_secret(word)
        || matches!(
            word.to_ascii_lowercase().as_str(),
            "basic" | "bearer" | "digest" | "pw" | "passwort" | "kennwort" | "contrasena" | "mdp"
        )
}

/// The first words of `rest` up to the first character outside `[A-Za-z ]`, whole words
/// only, at most 3 and 40 characters, none naming a secret or an auth scheme; `None`
/// when unsure.
fn plain_prefix(rest: &str) -> Option<String> {
    // Bounded: a megabyte of letters costs what a prefix does (#887).
    let plain: String = rest
        .chars()
        .take(4 * MAX_ERROR_PREFIX)
        .take_while(|c| c.is_ascii_alphabetic() || *c == ' ')
        .collect();
    // Whole words only: a word the cut ran into (`apikey2`) or a part of a name
    // (`src` of `src/lib.rs`, `main` of `main.c`) is dropped.
    let next = rest[plain.len()..].chars().next();
    let mut words: Vec<&str> = plain.split(' ').filter(|w| !w.is_empty()).collect();
    if !plain.ends_with(' ')
        && next.is_some_and(|c| !c.is_whitespace() && !":,;!?)]}'\"".contains(c))
    {
        words.pop();
    }
    words.truncate(MAX_ERROR_WORDS);
    let mut prefix = String::new();
    for w in words {
        if prefix.len() + w.len() + 1 > MAX_ERROR_PREFIX {
            break;
        }
        if !prefix.is_empty() {
            prefix.push(' ');
        }
        prefix.push_str(w);
    }
    (!prefix.is_empty() && !prefix.split(' ').any(prefix_word_unsafe)).then_some(prefix)
}

/// A leading HTTP-like status code (`^\d{3}\b`) and the text after it.
fn status_code(error: &str) -> (Option<&str>, &str) {
    let t = error.trim_start();
    let code = t.get(..3).filter(|c| {
        c.bytes().all(|b| b.is_ascii_digit())
            && t[3..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric() && c != '_')
    });
    match code {
        Some(c) => (Some(c), t[3..].trim_start_matches([':', ' ', '-'])),
        None => (None, t),
    }
}

/// A code an error form shows: `E` and four digits (`E0308`), `exit N` (N up to three
/// digits) or a signal name.
fn is_error_code(item: &str) -> bool {
    let b = item.as_bytes();
    (b.len() == 5 && b[0] == b'E' && b[1..].iter().all(u8::is_ascii_digit))
        || item
            .strip_prefix("exit ")
            .is_some_and(|n| (1..=3).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
        || SIGNALS.contains(&item)
}

/// The codes in an error's first characters: `E0308` (in `error[E0308]`), `exit 2`
/// (also `exit code 2`, `exit status: 2`), `SIGSEGV`; each once, at most three.
fn error_codes(error: &str) -> Vec<String> {
    let head: String = error.chars().take(ERROR_SCAN).collect();
    let words: Vec<&str> = head
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let mut codes: Vec<String> = Vec::new();
    for (i, w) in words.iter().enumerate() {
        let code = if w.eq_ignore_ascii_case("exit") {
            words[i + 1..]
                .iter()
                .take(2)
                .find(|n| n.bytes().all(|b| b.is_ascii_digit()))
                .filter(|_| {
                    words.get(i + 1).is_some_and(|n| {
                        n.bytes().all(|b| b.is_ascii_digit())
                            || matches!(n.to_ascii_lowercase().as_str(), "code" | "status")
                    })
                })
                .map(|n| format!("exit {n}"))
        } else {
            Some(w.to_string())
        };
        if let Some(c) = code.filter(|c| is_error_code(c)) {
            if !codes.contains(&c) {
                codes.push(c);
            }
        }
        if codes.len() == 3 {
            break;
        }
    }
    codes
}

/// `path:line` or `path:line:col` with a workspace-relative path of plain characters
/// that redaction leaves as it is.
fn is_location(loc: &str) -> bool {
    let mut parts = loc.split(':');
    let path = parts.next().unwrap_or("");
    let nums: Vec<&str> = parts.collect();
    // The path with module versions and version directories taken out, for the token
    // tests below (#887).
    let Some(plain) = plain_module_path(path) else {
        return false;
    };
    loc.len() <= MAX_LOCATION
        && (1..=2).contains(&nums.len())
        && nums
            .iter()
            .all(|n| (1..=7).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
        && path.contains(['.', '/'])
        && plain
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'-' | b'@'))
        && !plain.split(['/', '.', '@']).any(token_part)
        // A token split across directories (`aws/AKIAIOSFO/DNN7EXAMPLE.rs`).
        && !split_token_in_path(&plain)
        // A directory named for a secret (`password/x.rs`, `pin/482913.rs`): its file
        // names may be values.
        && !secret_file(path)
        && workspace_relative(path).as_deref() == Some(path)
        && redact_text(path, MAX_LOCATION) == path
}

/// `path` with what package managers add to names taken out (#887): a module version
/// after `@` (`go-cmp@v0.6.0`, `docker@v24.0.7+incompatible`, a Go pseudo-version, npm's
/// `react-dom@18.2.0`), a directory that is only a version (`MSVC/14.38.33130`), pnpm's
/// `@scope+name@1.2.3` as `@scope/name`, and in Go's module cache (`pkg/mod/`) the `!`
/// that marks a capital (`!azure` for `Azure`). `None` when an `@` is anything else: an
/// npm scope that is no identifier (`@hunter2pw`) or a value after a name
/// (`admin@hunter2pw`, `bob@v1-hunter2pw`) may be a password.
fn plain_module_path(path: &str) -> Option<String> {
    let comps: Vec<&str> = path.split('/').collect();
    let mut out: Vec<String> = Vec::new();
    for (i, c) in comps.iter().enumerate() {
        let go_mod_cache = comps[..i].windows(2).any(|w| w == ["pkg", "mod"]);
        let c = if go_mod_cache && c.contains('!') {
            go_capitals(c)?
        } else {
            c.to_string()
        };
        if version_dir(&c) {
            continue;
        }
        match c.matches('@').count() {
            0 => out.push(c),
            1 if c.starts_with('@') => {
                if !npm_scope(&c[1..]) {
                    return None;
                }
                out.push(c);
            }
            // pnpm's store: `@babel+core@7.24.0`.
            2 if c.starts_with('@') => {
                let (scoped, v) = c[1..].split_once('@')?;
                let (scope, name) = scoped.split_once('+')?;
                if !npm_scope(scope) || name.is_empty() || !module_version(v) {
                    return None;
                }
                out.push(format!("@{scope}"));
                out.push(name.to_string());
            }
            1 => {
                let (name, v) = c.split_once('@')?;
                if name.is_empty() || !module_version(v) {
                    return None;
                }
                out.push(name.to_string());
            }
            _ => return None,
        }
    }
    Some(out.join("/"))
}

/// A Go module cache name with `!` and a lower-case letter for each capital
/// (`!azure` for `Azure`); `None` for any other `!`.
fn go_capitals(c: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = c.chars();
    while let Some(ch) = chars.next() {
        if ch == '!' {
            out.push(
                chars
                    .next()
                    .filter(char::is_ascii_lowercase)?
                    .to_ascii_uppercase(),
            );
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

/// A directory that is only a dotted version (#887): 2-4 numbers of at most five
/// numerals, as versions are (`14.38.33130`, `10.0.22621.0`, `3.28.1`, `2023.2.1`,
/// `8.0.100`): the first of at most four, at most one of three or more, and at most ten
/// numerals in all; or a build number with two long numbers in the shape its maker
/// gives it, without a leading `0` (`120.0.6099.109` of Chromium and Edge,
/// `17.8.34330.188` of Visual Studio, `233.13135.103` of JetBrains, `22631.2861` of
/// Windows). Other numbers (`482913.551902`, `18.90195.1.341`) may be a code.
fn version_dir(c: &str) -> bool {
    let n: Vec<&str> = c.split('.').collect();
    if !(2..=4).contains(&n.len())
        || !n
            .iter()
            .all(|p| (1..=5).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    let len: Vec<usize> = n.iter().map(|p| p.len()).collect();
    let short = len[0] <= 4
        && len.iter().filter(|&&l| l > 2).count() <= 1
        && len.iter().sum::<usize>() <= 10;
    let no_leading_zero = n.iter().all(|p| p.len() == 1 || !p.starts_with('0'));
    let build = no_leading_zero
        && ((n[1] == "0" && matches!(len[..], [2 | 3, 1, 3..=5, 1..=3]))
            || matches!(
                len[..],
                [2, 1 | 2, 5, 1..=3] | [3, 4 | 5, 1..=3] | [5, 3 | 4]
            ));
    short || build
}

/// The `yyyymmddhhmmss` of a Go pseudo-version: a UTC time from Go's first year (2009)
/// to 2099 (#887). Any other 14 numerals may be a value.
fn go_commit_time(t: &str) -> bool {
    if t.len() != 14 || !t.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let n = |r: std::ops::Range<usize>| t[r].parse::<u32>().unwrap_or(u32::MAX);
    let (year, month, day) = (n(0..4), n(4..6), n(6..8));
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (2009..=2099).contains(&year)
        && (1..=days).contains(&day)
        && n(8..10) < 24
        && n(10..12) < 60
        && n(12..14) < 60
}

/// An npm scope (`babel`, `aws-sdk`, `esbuild`): lower-case letters and `-`, or with
/// numerals only if it reads as words ([`identifier_like`]); `hunter2pw` does not.
fn npm_scope(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_lowercase())
        && (s.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
            || (s
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && identifier_like(s, false)))
}

/// The most dot-separated ids a module version's pre-release has ([`module_version`]).
const PRE_RELEASE_IDS: usize = 4;

/// A module version after `@` (#887): `v` (Go) or nothing (npm), then three numbers
/// (`v0.6.0`, `18.2.0`); a pre-release of at most four numbers and short words
/// (`-rc.1`, `-beta.2`) ending, for a Go pseudo-version, in a commit's UTC time
/// ([`go_commit_time`]) and a 12-character hex commit (`v0.0.0-20240119083558-1b970713d09a`, `v1.2.4-0.20240101123456-...`);
/// and for Go only `+incompatible`. `v1-hunter2pw` is not.
fn module_version(v: &str) -> bool {
    let (go, v) = match v.strip_prefix('v') {
        Some(rest) => (true, rest),
        None => (false, v),
    };
    let (v, build) = match v.split_once('+') {
        Some((v, b)) => (v, Some(b)),
        None => (v, None),
    };
    if build.is_some_and(|b| !go || b != "incompatible") {
        return false;
    }
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let numeral =
        |p: &str, max: usize| (1..=max).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit());
    let core: Vec<&str> = core.split('.').collect();
    if core.len() != 3 || !core.iter().all(|p| numeral(p, 6)) {
        return false;
    }
    let Some(pre) = pre else {
        return true;
    };
    // A Go pseudo-version ends in `yyyymmddhhmmss-` and 12 hex characters.
    let (pre, commit) = match pre.rsplit_once('-') {
        Some((p, c)) if go => (p, Some(c)),
        _ => (pre, None),
    };
    let ids: Vec<&str> = pre.split('.').collect();
    // Real pre-releases have a few ids (`rc.1`, `alpha.1.next`, a pseudo-version's
    // `0.20240101123456`); more could spell out a value a piece at a time (#887).
    if ids.len() > PRE_RELEASE_IDS {
        return false;
    }
    let id_ok = |p: &&str| {
        numeral(p, 4) || ((1..=10).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_lowercase()))
    };
    match commit {
        None => ids.iter().all(id_ok),
        Some(c) => {
            let (time, rest) = ids.split_last().expect("split yields one part");
            go_commit_time(time)
                && rest.iter().all(id_ok)
                && c.len() == 12
                && c.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }
    }
}

/// A part of a location that is a token (`sk_live_` and 24 mixed characters), not words
/// joined by `-` or `_` that are letters or short (`liftoff-assembler-x64`,
/// `aws-sdk-go-v2`) (#887).
fn token_part(p: &str) -> bool {
    token_shaped(p)
        && !p
            .split(['-', '_'])
            .all(|w| w.len() <= 4 || w.chars().all(|c| c.is_ascii_alphabetic()) || build_hash(w))
}

/// A 16-character lower-case hex hash cargo puts after a name
/// (`index.crates.io-6f17d22bba15001f`, `egui-2a1b3c4d5e6f7a8b`, `ring-9f8e7d6c5b4a3f2e`).
fn build_hash(w: &str) -> bool {
    w.len() == 16
        && w.bytes().any(|b| b.is_ascii_digit())
        && w.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A file a location names under a directory named for a secret: any under a strong
/// one (`password/x.rs`, `secrets/`, `private_keys/`); under an API-key or weak one
/// (`api_keys/`, `tokens/`, `pin/`, `otp/`) one whose name may be a value: a run of
/// 4+ numerals or 6+ characters with a numeral (`482913.rs`, `hunter2pw.rs`), while
/// `api_key/mod.rs` and `token/mod.rs` are modules (#887).
fn secret_file(path: &str) -> bool {
    let Some((dirs, file)) = path.rsplit_once('/') else {
        return false;
    };
    let stem = file.split('.').next().unwrap_or("");
    let value_like = (stem.len() >= 4 && stem.bytes().all(|b| b.is_ascii_digit()))
        || (stem.len() >= 6 && stem.bytes().any(|b| b.is_ascii_digit()));
    dirs.split('/').any(|d| match secret_dir(d) {
        Some(true) => true,
        Some(false) => value_like,
        None => false,
    })
}

/// How well-known credentials begin (AWS key ids, GitHub, GitLab, Slack, Stripe, Google,
/// npm and PyPI tokens), as they are written.
const TOKEN_PREFIXES: &[&str] = &[
    "AKIA",
    "ASIA",
    "AGPA",
    "AIDA",
    "AROA",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxs-",
    "xapp-",
    "sk_live_",
    "rk_live_",
    "sk-",
    "AIza",
    "ya29",
    "npm_",
    "pypi-",
    "eyJ",
];

/// Whether adjacent parts of `path` (split at `/` and `.`) join into a token cut up by
/// the separators (#887): a known credential prefix and 12 more characters (with a
/// numeral, or upper case and numerals only after an upper-case prefix), or a run of
/// 20+ characters mixing upper case, lower case and 3+ numerals. Ordinary paths
/// (`kernel/drivers/net/e1000e/netdev.c`, `crates/control/src/debug/v2/mod.rs`) are
/// words and do neither.
fn split_token_in_path(path: &str) -> bool {
    let parts: Vec<&str> = path.split(['/', '.']).filter(|p| !p.is_empty()).collect();
    (0..parts.len()).any(|i| {
        let mut join = String::from(parts[i]);
        let mut words = identifier_like(parts[i], false);
        let mut lower_words = identifier_like(parts[i], true);
        parts[i + 1..].iter().any(|p| {
            join.push_str(p);
            words &= identifier_like(p, false);
            lower_words &= identifier_like(p, true);
            joined_token(&join, words, lower_words)
        })
    })
}

/// Two-letter words, abbreviations and file extensions a path or identifier is made of (`io`, `To` in
/// `DAGToDAG`, `Ws2_32`).
const SHORT_WORDS: &[&str] = &[
    "an", "as", "at", "be", "by", "cc", "cl", "db", "de", "do", "el", "em", "ex", "fs", "fx", "gc",
    "gl", "go", "hi", "hw", "id", "if", "in", "io", "ip", "ir", "is", "it", "js", "ll", "lo", "me",
    "mm", "my", "no", "of", "ok", "on", "op", "or", "os", "pb", "pi", "px", "py", "qt", "re", "rs",
    "rt", "rx", "so", "sw", "to", "ts", "tx", "ui", "un", "up", "vk", "vm", "we", "ws",
    // File extensions.
    "cs", "hh", "hs", "kt", "ld", "md", "mk", "ml", "pl", "pm", "rb", "sh", "sv", "vb", "vh",
];

/// Abbreviations of three or four letters without a vowel that paths use (`src`,
/// `pkg`, `drm`, `gfx`).
const ABBREVIATIONS: &[&str] = &[
    "cbc", "ccm", "crc", "ctr", "gcm", "gpg", "hsm", "pgp", "pkcs", "ssh", "tpm", "xts", "bpf",
    "bsd", "cfg", "cmd", "cmp", "cpp", "crt", "css", "ctl", "cxx", "dll", "dns", "drm", "dts",
    "fmt", "gfx", "grpc", "hpp", "html", "http", "hxx", "jpg", "kvm", "lld", "llvm", "lst", "mgr",
    "msg", "npm", "pkg", "png", "pnpm", "ptr", "pwd", "rpc", "rpm", "scss", "sdk", "sql", "src",
    "ssl", "std", "str", "svg", "tcp", "tls", "txt", "xml", "yml", "zsh",
];

/// Letter pairs common in the words of identifiers and English text (#887): those in
/// 8+ distinct words of this repository's sources and docs, and a few more English
/// ones (`ux` in `linux`, `ky`, `zy`). A random run of letters
/// soon has a pair outside them (`hj`, `yq`, `xb`).
const COMMON_BIGRAMS: &str = "\
aa ab ac ad ae af ag ah ai ak al am an ao ap ar as at au av aw ax ay az ba bb bc \
bd be bf bg bi bj bl bm bn bo bp br bs bt bu by ca cb cc cd ce cf cg ch ci ck cl \
cm co cp cr cs ct cu cv cy da db dc dd de df dg dh di dj dl dm dn do dp dq dr ds \
dt du dv dw dx dy ea eb ec ed ee ef eg eh ei ej ek el em en eo ep eq er es et eu \
ev ew ex ey ez fa fb fc fd fe ff fg fi fl fo fp fr fs ft fu fy ga gc gd ge gf gg \
gh gi gl gm gn go gp gr gs gt gu gy ha hb hd he hi hl hm hn ho hp hr hs ht hu hy \
ia ib ic id ie if ig ii ik il im in io ip ir is it iu iv ix iz ja je jo js ju ka \
kd ke ki kl kn ko kp kr ks kt ku ky la lb lc ld le lf lg li lk ll lm ln lo lp lr \
ls lt lu lv ly ma mb mc md me mi mk ml mm mn mo mp mr ms mt mu my na nb nc nd ne \
nf ng nh ni nj nk nl nm nn no np nr ns nt nu nv nw ny oa ob oc od oe of og oh oi \
oj ok ol om on oo op or os ot ou ov ow ox oy pa pc pd pe pf pg ph pi pk pl pm pn \
po pp pr ps pt pu pw py qu ra rb rc rd re rf rg rh ri rk rl rm rn ro rp rr rs rt \
ru rv rw ry sa sc sd se sf sg sh si sk sl sm sn so sp sq sr ss st su sv sw sy ta \
tb tc td te tf tg th ti tl tm tn to tp tr ts tt tu tw tx ty tz ua ub uc ud ue uf \
ug ui ul um un uo up ur us ut uu ux uy uz va ve vf vi vm vn vo vs wa wd we wh wi \
wk wl wn wo wr ws wt xa xb xc xd xe xf xi xo xp xs xt xx xy ya yb yc yd ye yg yi \
yl ym yn yo yp yr ys yt yz za ze zi zl zo zy zz";

/// Words of lower-case system paths that [`identifier_like`]'s other rules do not read
/// as words (#887), for lower-case joins only, each alone between `-`, `_` and `/`:
/// two-letter directories (`gpu/drm/i915/gt`, `crypto/fipsmodule/ec`, `torch/nn`) and
/// names without a vowel or with an odd pair (`dvb-usb-v2`, `ffmpeg`, `libavcodec`). A
/// short list: each word is one more a random token's piece may be.
const LOWER_PATH_WORDS: &[&str] = &["ec", "gt", "nn", "dvb", "usb", "ffmpeg", "libavcodec"];

/// Chip makers' letters in lower-case system paths (`wm8994`, `af9035`), read as a
/// word only in a part that is the letters and four numerals, alone or with one word
/// of lower-case letters beside it (`af9013_priv`, `gpio-wm8994`) (#887): `af466` or
/// `wm8994x` is no chip.
const CHIP_LETTERS: &[&str] = &["af", "wm"];

/// Whether `word` of `part` may be a chip: the whole part, or one of two words of
/// which the other is 3+ lower-case letters (`wm8994-regulator`, `gpio-wm8994`).
fn chip_beside_word(part: &str, word: &str) -> bool {
    let words: Vec<&str> = part.split(['-', '_']).collect();
    match words[..] {
        [w] => w == word,
        [a, b] => {
            let other = if a == word { b } else { a };
            (a == word || b == word)
                && other.len() >= 3
                && other.bytes().all(|b| b.is_ascii_lowercase())
        }
        _ => false,
    }
}

/// Whether a path part reads as an identifier made of words (#887): split at `-` and
/// `_`, then into camel-case segments (an upper-case run, an upper-case letter with
/// the lower-case run after it, a lower-case run, a numeral run), every segment is a
/// single letter, a numeral run of at most 4, an acronym of at most 5 capitals, a
/// two-letter word ([`SHORT_WORDS`]), or 3+ letters with a vowel or a known
/// abbreviation ([`ABBREVIATIONS`]); and a part of 8+ characters has a word of 3+
/// letters. `X86ISelLowering`, `AArch64ISelDAGToDAG`, `X509v3Ext`, `gfx_v11_0_3` and a
/// 16-numeral build hash (`0a1b2c3d4e5f6a7b`) are; a random token cut up
/// (`NQXCcl3Kp1`, `ABCD-1234-EFGH`) is not: some segment is a vowel-less run or an
/// odd pair.
///
/// `lower`: read for a join of parts in lower case only, as system paths are
/// (`drivers/gpu/drm/i915/gt/intel_gt.c`, `sound/soc/codecs/wm8994.c`): there a
/// 16-character hex build hash after a name (`index.crates.io-6f17d22bba15001f`,
/// `ring-9f8e7d6c5b4a3f2e`) and the words of [`LOWER_PATH_WORDS`] read as words too,
/// and a word with 3+ runs of numerals (`t7b1y1eof3`) does not. Joins in both cases,
/// where random tokens are most often cut up, do not get these (#887).
fn identifier_like(part: &str, lower: bool) -> bool {
    if part.len() == 16
        && part
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return true;
    }
    let mut has_word = false;
    let cased = part.chars().any(|c| c.is_ascii_uppercase());
    // Letters in words of 3+ letters and acronyms of 3+ capitals.
    let mut word_letters = 0;
    // Acronyms count only beside words (`DAGToDAG`, `SHA256Digest`): `GPJ` alone is not.
    let mut acronym_letters = 0;
    for word in part.split(['-', '_']) {
        if lower && !cased {
            if build_hash(word) {
                has_word = true;
                continue;
            }
            // Letters and numerals in turn (`t7b1y1eof3`): a chip or version has at
            // most two runs of numerals (`v4l2`, `s3c2410`).
            let runs = word
                .split(|c: char| !c.is_ascii_digit())
                .filter(|r| !r.is_empty())
                .count();
            if runs >= 3 {
                return false;
            }
        }
        let c: Vec<char> = word.chars().collect();
        let mut i = 0;
        while i < c.len() {
            let start = i;
            let ch = c[i];
            if ch.is_ascii_digit() {
                while i < c.len() && c[i].is_ascii_digit() {
                    i += 1;
                }
                if i - start > 4 {
                    return false;
                }
                continue;
            }
            if ch.is_ascii_uppercase() {
                while i < c.len() && c[i].is_ascii_uppercase() {
                    i += 1;
                }
                let next_lower = i < c.len() && c[i].is_ascii_lowercase();
                if next_lower && i - start > 1 {
                    // `ISel`: the last capital starts the next segment.
                    i -= 1;
                }
                // An acronym, unless one capital starts a lower-case run.
                if !next_lower || c[i].is_ascii_uppercase() {
                    if i - start > if cased { 4 } else { 5 } {
                        return false;
                    }
                    if i - start >= 3 {
                        acronym_letters += i - start;
                    }
                    continue;
                }
                // One capital and its lower-case run.
            } else if !ch.is_ascii_lowercase() {
                return false;
            }
            while i < c.len() && c[i].is_ascii_lowercase() {
                i += 1;
            }
            let seg: String = c[start..i].iter().collect::<String>().to_ascii_lowercase();
            match seg.len() {
                // A lone lower-case letter is a word of its own (`a.c`), or marks a
                // version or width before numerals (`v3`, `x64`); in lower case also a
                // suffix after them (`e1000e`).
                1 if ch.is_ascii_lowercase() => {
                    let before_digit = c.get(i).is_some_and(char::is_ascii_digit)
                        && (!cased || matches!(ch, 'v' | 'x'));
                    let suffix =
                        !cased && i == c.len() && start > 0 && c[start - 1].is_ascii_digit();
                    if c.len() > 1 && !before_digit && !suffix {
                        return false;
                    }
                }
                1 => {}
                // A word of system paths in a lower-case join, alone (`gt`, `usb`), or a
                // chip that is the whole part (`wm8994`).
                n if lower
                    && !cased
                    && start == 0
                    && ((i == c.len() && LOWER_PATH_WORDS.contains(&seg.as_str()))
                        || (chip_beside_word(part, word)
                            && c.len() - i == 4
                            && c[i..].iter().all(char::is_ascii_digit)
                            && CHIP_LETTERS.contains(&seg.as_str()))) =>
                {
                    if n >= 3 {
                        has_word = true;
                        word_letters += n;
                    }
                }
                // In camel case a two-letter word is capitalized (`To`, `Id`).
                2 => {
                    if !SHORT_WORDS.contains(&seg.as_str())
                        || (cased && word.len() > 2 && !ch.is_ascii_uppercase())
                    {
                        return false;
                    }
                }
                _ => {
                    let vowel = |c: char| matches!(c, 'a' | 'e' | 'i' | 'o' | 'u' | 'y');
                    // A vowel, and at most five consonants in a row (`ngssl` in
                    // `boringssl`); `kdqcbpvx` is no word.

                    let consonants = seg.split(vowel).map(str::len).max().unwrap_or(0);
                    let pairs_common = seg
                        .as_bytes()
                        .windows(2)
                        .all(|p| COMMON_BIGRAMS.split(' ').any(|b| b.as_bytes() == p));
                    if !ABBREVIATIONS.contains(&seg.as_str())
                        && (!seg.contains(vowel) || consonants > 5 || !pairs_common)
                    {
                        return false;
                    }
                    has_word = true;
                    word_letters += seg.len();
                }
            }
        }
    }
    let letters = part.chars().filter(char::is_ascii_alphabetic).count();
    // Camel case is mostly words (`X86ISelLowering`, `SHA256Digest`); a random token
    // in both cases is mostly odd capitals and pairs.
    if has_word {
        word_letters += acronym_letters;
    }
    let camel = !cased || letters < 4 || word_letters * 5 >= letters * 3;
    (has_word || part.len() < 8) && camel
}

/// [`split_token_in_path`]'s test of one join.
/// `words`, `lower_words`: every part joined reads as an identifier
/// ([`identifier_like`]), in a join in both cases or in lower case.
fn joined_token(s: &str, words: bool, lower_words: bool) -> bool {
    if !s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        return false;
    }
    let prefixed = TOKEN_PREFIXES.iter().any(|p| {
        let Some(rest) = s.strip_prefix(p) else {
            return false;
        };
        let upper = p.chars().all(|c| c.is_ascii_uppercase());
        rest.len() >= 12
            && match upper {
                true => rest
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()),
                false => rest.chars().any(|c| c.is_ascii_digit()),
            }
    });
    let digits = s.chars().filter(char::is_ascii_digit).count();
    // 20+ characters, 3+ numerals and both cases (as before #887's re-test), or 16+ in
    // lower case and numerals: a token, unless every part joined reads as words.
    let upper = s.chars().any(|c| c.is_ascii_uppercase());
    let lower = s.chars().any(|c| c.is_ascii_lowercase());
    let mixed = digits >= 3
        && lower
        && ((upper && s.len() >= 20 && !words) || (!upper && s.len() >= 16 && !lower_words));
    // Hex split up (`9f86d081884c7d65/9a2feaa0c55ad015`), or in lower case 16+ with 3+
    // numerals (`a3ddee1/23d6b4eeedb14`): paths' words are seldom all hex letters.
    let all_hex =
        s.chars().all(|c| c.is_ascii_hexdigit()) && s.chars().any(|c| c.is_ascii_alphabetic());
    let hex =
        all_hex && ((s.len() >= 32 && digits > 0) || (!upper && s.len() >= 16 && digits >= 3));
    prefixed || mixed || hex
}

/// A directory named for a secret, `-` and `_` aside, alone or plural, or with a `.d`
/// or `.es`: `Some(true)` for a strong word (`password`, `secrets`, `Credentials`,
/// `private_key`, `password.d`), `Some(false)` for an API key or a weak word (`api_key`,
/// `apikeys`, `tokens`, `pw`, `pin`, `otp`), `None` for any other name, also one that
/// only holds one (`password_reset`, `auth_token`) (#887).
fn secret_dir(dir: &str) -> Option<bool> {
    let n: String = key_form(dir)
        .chars()
        .filter(|c| !matches!(c, '-' | '_'))
        .collect();
    let n = n.strip_suffix(".d").unwrap_or(&n);
    let is = |s: &str| n == s || n.strip_suffix('s') == Some(s) || n.strip_suffix("es") == Some(s);
    if is("apikey") {
        Some(false)
    } else if STRONG_SECRET_WORDS.iter().any(|s| is(s)) {
        Some(true)
    } else if WEAK_SECRET_WORDS.iter().any(|s| is(s)) || is("pw") {
        Some(false)
    } else {
        None
    }
}

/// The first source location in an error's first characters (`src/lib.rs:12:5`).
fn error_location(error: &str) -> Option<String> {
    let head: String = error.chars().take(ERROR_SCAN).collect();
    head.split(|c: char| c.is_whitespace() || WORD_ENDS.contains(c))
        .map(|w| w.trim_end_matches(':'))
        .find(|w| is_location(w))
        .map(str::to_string)
}

/// An error for an op event, with no free text (#887): `tool error` (`external tool
/// error` for an external MCP server's), a leading status code, a plain prefix of at
/// most 3 words, then for a host-local one the codes (`E0308`, `exit 2`, `SIGSEGV`)
/// and the first workspace-relative location, and the error's length:
/// `tool error: cannot build; E0308; at src/lib.rs:12:5 (812 chars)`. The agent's tool
/// result keeps the whole error; the op event shows only this.
pub fn error_form(external: bool, error: &str) -> String {
    let n = error.chars().count();
    let (code, rest) = status_code(error);
    let mut out = String::from(if external {
        "external tool error"
    } else {
        "tool error"
    });
    if let Some(c) = code {
        out.push(' ');
        out.push_str(c);
    }
    if let Some(p) = plain_prefix(rest) {
        out.push_str(": ");
        out.push_str(&p);
    }
    if !external {
        for c in error_codes(rest) {
            out.push_str("; ");
            out.push_str(&c);
        }
        if let Some(l) = error_location(rest) {
            out.push_str("; at ");
            out.push_str(&l);
        }
    }
    out.push_str(&format!(" ({n} chars)"));
    out
}

/// Is `s` an error form as [`error_form`] makes one, every part allowlisted? Control
/// keeps such a form from the host and makes one of anything else, so it trusts the
/// host's text no more than an agent's.
pub fn is_error_form(s: &str) -> bool {
    let Some((body, len)) = s.rsplit_once(" (") else {
        return false;
    };
    let Some(len) = len.strip_suffix(" chars)") else {
        return false;
    };
    // A character count, as `error_form` writes it: at most 10 digits.
    if len.is_empty() || len.len() > 10 || !len.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let mut items = body.split("; ");
    let head = items.next().unwrap_or("");
    let external = head.starts_with("external ");
    let Some(head) = head
        .strip_prefix("external tool error")
        .or_else(|| head.strip_prefix("tool error"))
    else {
        return false;
    };
    let (code, prefix) = match head.split_once(": ") {
        Some((c, p)) => (c, Some(p)),
        None => (head, None),
    };
    let code_ok = code.is_empty()
        || code
            .strip_prefix(' ')
            .is_some_and(|c| c.len() == 3 && c.bytes().all(|b| b.is_ascii_digit()));
    let prefix_ok = prefix.is_none_or(|p| {
        let words: Vec<&str> = p.split(' ').collect();
        p.len() <= MAX_ERROR_PREFIX
            && (1..=MAX_ERROR_WORDS).contains(&words.len())
            && words.iter().all(|w| {
                !w.is_empty()
                    && w.bytes().all(|b| b.is_ascii_alphabetic())
                    && !prefix_word_unsafe(w)
            })
    });
    // Only what `error_form` writes: at most 3 distinct codes, then at most one place.
    let mut rest: Vec<&str> = items.collect();
    let place = match rest.last().and_then(|i| i.strip_prefix("at ")) {
        Some(loc) => {
            rest.pop();
            is_location(loc)
        }
        None => true,
    };
    let codes_ok = rest.len() <= 3
        && rest.iter().all(|i| is_error_code(i))
        && rest.iter().enumerate().all(|(k, i)| !rest[..k].contains(i));
    let items_ok = !external || body.split("; ").count() == 1;
    code_ok && prefix_ok && place && codes_ok && items_ok
}

/// An op event's error as control shows it: the host's [`error_form`] when it is one,
/// of the right kind, else one made of the text (`external` for an external MCP
/// tool's: no codes or locations).
pub fn checked_error_form(external: bool, error: &str) -> String {
    if is_error_form(error) && error.starts_with("external ") == external {
        error.to_string()
    } else {
        error_form(external, error)
    }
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

    /// #887: identifiers, source locations and an empty quoted value keep their text.
    /// Prose after a bare weak word does not (`duplicate key value`): leaks beat
    /// readability (#887 re-test).
    #[test]
    fn redact_text_leaves_identifiers_and_locations_alone() {
        for text in [
            "src/lexer/token.rs:12:5: error[E0308]: mismatched types",
            "panicked at crates/x/src/key.rs:41:9: called unwrap on None",
            "token.rs:12 expected one of",
            "connect auth.example.com:443 refused",
            "tokenizer::parse failed at col 4",
            "max_tokens=4096 exceeds the limit",
            "unexpected token '}' at line 3",
            "test session_id_roundtrip ... FAILED",
            "tokens: 12 of 40 used",
        ] {
            assert_eq!(redact_text(text, 200), text);
        }
        assert_eq!(
            redact_text("duplicate key value violates unique constraint", 200),
            "duplicate key [redacted] [redacted] [redacted] constraint"
        );
    }

    /// #887 re-test blocker: a bare weak word then a prose word keeps no value, in one
    /// pass and in two (the host's summaries are redacted twice). A word of letters may
    /// be prose before the value, so up to three words go.
    #[test]
    fn a_weak_word_then_prose_keeps_no_value() {
        let s = format!("hunter{}pw", 2);
        let otp = format!("48{}913", 2);
        for input in [
            format!("your otp code {otp}"),
            format!("Your OTP code is {otp}"),
            format!("otp code {otp} expires"),
            format!("pin code {otp}"),
            format!("pin code: {otp}"),
            format!("the pin is {otp}"),
            format!("session name prod-admin-{s}"),
            format!("token value abcdef{otp}"),
            format!("use key value {s}"),
            format!("pass the {s}"),
            format!("key not found {s}"),
            format!("key value {s}"),
            format!("token type {s}"),
            format!("token field {s}"),
            format!("token for {s}"),
            format!("token expired {s}"),
            format!("key is {s}"),
            format!("token from {s}"),
            format!("key with {s}"),
            format!("auth as {s}"),
            format!("pin no {s}"),
            format!("bearer token {s}"),
            format!("token was {s}"),
            format!("pass to {s}"),
            format!("token is the {s}"),
            format!("key: the {s}"),
            format!("auth by {s}"),
            format!("token or {s}"),
            format!("token [redacted] {s}"),
            format!("token \"[redacted]\" {s}"),
        ] {
            let secret = if input.contains(&otp) { &otp } else { &s };
            let once = redact_text(&input, 200);
            assert!(!once.contains(secret.as_str()), "{input:?} -> {once:?}");
            let twice = redact_text(&once, 200);
            assert!(!twice.contains(secret.as_str()), "{input:?} -> {twice:?}");
        }
        // The run on stops at a word that is not plain letters, and after three.
        assert_eq!(
            redact_text(&format!("otp {otp} expires soon"), 200),
            "otp [redacted] expires soon"
        );
        assert_eq!(
            redact_text("key not found in the cache", 200),
            "key [redacted] [redacted] [redacted] the cache"
        );
    }

    /// #887: a second pass (the host redacts a summary twice) keeps no value either, and
    /// changes nothing where the value was the end of a quoted or `k=` slot.
    #[test]
    fn redact_text_twice_keeps_no_value() {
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
            let twice = redact_text(&once, 200);
            assert!(
                !twice.contains(&s) && !twice.contains(&gh),
                "{input} -> {twice}"
            );
        }
        for closed in [
            format!("{{\"password\": \"{s}\", \"user\": \"bob\"}}"),
            format!("env={{'API_KEY': '{s}', 'HOME': '/root'}}"),
            format!("PGPASSWORD={s} psql -h db"),
            format!("GET /cb?code=x&access_token={s} failed"),
        ] {
            let once = redact_text(&closed, 200);
            assert_eq!(redact_text(&once, 200), once, "{closed}");
        }
        assert_eq!(
            redact_text(&format!("login failed: password {s} for user bob"), 200),
            "login failed: password [redacted] for user bob"
        );
        // A placeholder keeps the slot open for one more word (`password [redacted] x`).
        assert_eq!(
            redact_text("password [redacted] for user bob", 200),
            "password [redacted] [redacted] user bob"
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

    /// #887 re-test blocker: compound keys ending in a weak word, upper-case ones and
    /// weak words beside quotes take their value, as on main; so does a bare weak word
    /// before a word that is no prose.
    #[test]
    fn weak_words_in_keys_and_quotes_take_their_value() {
        let s = format!("hunter{}pw", 2);
        for input in [
            format!("invalid api_token {s} for org"),
            format!("GITHUB_TOKEN {s}"),
            format!("refresh_token {s}"),
            format!("X-Auth-Token {s}"),
            format!("x-auth-token {s}"),
            format!("token '{s}' expired"),
            format!("bad token \"{s}\""),
            format!("using token {s} for auth"),
            format!("the key is {s}"),
            format!("auth_key {s}"),
            format!("auth_key: {s}"),
            format!("session_key {s}"),
            format!("api_token {s}"),
            format!("accessToken {s}"),
            format!("sessionid {s}"),
            format!("TOKEN {s}"),
            format!("token {s}"),
            format!("Token {s} expired"),
            format!("token is {s}"),
            format!("token was {s}"),
            format!("pass {s}"),
            format!("pin {s}"),
            format!("otp {s}"),
            format!("key {s}"),
            format!("session {s}"),
            format!("api key {s}"),
            format!("{{'token': '{s}'}}"),
            format!("curl -H 'X-Auth-Token {s}' https://x"),
            format!("export GITHUB_TOKEN {s}"),
        ] {
            let out = redact_text(&input, 200);
            assert!(!out.contains(&s), "{input:?} -> {out:?}");
            let twice = redact_text(&out, 200);
            assert!(!twice.contains(&s), "{input:?} -> {twice:?}");
        }
        // The key stays readable.
        assert_eq!(
            redact_text(&format!("invalid api_token {s} for org"), 200),
            "invalid api_token [redacted] for org"
        );
        assert_eq!(
            redact_text(&format!("token '{s}' expired"), 200),
            "token '[redacted]' expired"
        );
        assert_eq!(
            redact_text(&format!("the key is {s}"), 200),
            "the key is [redacted]"
        );
    }

    /// #887 re-test: a path with a secret word in it is still a key; a closing bracket
    /// or a placeholder does not close a value still to come.
    #[test]
    fn paths_brackets_and_placeholders_keep_the_value_slot() {
        let s = format!("hunter{}pw", 2);
        for input in [
            format!("secrets/db-password: {s}"),
            format!("/etc/secret {s}"),
            format!("secret.txt={s}"),
            format!("config/app.yaml: password: {s}"),
            format!("password ) {s}"),
            format!("password}} {s}"),
            format!("token}} {s}"),
            format!("secret ] {s}"),
            format!("{{\"password\":}} {s}"),
            format!("password ({s})"),
            format!("password: [{s}]"),
            format!("password [redacted] {s}"),
            format!("Authorization: [redacted] {s}"),
            format!("password: [redacted], token: {s}"),
        ] {
            let out = redact_text(&input, 200);
            assert!(!out.contains(&s), "{input:?} -> {out:?}");
        }
        assert_eq!(
            redact_text(&format!("secrets/db-password: {s}"), 200),
            "secrets/db-password: [redacted]"
        );
        assert_eq!(
            redact_text(&format!("secret.txt={s}"), 200),
            "secret.txt=[redacted]"
        );
        // A path with no secret word, or a source location, is no key.
        for text in [
            "src/lexer/token.rs:12:5: error[E0308]: mismatched types",
            "secret_scanner.rs:10:3: warning unused",
            "credentials.json:3:1: unexpected end of JSON",
            "cannot open src/app.rs here",
        ] {
            assert_eq!(redact_text(text, 200), text);
        }
        // A placeholder from an earlier pass, then prose, stays as it was.
        for text in [
            "PGPASSWORD=[redacted] psql -h db",
            "curl -H 'Authorization: Bearer [redacted]' https://h.example/x",
        ] {
            assert_eq!(redact_text(text, 200), text);
        }
    }

    /// #887 re-test: no token prefix shows at the cut, in prose or in minified JSON.
    #[test]
    fn the_cut_drops_a_partial_word_in_minified_json() {
        let gh = format!("gh{}_{}", "p", "aBcD1234".repeat(5));
        assert_eq!(cut_input("{\"a\":\"bcdef\"}", 8), "{\"a\":");
        assert_eq!(cut_input("a,bcdef", 4), "a");
        for straddle in [5usize, 12, 18, 19, 25] {
            let filler = "x".repeat(800 - 10 - straddle);
            let s = format!("{{\"a\":\"{filler}\"{gh}\"}}");
            let out = redact_text(&s, 200);
            assert!(
                !(6..gh.len()).any(|k| out.contains(&gh[..k])),
                "{straddle}: {out}"
            );
        }
    }

    /// #887 item 2: an error as op events show it: a fixed form of allowlisted parts.
    #[test]
    fn error_form_shows_only_allowlisted_parts() {
        let s = format!("hunter{}pw", 2);
        let gh = format!("gh{}_{}", "p", "aBcD1234".repeat(5));
        let n = |e: &str| e.chars().count();
        for (input, want) in [
            (
                "src/lexer/token.rs:12:5: error[E0308]: mismatched types".to_string(),
                "tool error; E0308; at src/lexer/token.rs:12:5".to_string(),
            ),
            (
                "thread 'main' panicked at src/key.rs:41:9: unexpected token".into(),
                "tool error: thread; at src/key.rs:41:9".into(),
            ),
            (
                "error: process didn't exit successfully (exit status: 101)".into(),
                "tool error: error; exit 101".into(),
            ),
            (
                "killed by signal SIGSEGV (core dumped)".into(),
                "tool error: killed by signal; SIGSEGV".into(),
            ),
            (
                "make: exit 2 in build/x.c:3".into(),
                "tool error: make; exit 2; at build/x.c:3".into(),
            ),
            (
                format!("auth failed: password {s} for user bob"),
                "tool error".into(),
            ),
            (
                format!("cannot read /home/u/x.rs:1:2 with {s}"),
                "tool error: cannot read".into(),
            ),
            (
                format!("bad file ../x.rs:1:2 {s}"),
                "tool error: bad file".into(),
            ),
            (
                format!("bad file src/{gh}.rs:1:2"),
                "tool error: bad file".into(),
            ),
            (format!("404: token {gh}"), "tool error 404".into()),
            ("".into(), "tool error".into()),
        ] {
            let out = error_form(false, &input);
            assert_eq!(out, format!("{want} ({} chars)", n(&input)), "{input:?}");
            assert!(!out.contains(&s) && !out.contains(&gh), "{out}");
            assert!(is_error_form(&out), "{out}");
            assert_eq!(checked_error_form(false, &out), out);
        }
        // An external server's: no codes or locations.
        let e = "500 src/x.rs:1:1 E0001";
        assert_eq!(
            error_form(true, e),
            format!("external tool error 500 ({} chars)", n(e))
        );
        // Bounded: a megabyte costs a scan of its start.
        let big = format!("{} password {s}", "error ".repeat(200_000));
        let out = error_form(false, &big);
        assert!(out.len() < 80 && !out.contains(&s), "{out}");
    }

    /// #887 item 2: control keeps only a form that checks out, and makes its own of
    /// anything else, so a host's text is trusted no more than an agent's.
    #[test]
    fn a_forged_error_form_is_made_again() {
        let s = format!("hunter{}pw", 2);
        for forged in [
            format!("tool error: password {s} (3 chars)"),
            "tool error: a b c d (3 chars)".to_string(),
            format!("tool error; at /etc/{s}:1 (3 chars)"),
            format!("tool error; at ../{s}.rs:1 (3 chars)"),
            format!("tool error; {s} (3 chars)"),
            "tool error; E12345 (3 chars)".to_string(),
            "tool error; exit 1234 (3 chars)".to_string(),
            "tool error 12x (3 chars)".to_string(),
            format!("tool error (3 chars) {s}"),
            "external tool error; at src/a.rs:1 (3 chars)".to_string(),
            format!("{s} (3 chars)"),
        ] {
            assert!(!is_error_form(&forged), "{forged}");
            let out = checked_error_form(false, &forged);
            assert_ne!(out, forged);
            assert!(is_error_form(&out), "{out}");
            assert!(!out.contains(&s), "{forged} -> {out}");
        }
        for ok in [
            "tool error (0 chars)",
            "tool error 503: Service Unavailable (40 chars)",
            "tool error: cannot build; E0308; exit 1; SIGABRT; at src/lib.rs:12:5 (812 chars)",
            "external tool error 401: Unauthorized (12 chars)",
        ] {
            assert!(is_error_form(ok), "{ok}");
            let external = ok.starts_with("external ");
            assert_eq!(checked_error_form(external, ok), ok);
            // The other kind's form is made again.
            assert_ne!(checked_error_form(!external, ok), ok);
        }
    }

    /// #887 re-test: `is_error_form` takes only what `error_form` writes (at most three
    /// distinct codes, then at most one place, a count of at most 10 digits), and a place
    /// under a secret-named directory or holding a token split by `/` is no place.
    #[test]
    fn an_error_form_holds_only_what_error_form_writes() {
        let s = format!("hunter{}pw", 2);
        let akia = ["AKIAIOSFO", "DNN7EXAMPLE"];
        for forged in [
            "tool error; at a/w.rs:1; at b/v.rs:2; at c/x.rs:3; at d/y.rs:4 (12 chars)".to_string(),
            "tool error; at a/x.rs:1; at b/y.rs:2 (12 chars)".to_string(),
            "tool error; at a/x.rs:1; E0308 (12 chars)".to_string(),
            "tool error; E0308; E0308 (12 chars)".to_string(),
            "tool error; E0308; E0309; E0310; E0311 (12 chars)".to_string(),
            "tool error (12345678901 chars)".to_string(),
            format!("tool error; at password/{s}.rs:1 (3 chars)"),
            format!("tool error; at src/secrets/{s}.rs:1 (3 chars)"),
            format!("tool error; at aws/{}/{}.rs:1 (3 chars)", akia[0], akia[1]),
        ] {
            assert!(!is_error_form(&forged), "{forged}");
            let out = checked_error_form(false, &forged);
            assert!(is_error_form(&out), "{out}");
            assert!(!out.contains(&s) && !out.contains(akia[1]), "{out}");
        }
        // `error_form` drops those places too, and writes what the check takes.
        for (input, want) in [
            (
                format!("error at password/{s}.rs:12"),
                "tool error: error at",
            ),
            (
                format!("error at src/secrets/{s}.rs:12"),
                "tool error: error at",
            ),
            (
                format!("error at aws/{}/{}.rs:1", akia[0], akia[1]),
                "tool error: error at",
            ),
            (
                "E0308 E0308 exit 2 SIGSEGV E0277 at src/a.rs:1:2".to_string(),
                "tool error; E0308; exit 2; SIGSEGV; at src/a.rs:1:2",
            ),
        ] {
            let out = error_form(false, &input);
            assert_eq!(out, format!("{want} ({} chars)", input.chars().count()));
            assert!(is_error_form(&out), "{out}");
        }
        assert!(is_error_form("tool error (1234567890 chars)"));
    }

    /// #887 re-test: ordinary source locations are kept, long paths with numerals and
    /// directories named with a weak word or holding a strong one included; a token cut
    /// up by `/` or `.`, and a directory that is a strong secret word (singular or
    /// plural), still drop the place.
    #[test]
    fn ordinary_locations_are_kept_and_split_tokens_are_not() {
        // A path's dots are no JWT (#887 re-test).
        let p = "pkg/mod/github.com/google/go-cmp@v0.6.0/cmp/compare.go";
        assert_eq!(redact_text(p, 200), p);
        for loc in [
            "crates/control/src/debug/v2/mod.rs:12",
            "crates/control/src/session/store.rs:10",
            "kernel/drivers/net/e1000e/netdev.c:4021",
            "third_party/boringssl/src/crypto/x509/a.c:10",
            "src/auth/login.rs:3",
            "src/token/mod.rs:1",
            "src/password_reset/mod.rs:1",
            "src/credentials_cache/mod.rs:2",
            "drivers/gpu/drm/amd/amdgpu/gfx_v11_0_3.c:1234",
            "lib/Foo2/BarBaz/Qux.java:5",
            "sk-learn/sklearn/linear_model.py:7",
            // #887 re-test: camel case with numerals, hyphenated words, `@`, API-key
            // modules, a build hash after a short name.
            "llvm/lib/Target/X86/X86ISelLowering.cpp:5",
            "llvm/lib/Target/AArch64/AArch64ISelDAGToDAG.cpp:5",
            "src/MD5Hash/SHA256Digest/X509v3Ext.c:3",
            "Assets/Scripts/Player2D/Controller3D/Input4X.cs:2",
            "third_party/v8/src/wasm/baseline/x64/liftoff-assembler-x64.h:9",
            "pkg/mod/github.com/google/go-cmp@v0.6.0/cmp/compare.go:9",
            "node_modules/@babel/core/lib/index.js:3",
            "src/api_key/mod.rs:2",
            "src/apikeys/mod.rs:2",
            "src/tokens/mod.rs:2",
            "build/out/0a1b2c3d4e5f6a7b/gen.rs:2",
            // #887 (#914 test): identifiers made of words keep their location.
            "src/x86_64/sse4_2/crc32c.c:1",
            "lib/aes256gcm/aes256gcm.c:1",
            "src/Win32/x64/Release/Ws2_32Helpers.cpp:4",
            "src/gen/proto/v1alpha1/cluster_pb2_grpc.py:4",
            "third_party/abseil-cpp/absl/hash/internal/city.cc:3",
            "vendor/github.com/aws/aws-sdk-go-v2/service/s3/api.go:9",
            "go/pkg/mod/golang.org/x/sys@v0.15.0/unix/syscall_linux.go:9",
        ] {
            assert!(is_location(loc), "{loc}");
            let input = format!("cannot build at {loc}: E0308 mismatched types");
            let out = error_form(false, &input);
            assert!(out.contains(&format!("; at {loc} (")), "{out}");
            assert!(is_error_form(&out), "{out}");
            assert_eq!(checked_error_form(false, &out), out);
        }
        let s = format!("hunter{}pw", 2);
        let ghp = format!("gh{}_", "p");
        for loc in [
            format!("aws/{}/{}.rs:1", "AKIAIOSFO", "DNN7EXAMPLE"),
            format!("a/{}/{}/{}.rs:1", "AKIA", "IOSFODNN", "7EXAMPLE"),
            format!("x/{ghp}aBcD/1234eFgH/5678.rs:1"),
            format!("x/{}.{}/m.rs:1", "Zq3xY7kP", "w2Rt9LmN4"),
            format!("q/{}/{}/{}.c:1", "Zq3xY7kP", "w2Rt9LmN", "4vB8"),
            format!("password/{s}.rs:1"),
            format!("src/secrets/{s}.rs:1"),
            format!("src/Secret/{s}.rs:1"),
            format!("src/private_key/{s}.rs:1"),
            format!("config/credentials/{s}.rs:1"),
            format!("a/passwds/{s}.rs:1"),
            // #887 re-test: lower case, hex and a short JWT header cut up, values under
            // API-key and weak-word directories.
            format!("x/{}/{}/{}/m.rs:1", "zq3xy7kp", "w2rt9lmn", "4vb8kq"),
            format!(
                "x/{}/{}/{}/m.rs:1",
                "9f86d081884c7d65", "9a2feaa0c55ad015", "a3bf4f1b2b0b822c"
            ),
            format!("x/{}/{}/{}.rs:1", "eyJhbGci", "OiJIUzI1", "NiJ9"),
            "src/pin/482913.rs:12".to_string(),
            "src/otp/482913.rs:12".to_string(),
            format!("src/tokens/{s}.rs:12"),
            format!("src/pw/{s}.rs:12"),
            format!("src/api_keys/{s}.rs:12"),
            format!("src/password.d/{s}.rs:12"),
            format!("src/passwordes/{s}.rs:12"),
            // #887 (#914 test): mixed-case tokens cut up evenly or around a short piece,
            // and `@` with a value after it.
            format!("src/{}/{}.rs:12", "NQXCcl3Kp1", "iUfhBm6VHl"),
            format!("src/{}/{}/{}.rs:12", "gco9C", "VJB", "F0OGeQaexUW6"),
            format!("x/{}/{}/{}/m.rs:1", "Zq3xY7kP", "w2", "Rt9LmN4vB8"),
            format!("x/{}/{}/m.rs:1", "AAAA1111bbbb", "2222CCCC"),
            format!(
                "x/{}/m.rs:1",
                ["ABCD", "1234", "EFGH", "5678", "IJKL"].join("-")
            ),
            format!(
                "x/{}/{}/{}/{}/{}/{}.rs:1",
                "xoxb", "123456789012", "1234567890123", "aBcDeFgH", "IjKlMnOp", "QrStUvWx"
            ),
            format!("admin@{s}/x.rs:1"),
            format!("u/bob@{s}.example/x.rs:3"),
        ] {
            assert!(!is_location(&loc), "{loc}");
            let out = error_form(false, &format!("failed at {loc}"));
            assert!(!out.contains("; at "), "{out}");
            let forged = format!("tool error; at {loc} (3 chars)");
            assert!(!is_error_form(&forged), "{forged}");
        }
    }

    /// #887 (#914 test): a random token of 20-40 characters in both cases with 3+
    /// numerals, which main's rule drops, is never kept as a location when cut into
    /// pieces, evenly or around a piece of 2-3 characters. Seeded, so it is the same run
    /// every time.
    #[test]
    fn random_mixed_case_tokens_cut_up_are_never_kept() {
        const B62: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut tried = 0;
        for len in [20usize, 24, 32, 40] {
            for shape in 0..4 {
                let mut n = 0;
                while n < 250 {
                    let t: String = (0..len)
                        .map(|_| B62[(next() % B62.len() as u64) as usize] as char)
                        .collect();
                    let digits = t.chars().filter(char::is_ascii_digit).count();
                    if digits < 3
                        || !t.chars().any(|c| c.is_ascii_uppercase())
                        || !t.chars().any(|c| c.is_ascii_lowercase())
                    {
                        continue;
                    }
                    n += 1;
                    let cuts: Vec<usize> = match shape {
                        0 => vec![len / 2],
                        1 => vec![len / 3, 2 * len / 3],
                        // A piece of 2 or 3 characters.
                        _ => {
                            let a = 4 + (next() % (len as u64 / 2 - 4)) as usize;
                            vec![a, a + shape]
                        }
                    };
                    let mut parts = Vec::new();
                    let mut prev = 0;
                    for c in cuts.into_iter().chain([len]) {
                        parts.push(&t[prev..c]);
                        prev = c;
                    }
                    let loc = format!("src/{}.rs:12", parts.join("/"));
                    let out = error_form(false, &format!("failed at {loc}"));
                    assert!(!out.contains("; at "), "{loc} kept: {out}");
                    tried += 1;
                }
            }
        }
        assert_eq!(tried, 4000);
    }

    /// #887 (#914 follow-up): a seeded xorshift for the property tests below.
    fn xorshift(seed: u64) -> impl FnMut(usize) -> usize {
        let mut x = seed;
        move |n| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as usize
        }
    }

    /// `t` cut at `k` distinct random places into path parts.
    fn cut_up(next: &mut impl FnMut(usize) -> usize, t: &str, k: usize) -> String {
        let mut cuts: Vec<usize> = Vec::new();
        while cuts.len() < k {
            let c = 1 + next(t.len() - 1);
            if !cuts.contains(&c) {
                cuts.push(c);
            }
        }
        cuts.sort_unstable();
        let mut parts = Vec::new();
        let mut prev = 0;
        for c in cuts.into_iter().chain([t.len()]) {
            parts.push(&t[prev..c]);
            prev = c;
        }
        parts.join("/")
    }

    /// #887 (#914 follow-up): real paths of systems code and package caches keep their
    /// location: two-letter directories and chip names in lower-case paths, module
    /// versions after `@`, pnpm's store, Go's `!` capitals, version directories and
    /// cargo's build hashes. Values after `@` do not.
    #[test]
    fn system_and_package_paths_keep_their_location() {
        let hash = "6f17d22bba15001f";
        let commit = ["1b97", "0713", "d09a"].concat();
        let kept = [
            "drivers/gpu/drm/i915/gt/intel_gt.c:12".to_string(),
            "sound/soc/codecs/wm8994.c:12".to_string(),
            "drivers/media/usb/dvb-usb-v2/af9035.c:12".to_string(),
            "third_party/boringssl/src/crypto/fipsmodule/ec/p256-nistz.c:9".to_string(),
            "lib/python3.12/site-packages/torch/nn/modules/conv.py:3".to_string(),
            "src/ffmpeg/libavcodec/h264dec.c:4".to_string(),
            "drivers/gpu/drm/amd/amdgpu/gfx_v11_0_3.c:1234".to_string(),
            "drivers/media/v4l2-core/v4l2-ioctl.c:7".to_string(),
            "src/x86_64/sse4_2/crc32c.c:1".to_string(),
            "go/pkg/mod/github.com/docker/docker@v24.0.7+incompatible/client/x.go:3".to_string(),
            "go/pkg/mod/github.com/!azure/azure-sdk-for-go/sdk/azcore@v1.9.1/core.go:9".to_string(),
            format!("go/pkg/mod/golang.org/x/net@v0.0.0-20240119083558-{commit}/http2/frame.go:9"),
            format!("go/pkg/mod/golang.org/x/text@v0.3.8-0.20211004125949-{commit}/a.go:9"),
            "go/pkg/mod/github.com/google/go-cmp@v0.6.0/cmp/compare.go:9".to_string(),
            "go/pkg/mod/k8s.io/client-go@v0.29.1/kubernetes/clientset.go:9".to_string(),
            "x/name@v1.2.3-rc.1/a.go:3".to_string(),
            "node_modules/@babel/core/lib/index.js:3".to_string(),
            "node_modules/@esbuild/linux-x64/bin/esbuild:3".to_string(),
            "node_modules/.pnpm/@babel+core@7.24.0/node_modules/@babel/core/lib/index.js:3"
                .to_string(),
            "node_modules/.pnpm/react-dom@18.2.0/node_modules/react-dom/cjs/index.js:3".to_string(),
            format!(".cargo/registry/src/index.crates.io-{hash}/serde-1.0.197/src/de/mod.rs:10"),
            format!("target/debug/build/ring-{hash}/out/x.rs:2"),
            "VC/Tools/MSVC/14.38.33130/include/xmemory:4".to_string(),
            "build/CMakeFiles/3.28.1/CompilerIdC/a.c:1".to_string(),
        ];
        for loc in &kept {
            assert!(is_location(loc), "{loc}");
        }
        let v = ["hunter", "2", "pw"].concat();
        let dropped = [
            format!("x/bob@v1-{v}/a.go:3"),
            format!("x/name@v1.2.3-{v}/a.go:3"),
            format!("x/name@v1.2.3+{v}/a.go:3"),
            "x/name@1.2.3+incompatible/a.js:3".to_string(),
            format!("x/name@v0.0.0-20240101123456-{v}/a.go:3"),
            format!("x/name@v0.0.0-2024010112345-{commit}/a.go:3"),
            format!("x/@{v}/a.js:3"),
            format!("x/@{v}+core@1.2.3/a.js:3"),
            format!("x/@babel+core@{v}/a.js:3"),
            format!("x/admin@{v}/a.go:3"),
            format!("x/{v}!x/a.go:3"),
            format!("go/pkg/mod/x/{v}!2/a.go:3"),
            // A version between the pieces of a token does not hide it.
            format!("x/{}@v1.2.3/{}/m.rs:1", "Zq3xY7kP", "w2Rt9LmN4vB8"),
            format!("x/{}/1.2.3/{}/m.rs:1", "Zq3xY7kP", "w2Rt9LmN4vB8"),
        ];
        for loc in &dropped {
            assert!(!is_location(loc), "{loc}");
        }
    }

    /// #887 (#914 follow-up): lower-case hex of 16-40 characters with 3+ numerals,
    /// cut into 2-5 pieces at random, is never kept as a location (main kept about 1 in
    /// 12 of these). Seeded, so it is the same run every time.
    #[test]
    fn random_hex_tokens_cut_up_are_never_kept() {
        const HEX: &[u8] = b"0123456789abcdef";
        let mut next = xorshift(0x9e37_79b9_7f4a_7c15);
        let mut tried = 0;
        while tried < 4000 {
            let len = 16 + next(25);
            let t: String = (0..len).map(|_| HEX[next(HEX.len())] as char).collect();
            let digits = t.chars().filter(char::is_ascii_digit).count();
            if digits < 3 || digits == len {
                continue;
            }
            let k = 1 + next(4);
            let loc = format!("src/{}.rs:12", cut_up(&mut next, &t, k));
            assert!(!is_location(&loc), "{loc}");
            tried += 1;
        }
    }

    /// #887 (#914 follow-up): a random value in both cases with a numeral after an `@`,
    /// as an npm scope, a module version, a pre-release, a build or pnpm's version, is
    /// never kept. Seeded.
    #[test]
    fn random_values_after_at_signs_are_never_kept() {
        const B62: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        let mut next = xorshift(0x2545_f491_4f6c_dd1d);
        let mut tried = 0;
        while tried < 2000 {
            let len = 6 + next(19);
            let v: String = (0..len).map(|_| B62[next(B62.len())] as char).collect();
            if !v.chars().any(|c| c.is_ascii_digit())
                || !v.chars().any(|c| c.is_ascii_uppercase())
                || !v.chars().any(|c| c.is_ascii_lowercase())
            {
                continue;
            }
            for loc in [
                format!("x/@{v}/a.js:3"),
                format!("x/name@{v}/a.go:3"),
                format!("x/name@v{v}/a.go:3"),
                format!("x/name@v1.2.3-{v}/a.go:3"),
                format!("x/name@v1.2.3+{v}/a.go:3"),
                format!("x/name@v0.0.0-20240101123456-{v}/a.go:3"),
                format!("x/@babel+core@{v}/a.js:3"),
                format!("x/@{v}+core@1.2.3/a.js:3"),
            ] {
                assert!(!is_location(&loc), "{loc}");
            }
            tried += 1;
        }
    }

    /// #887 (#914 follow-up): module versions: semver with or without `v`, a pre-release
    /// of numbers and words, a Go pseudo-version and Go's `+incompatible`.
    #[test]
    fn module_versions() {
        let commit = ["abcd", "ef12", "3456"].concat();
        for v in [
            "v0.6.0".to_string(),
            "18.2.0".to_string(),
            "v1.2.3-rc.1".to_string(),
            "v24.0.7+incompatible".to_string(),
            format!("v0.0.0-20240101123456-{commit}"),
            format!("v1.2.4-0.20240101123456-{commit}"),
            format!("v2.0.0-beta.1.0.20240101123456-{commit}"),
        ] {
            assert!(module_version(&v), "{v}");
        }
        for v in [
            "v1".to_string(),
            "v1.2".to_string(),
            "v1-x".to_string(),
            "1.2.3+incompatible".to_string(),
            "v1.2.3+build".to_string(),
            "v1.2.3-".to_string(),
            "v1.2.3-RC".to_string(),
            format!("v0.0.0-20240101123456-{}", &commit[1..]),
            format!("v0.0.0-2024010112345-{commit}"),
            format!("v0.0.0-20240101123456-{}", commit.to_uppercase()),
        ] {
            assert!(!module_version(&v), "{v}");
        }
    }

    /// #887 (#923 follow-up): what a version or chip may hold is bounded. A Go
    /// pseudo-version's time is a real UTC time from 2009 to 2099; a pre-release has at
    /// most four ids; a version directory has a version's numbers ([`version_dir`]); a
    /// chip name is two letters and four numerals, the whole part.
    #[test]
    fn versions_and_chips_hold_only_their_own_shapes() {
        let commit = ["9f86", "d081", "884c"].concat();
        let pseudo = |t: &str| format!("v0.0.0-{t}-{commit}");
        let t = |s: &[&str]| s.concat();
        for time in [
            t(&["2024", "0229", "235959"]),
            t(&["2009", "1110", "000000"]),
            t(&["2099", "1231", "235959"]),
            t(&["2023", "0430", "120000"]),
        ] {
            assert!(module_version(&pseudo(&time)), "{time}");
        }
        for time in [
            t(&["2023", "0229", "120000"]),
            t(&["2100", "0229", "120000"]),
            t(&["2008", "1231", "235959"]),
            t(&["2100", "0101", "000000"]),
            t(&["2024", "1301", "000000"]),
            t(&["2024", "0001", "000000"]),
            t(&["2024", "0100", "000000"]),
            t(&["2024", "0431", "000000"]),
            t(&["2024", "0101", "240000"]),
            t(&["2024", "0101", "006000"]),
            t(&["2024", "0101", "000060"]),
            "9".repeat(14),
        ] {
            assert!(!module_version(&pseudo(&time)), "{time}");
        }
        let ids = |n: usize| {
            (0..n)
                .map(|i| ["rc", "7"][i % 2])
                .collect::<Vec<_>>()
                .join(".")
        };
        for v in [
            "1.0.0-alpha.1.next".to_string(),
            format!("1.2.3-{}", ids(4)),
            format!("v1.2.3-pre.0.{}-{commit}", t(&["2024", "0101", "123456"])),
        ] {
            assert!(module_version(&v), "{v}");
        }
        for v in [
            format!("1.2.3-{}", ids(5)),
            format!(
                "v1.2.3-pre.1.0.2.{}-{commit}",
                t(&["2024", "0101", "123456"])
            ),
        ] {
            assert!(!module_version(&v), "{v}");
        }
        for v in [
            &["14.38.", "33130"][..],
            &["10.0.", "22621.0"],
            &["3.", "28.1"],
            &["2023.", "2.1"],
            &["8.0.", "100"],
            &["120.0.", "6099.109"],
            &["17.8.", "34330.188"],
            &["233.", "13135.103"],
            &["22631.", "2861"],
        ] {
            assert!(version_dir(&t(v)), "{}", t(v));
        }
        for v in [
            &["482913", ".551902"][..],
            &["4111.1111.", "1111.1111"],
            &["18.90195.", "1.341"],
            &["12345.", "6.7"],
            &["1.2.", "12345678"],
            &["120.1.", "6099.109"],
            &["233.", "03135.103"],
            &["22631.", "28611"],
        ] {
            assert!(!version_dir(&t(v)), "{}", t(v));
        }
        let chip = |s: &[&str]| identifier_like(&s.concat(), true);
        assert!(chip(&["wm", "8994"]));
        assert!(chip(&["af", "9035"]));
        assert!(chip(&["gt"]) && chip(&["dvb-usb-v2"]));
        assert!(chip(&["wm", "8994-regulator"]) && chip(&["af", "9013_priv"]));
        assert!(chip(&["gpio-", "wm", "8994"]));
        for no in [
            &["af", "466"][..],
            &["wm", "40621"],
            &["af"],
            &["wm", "8994", "-x"],
            &["x-", "af", "9035"],
            &["gt", "506"],
            &["nn", "2271"],
            &["wm", "8994-ab"],
            &["af", "9013-priv-x"],
            &["wm", "8994-k7f2"],
        ] {
            assert!(!chip(no), "{}", no.concat());
        }
        let v = ["4829", "13.55", "1902"].concat();
        assert!(!is_location(&format!("otp/{v}/a.rs:1")));
    }
}
