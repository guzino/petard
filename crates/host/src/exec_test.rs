// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Structured `exec_test` requests: strict argv tokens, per-toolchain command lines, and
//! test summary parsing. Every command is an argv array for `Command::new`; nothing is
//! ever handed to a shell.

use anyhow::{bail, Result};
use serde_json::Value;

pub const MAX_LIST_ITEMS: usize = 16;
pub const MAX_TOKEN_CHARS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestKind {
    Test,
    Fmt,
    Clippy,
    Check,
}

impl TestKind {
    pub fn parse(raw: Option<&str>) -> Result<Self> {
        match raw.unwrap_or("test") {
            "" | "test" => Ok(Self::Test),
            "fmt" => Ok(Self::Fmt),
            "clippy" => Ok(Self::Clippy),
            "check" => Ok(Self::Check),
            other => bail!("kind must be test|fmt|clippy|check (got {other:?})"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Test => "test",
            Self::Fmt => "fmt",
            Self::Clippy => "clippy",
            Self::Check => "check",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetScope {
    Default,
    Lib,
    Bins,
    AllTargets,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestRequest {
    pub kind: TestKind,
    pub targets: TargetScope,
    pub package: Option<String>,
    pub filter: Option<String>,
    pub skip: Vec<String>,
    pub features: Vec<String>,
    pub locked: bool,
    pub nocapture: bool,
    pub no_default_features: bool,
    pub deny_warnings: bool,
    /// Single-file Rust (no Cargo.toml): the `.rs` file to test, format, or check.
    pub source: Option<String>,
}

fn allowed_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.' | '/' | '+' | '@')
}

/// One argv token from the model: a package, filter, skip name, feature, or path. Rejects
/// anything that could be read as a flag, escape the project, or mean something to a shell.
pub fn validate_token(field: &str, s: &str) -> Result<()> {
    if s.is_empty() {
        bail!("{field} must not be empty");
    }
    if s.chars().count() > MAX_TOKEN_CHARS {
        bail!("{field} is longer than {MAX_TOKEN_CHARS} characters");
    }
    if s.starts_with('-') {
        bail!("{field} must not start with '-' (got {s:?})");
    }
    if s.contains("..") {
        bail!("{field} must not contain '..' (got {s:?})");
    }
    if let Some(c) = s.chars().find(|c| !allowed_char(*c)) {
        bail!("{field} contains {c:?}; allowed characters are letters, digits and _ - : . / + @");
    }
    Ok(())
}

fn opt_bool(args: &Value, key: &str, default: bool) -> Result<bool> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => bail!("{key} must be a boolean"),
    }
}

pub fn opt_token(args: &Value, key: &str) -> Result<Option<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            validate_token(key, s)?;
            Ok(Some(s.clone()))
        }
        Some(_) => bail!("{key} must be a string"),
    }
}

pub fn token_list(args: &Value, key: &str) -> Result<Vec<String>> {
    let items = match args.get(key) {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => bail!("{key} must be an array of strings"),
    };
    if items.len() > MAX_LIST_ITEMS {
        bail!("{key} has {} entries (max {MAX_LIST_ITEMS})", items.len());
    }
    items
        .iter()
        .map(|item| match item {
            Value::String(s) => validate_token(key, s).map(|_| s.clone()),
            _ => bail!("{key} must be an array of strings"),
        })
        .collect()
}

pub fn parse_request(args: &Value) -> Result<TestRequest> {
    if !(args.is_object() || args.is_null()) {
        bail!("exec_test arguments must be an object");
    }
    let kind = TestKind::parse(match args.get("kind") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => bail!("kind must be a string"),
    })?;
    let lib = opt_bool(args, "lib", false)?;
    let bins = opt_bool(args, "bins", false)?;
    let all_targets = opt_bool(args, "all_targets", false)?;
    let targets = match (lib, bins, all_targets) {
        (false, false, false) => TargetScope::Default,
        (true, false, false) => TargetScope::Lib,
        (false, true, false) => TargetScope::Bins,
        (false, false, true) => TargetScope::AllTargets,
        _ => bail!("pick at most one of lib, bins, all_targets"),
    };
    let req = TestRequest {
        kind,
        targets,
        package: opt_token(args, "package")?,
        filter: opt_token(args, "filter")?,
        skip: token_list(args, "skip")?,
        features: token_list(args, "features")?,
        locked: opt_bool(args, "locked", false)?,
        nocapture: opt_bool(args, "nocapture", false)?,
        no_default_features: opt_bool(args, "no_default_features", false)?,
        deny_warnings: opt_bool(args, "deny_warnings", true)?,
        source: opt_token(args, "source")?,
    };
    if kind != TestKind::Test && (req.filter.is_some() || !req.skip.is_empty() || req.nocapture) {
        bail!("filter, skip and nocapture only apply to kind=test");
    }
    if kind == TestKind::Fmt
        && (targets != TargetScope::Default
            || !req.features.is_empty()
            || req.no_default_features
            || req.locked)
    {
        bail!("kind=fmt takes no target, feature or locked options");
    }
    Ok(req)
}

/// Shared Cargo selection flags, in the order Cargo documents them.
pub fn cargo_selection_args(
    locked: bool,
    package: Option<&str>,
    targets: TargetScope,
    no_default_features: bool,
    features: &[String],
) -> Vec<String> {
    let mut v = Vec::new();
    if locked {
        v.push("--locked".to_string());
    }
    if let Some(p) = package {
        v.push("-p".to_string());
        v.push(p.to_string());
    }
    match targets {
        TargetScope::Default => {}
        TargetScope::Lib => v.push("--lib".to_string()),
        TargetScope::Bins => v.push("--bins".to_string()),
        TargetScope::AllTargets => v.push("--all-targets".to_string()),
    }
    if no_default_features {
        v.push("--no-default-features".to_string());
    }
    if !features.is_empty() {
        v.push("--features".to_string());
        v.push(features.join(","));
    }
    v
}

/// Arguments after `--` for a libtest binary (Cargo or a single-file `rustc --test` build).
pub fn libtest_args(req: &TestRequest) -> Vec<String> {
    let mut v = Vec::new();
    for s in &req.skip {
        v.push("--skip".to_string());
        v.push(s.clone());
    }
    if req.nocapture {
        v.push("--nocapture".to_string());
    }
    v
}

/// Full argv for a Cargo project, starting with `cargo`.
pub fn cargo_argv(req: &TestRequest) -> Vec<String> {
    let mut v = vec!["cargo".to_string(), req.kind.as_str().to_string()];
    if req.kind == TestKind::Fmt {
        match &req.package {
            Some(p) => v.extend(["-p".to_string(), p.clone()]),
            None => v.push("--all".to_string()),
        }
        v.extend(["--".to_string(), "--check".to_string()]);
        return v;
    }
    v.extend(cargo_selection_args(
        req.locked,
        req.package.as_deref(),
        req.targets,
        req.no_default_features,
        &req.features,
    ));
    match req.kind {
        TestKind::Test => {
            if let Some(f) = &req.filter {
                v.push(f.clone());
            }
            let rest = libtest_args(req);
            if !rest.is_empty() {
                v.push("--".to_string());
                v.extend(rest);
            }
        }
        TestKind::Clippy if req.deny_warnings => {
            v.extend(["--".to_string(), "-D".to_string(), "warnings".to_string()]);
        }
        _ => {}
    }
    v
}

/// Python and Node accept only kind=test and a filter.
pub fn reject_cargo_only(req: &TestRequest, toolchain: &str) -> Result<()> {
    if req.kind != TestKind::Test {
        bail!(
            "{toolchain} supports kind=test only (got {})",
            req.kind.as_str()
        );
    }
    if req.targets != TargetScope::Default
        || req.package.is_some()
        || !req.skip.is_empty()
        || !req.features.is_empty()
        || req.no_default_features
        || req.locked
        || req.nocapture
    {
        bail!("{toolchain} exec_test takes only kind and filter");
    }
    Ok(())
}

pub fn python_argv(req: &TestRequest) -> Vec<String> {
    let mut v = vec![
        "python3".to_string(),
        "-m".to_string(),
        "unittest".to_string(),
    ];
    match &req.filter {
        Some(f) => v.push(f.clone()),
        None => v.push("discover".to_string()),
    }
    v
}

pub fn node_argv(req: &TestRequest) -> Vec<String> {
    let mut v = vec!["node".to_string(), "--test".to_string()];
    if let Some(f) = &req.filter {
        v.push(format!("--test-name-pattern={f}"));
    }
    v
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TestSummary {
    pub passed: Option<u32>,
    pub failed: Option<u32>,
    pub ignored: Option<u32>,
    pub summary: String,
    pub first_failure: Option<String>,
}

fn count_before(part: &str, word: &str) -> Option<u32> {
    let mut it = part.split_whitespace();
    let n = it.next()?.parse().ok()?;
    (it.next()? == word).then_some(n)
}

/// Sums every libtest `test result:` line (Cargo prints one per unit, integration and doc
/// test binary) and names the first failing test or compiler error.
pub fn parse_cargo_summary(output: &str) -> TestSummary {
    let (mut passed, mut failed, mut ignored) = (0u32, 0u32, 0u32);
    let mut suites = 0u32;
    let mut any_failed = false;
    for line in output.lines() {
        let Some(rest) = line.trim().strip_prefix("test result: ") else {
            continue;
        };
        let Some((status, counts)) = rest.split_once('.') else {
            continue;
        };
        suites += 1;
        any_failed |= status.trim() != "ok";
        for part in counts.split(';') {
            if let Some(n) = count_before(part, "passed") {
                passed = passed.saturating_add(n);
            } else if let Some(n) = count_before(part, "failed") {
                failed = failed.saturating_add(n);
            } else if let Some(n) = count_before(part, "ignored") {
                ignored = ignored.saturating_add(n);
            }
        }
    }
    let first_failure = first_problem(output);
    if suites == 0 {
        return TestSummary {
            first_failure,
            ..TestSummary::default()
        };
    }
    let status = if any_failed || failed > 0 {
        "FAILED"
    } else {
        "ok"
    };
    let mut summary = format!("{status}. {passed} passed; {failed} failed; {ignored} ignored");
    if suites > 1 {
        summary.push_str(&format!(" ({suites} test suites)"));
    }
    TestSummary {
        passed: Some(passed),
        failed: Some(failed),
        ignored: Some(ignored),
        summary,
        first_failure,
    }
}

/// 8-bit CSI, the one-character form of `ESC [`.
const CSI_8BIT: char = '\u{9b}';
/// 8-bit String Terminator, the one-character form of `ESC \`.
const ST_8BIT: char = '\u{9c}';
/// 8-bit OSC, the one-character form of `ESC ]`.
const OSC_8BIT: char = '\u{9d}';
/// 8-bit DCS, SOS, PM and APC, the one-character forms of `ESC P` / `ESC X` / `ESC ^` /
/// `ESC _`.
const DCS_8BIT: char = '\u{90}';
const SOS_8BIT: char = '\u{98}';
const PM_8BIT: char = '\u{9e}';
const APC_8BIT: char = '\u{9f}';
/// Every character that can start an escape sequence `strip_ansi` drops, plus a lone 8-bit
/// ST.
const ESCAPE_STARTS: [char; 8] = [
    '\x1b', CSI_8BIT, OSC_8BIT, DCS_8BIT, SOS_8BIT, PM_8BIT, APC_8BIT, ST_8BIT,
];

/// Drops ANSI escape sequences, so the summary parsers still match when the environment
/// forces colour (`CARGO_TERM_COLOR=always`, `FORCE_COLOR`) or hyperlinks:
/// - CSI, `ESC [` or 8-bit U+009B: parameter / intermediate bytes, then one final byte.
/// - OSC, `ESC ]` or 8-bit U+009D (such as OSC 8 hyperlinks): everything up to BEL or ST
///   (`ESC \` or U+009C).
/// - DCS, SOS, PM and APC, `ESC P` / `ESC X` / `ESC ^` / `ESC _` or 8-bit U+0090 / U+0098 /
///   U+009E / U+009F: everything up to ST.
/// - Charset designation, `ESC (` / `ESC )`, plus the one character after it.
/// - Any other `ESC` plus a final byte (0x40..=0x7E), such as `ESC M`.
/// - A lone 8-bit ST (U+009C) outside a control string, like a lone `ESC \`.
///
/// A malformed escape drops only what it already matched: the character that breaks it is
/// kept, and a newline (with the CR of a CRLF) is never dropped, so a stray ESC cannot join
/// two lines.
pub fn strip_ansi(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.contains(ESCAPE_STARTS) {
        return std::borrow::Cow::Borrowed(s);
    }
    let is_final = |c: char| ('\x40'..='\x7e').contains(&c);
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        let csi = match c {
            CSI_8BIT => true,
            // A lone ST: no control string is open, so there is nothing more to skip.
            ST_8BIT => false,
            OSC_8BIT => {
                skip_control_string(&mut chars, true);
                false
            }
            DCS_8BIT | SOS_8BIT | PM_8BIT | APC_8BIT => {
                skip_control_string(&mut chars, false);
                false
            }
            '\x1b' => match chars.peek() {
                Some('[') => {
                    chars.next();
                    true
                }
                Some(']') => {
                    chars.next();
                    skip_control_string(&mut chars, true);
                    false
                }
                // DCS, SOS, PM, APC: a payload up to ST, like OSC (but BEL does not end
                // one). Checked before the two-byte `ESC` + final byte case below.
                Some('P' | 'X' | '^' | '_') => {
                    chars.next();
                    skip_control_string(&mut chars, false);
                    false
                }
                Some('(' | ')') => {
                    chars.next();
                    if chars
                        .peek()
                        .is_some_and(|&c| !matches!(c, '\n' | '\r' | '\x1b'))
                    {
                        chars.next();
                    }
                    false
                }
                Some(&c) if is_final(c) => {
                    chars.next();
                    false
                }
                // A lone ESC: drop it and keep whatever follows.
                _ => false,
            },
            _ => {
                out.push(c);
                continue;
            }
        };
        if csi {
            // Parameter (0x30..=0x3F) and intermediate (0x20..=0x2F) bytes, then one final
            // byte. Anything else ends a malformed sequence and is kept.
            //
            // A CSI with no parameters takes the next letter as its final byte, so a stray
            // `ESC [` before text eats one letter (`ESC [test` becomes `est`). That is
            // kept on purpose: `ESC [m` and `ESC [K` are real parameterless sequences and
            // look the same, and a real CSI always ends in a final byte.
            while let Some(&c) = chars.peek() {
                if ('\x20'..='\x3f').contains(&c) {
                    chars.next();
                } else {
                    if is_final(c) {
                        chars.next();
                    }
                    break;
                }
            }
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Skips a control string's payload (OSC, DCS, SOS, PM, APC) after its introducer, up to and
/// including ST (`ESC \` or U+009C), or BEL as well when `bel_ends` (OSC only). A newline
/// ends a malformed one early and is kept, with the CR of a CRLF; any other ESC, or an 8-bit
/// introducer, ends it and starts the next escape.
fn skip_control_string(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, bel_ends: bool) {
    while let Some(&c) = chars.peek() {
        match c {
            '\n' => break,
            '\r' => {
                let mut ahead = chars.clone();
                ahead.next();
                if ahead.peek() == Some(&'\n') {
                    break;
                }
                chars.next();
            }
            ST_8BIT => {
                chars.next();
                break;
            }
            '\x07' if bel_ends => {
                chars.next();
                break;
            }
            '\x1b' => {
                let mut ahead = chars.clone();
                ahead.next();
                if ahead.peek() == Some(&'\\') {
                    *chars = ahead;
                    chars.next();
                }
                break;
            }
            c if ESCAPE_STARTS.contains(&c) => break,
            _ => {
                chars.next();
            }
        }
    }
}

/// First failing libtest name, else the first compiler / clippy error, else a rustfmt diff.
pub fn first_problem(output: &str) -> Option<String> {
    let failed_test = output.lines().find_map(|l| {
        let l = l.trim();
        l.strip_prefix("test ")
            .and_then(|r| r.strip_suffix(" ... FAILED"))
            .map(str::to_string)
    });
    failed_test
        .or_else(|| {
            output
                .lines()
                .map(str::trim)
                .find(|l| l.starts_with("error[") || l.starts_with("error:"))
                .map(str::to_string)
        })
        .or_else(|| {
            output
                .lines()
                .map(str::trim)
                .find(|l| l.starts_with("Diff in "))
                .map(str::to_string)
        })
}

/// `python3 -m unittest`: `Ran N tests` then `OK (skipped=1)` or `FAILED (failures=1, ...)`.
pub fn parse_unittest_summary(output: &str) -> TestSummary {
    let ran = output.lines().find_map(|l| {
        l.trim()
            .strip_prefix("Ran ")
            .and_then(|r| r.split_whitespace().next())
            .and_then(|n| n.parse::<u32>().ok())
    });
    let first_failure = output.lines().find_map(|l| {
        let l = l.trim();
        l.strip_prefix("FAIL: ")
            .or_else(|| l.strip_prefix("ERROR: "))
            .map(str::to_string)
    });
    let Some(ran) = ran else {
        return TestSummary {
            first_failure,
            ..TestSummary::default()
        };
    };
    let verdict = output
        .lines()
        .map(str::trim)
        .find(|l| *l == "OK" || l.starts_with("OK (") || l.starts_with("FAILED"))
        .unwrap_or("");
    let field = |name: &str| -> u32 {
        verdict
            .split(['(', ')', ','])
            .filter_map(|p| p.trim().strip_prefix(name)?.strip_prefix('='))
            .find_map(|n| n.parse().ok())
            .unwrap_or(0)
    };
    let failed = field("failures").saturating_add(field("errors"));
    let ignored = field("skipped");
    let passed = ran.saturating_sub(failed).saturating_sub(ignored);
    TestSummary {
        passed: Some(passed),
        failed: Some(failed),
        ignored: Some(ignored),
        summary: format!("Ran {ran} tests: {passed} passed; {failed} failed; {ignored} skipped"),
        first_failure,
    }
}

/// `node --test`: TAP `# pass N` / `# fail N` / `# skipped N` (the spec reporter prints the same
/// words behind an info glyph).
pub fn parse_node_summary(output: &str) -> TestSummary {
    let mut found = false;
    let (mut passed, mut failed, mut ignored) = (0u32, 0u32, 0u32);
    for line in output.lines() {
        let l = line.trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
        let mut it = l.split_whitespace();
        let (Some(word), Some(n), None) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        let Ok(n) = n.parse::<u32>() else {
            continue;
        };
        match word {
            "pass" => passed = n,
            "fail" => failed = n,
            "skipped" => ignored = n,
            _ => continue,
        }
        found = true;
    }
    let first_failure = output.lines().find_map(|l| {
        let l = l.trim();
        l.strip_prefix("not ok ")
            .and_then(|r| r.split_once(" - "))
            .map(|(_, name)| name.to_string())
    });
    if !found {
        return TestSummary {
            first_failure,
            ..TestSummary::default()
        };
    }
    TestSummary {
        passed: Some(passed),
        failed: Some(failed),
        ignored: Some(ignored),
        summary: format!("{passed} passed; {failed} failed; {ignored} skipped"),
        first_failure,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn req(args: Value) -> TestRequest {
        parse_request(&args).unwrap()
    }

    fn err(args: Value) -> String {
        parse_request(&args).unwrap_err().to_string()
    }

    #[test]
    fn tokens_that_could_inject_flags_or_shell_syntax_are_rejected() {
        for bad in [
            "--config",
            "-Zunstable-options",
            "; rm -rf /",
            "a;b",
            "a|b",
            "a&b",
            "$(id)",
            "`id`",
            "a b",
            "a\tb",
            "a\nb",
            "nul\0byte",
            "../outside",
            "a/../b",
            "x>y",
            "x<y",
            "*",
            "q?",
            "'quoted'",
            "\"quoted\"",
            "back\\slash",
            "a,b",
            "",
        ] {
            assert!(validate_token("filter", bad).is_err(), "{bad:?} accepted");
        }
        let long = "a".repeat(MAX_TOKEN_CHARS + 1);
        assert!(validate_token("filter", &long).is_err());
        for good in [
            "modules::wake",
            "bitkitcore",
            "serde/derive",
            "tokio-util",
            "name@1.2.3",
            "c++",
            "tests/unit.rs",
            "a.b_c",
        ] {
            validate_token("filter", good).unwrap();
        }
        validate_token("filter", &"a".repeat(MAX_TOKEN_CHARS)).unwrap();
    }

    #[test]
    fn request_fields_are_type_checked_and_bounded() {
        assert!(err(json!({ "kind": "bench" })).contains("kind must be"));
        assert!(err(json!({ "kind": 3 })).contains("kind must be a string"));
        assert!(err(json!({ "package": 5 })).contains("package must be a string"));
        assert!(err(json!({ "skip": "one" })).contains("array of strings"));
        assert!(err(json!({ "skip": [1] })).contains("array of strings"));
        assert!(err(json!({ "features": ["--all-features"] })).contains("'-'"));
        let too_many: Vec<String> = (0..=MAX_LIST_ITEMS).map(|i| format!("t{i}")).collect();
        assert!(err(json!({ "skip": too_many })).contains("max 16"));
        assert!(err(json!({ "features": too_many })).contains("max 16"));
        let ok: Vec<String> = (0..MAX_LIST_ITEMS).map(|i| format!("t{i}")).collect();
        assert_eq!(req(json!({ "skip": ok })).skip.len(), MAX_LIST_ITEMS);
        assert!(err(json!({ "lib": true, "all_targets": true })).contains("at most one"));
        assert!(err(json!({ "lib": "yes" })).contains("boolean"));
        assert!(err(json!({ "kind": "clippy", "filter": "x" })).contains("only apply"));
        assert!(err(json!({ "kind": "fmt", "lib": true })).contains("kind=fmt"));
        assert!(err(json!([1, 2])).contains("must be an object"));
    }

    #[test]
    fn cargo_command_lines_match_the_plan() {
        let test = req(json!({
            "lib": true,
            "package": "bitkitcore",
            "filter": "modules::wake",
            "skip": ["modules::blocktank"],
            "locked": true,
            "nocapture": true,
            "features": ["a", "b/c"],
            "no_default_features": true
        }));
        assert_eq!(
            cargo_argv(&test).join(" "),
            "cargo test --locked -p bitkitcore --lib --no-default-features --features a,b/c \
             modules::wake -- --skip modules::blocktank --nocapture"
        );
        assert_eq!(cargo_argv(&req(json!({}))).join(" "), "cargo test");
        assert_eq!(
            cargo_argv(&req(json!({ "kind": "fmt" }))).join(" "),
            "cargo fmt --all -- --check"
        );
        assert_eq!(
            cargo_argv(&req(json!({ "kind": "fmt", "package": "core" }))).join(" "),
            "cargo fmt -p core -- --check"
        );
        assert_eq!(
            cargo_argv(&req(json!({ "kind": "clippy", "all_targets": true }))).join(" "),
            "cargo clippy --all-targets -- -D warnings"
        );
        assert_eq!(
            cargo_argv(&req(json!({ "kind": "clippy", "deny_warnings": false }))).join(" "),
            "cargo clippy"
        );
        assert_eq!(
            cargo_argv(&req(
                json!({ "kind": "check", "lib": true, "locked": true })
            ))
            .join(" "),
            "cargo check --locked --lib"
        );
    }

    #[test]
    fn python_and_node_take_only_a_filter() {
        let r = req(json!({ "filter": "tests.test_math" }));
        assert_eq!(
            python_argv(&r).join(" "),
            "python3 -m unittest tests.test_math"
        );
        assert_eq!(
            python_argv(&req(json!({}))).join(" "),
            "python3 -m unittest discover"
        );
        assert_eq!(
            node_argv(&r).join(" "),
            "node --test --test-name-pattern=tests.test_math"
        );
        reject_cargo_only(&r, "python3").unwrap();
        assert!(reject_cargo_only(&req(json!({ "kind": "fmt" })), "node22").is_err());
        assert!(reject_cargo_only(&req(json!({ "lib": true })), "node22").is_err());
    }

    #[test]
    fn cargo_summary_sums_every_test_binary() {
        let out = "\
running 3 tests
test a ... ok
test b ... ignored
test c ... ok

test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s

running 2 tests
test it::one ... ok
test it::two ... FAILED

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
";
        let s = parse_cargo_summary(out);
        assert_eq!((s.passed, s.failed, s.ignored), (Some(3), Some(1), Some(1)));
        assert_eq!(
            s.summary,
            "FAILED. 3 passed; 1 failed; 1 ignored (2 test suites)"
        );
        assert_eq!(s.first_failure.as_deref(), Some("it::two"));

        let one = parse_cargo_summary(
            "test result: ok. 42 passed; 0 failed; 3 ignored; 0 measured; 0 filtered out",
        );
        assert_eq!(one.summary, "ok. 42 passed; 0 failed; 3 ignored");
        assert_eq!(one.first_failure, None);

        let compile = parse_cargo_summary(
            "   Compiling demo v0.1.0\nerror[E0425]: cannot find value `x` in this scope\n\
             error: could not compile `demo`\n",
        );
        assert_eq!((compile.passed, compile.summary.as_str()), (None, ""));
        assert_eq!(
            compile.first_failure.as_deref(),
            Some("error[E0425]: cannot find value `x` in this scope")
        );
        assert_eq!(
            first_problem("Diff in /w/src/lib.rs at line 1:\n-fn a(){}\n").as_deref(),
            Some("Diff in /w/src/lib.rs at line 1:")
        );

        // Forced colour (CARGO_TERM_COLOR=always): the same output wrapped in SGR codes.
        let coloured = "test it::two ... \x1b[31mFAILED\x1b[0m\n\n\
             test result: \x1b[31mFAILED\x1b[0m. 1 passed; 1 failed; 0 ignored; 0 measured\n\
             \x1b[1m\x1b[91merror[E0425]\x1b[0m\x1b[1m: cannot find value `x`\x1b[0m\n";
        let plain = "test it::two ... FAILED\n\n\
             test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured\n\
             error[E0425]: cannot find value `x`\n";
        assert_eq!(strip_ansi(coloured), plain);
        assert!(matches!(strip_ansi(plain), std::borrow::Cow::Borrowed(_)));
        assert_eq!(strip_ansi("a\x1bMb\x1b"), "ab");
        let s = parse_cargo_summary(&strip_ansi(coloured));
        assert_eq!((s.passed, s.failed), (Some(1), Some(1)));
        assert_eq!(s.first_failure.as_deref(), Some("it::two"));
        assert_eq!(
            first_problem(&strip_ansi(
                "\x1b[1m\x1b[91merror[E0425]\x1b[0m\x1b[1m: cannot find value `x`\x1b[0m\n"
            ))
            .as_deref(),
            Some("error[E0425]: cannot find value `x`")
        );
    }

    #[test]
    fn strip_ansi_never_joins_lines() {
        // A lone ESC before a newline keeps the line break (it used to eat the `\n`).
        let out = "test it::two ... FAILED\x1b\ntest result: FAILED. 0 passed; 1 failed; \
                   0 ignored\n";
        let stripped = strip_ansi(out);
        assert_eq!(
            stripped,
            "test it::two ... FAILED\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\n"
        );
        assert_eq!(parse_cargo_summary(&stripped).failed, Some(1));
        assert_eq!(strip_ansi("a\x1b\nb"), "a\nb");
        assert_eq!(strip_ansi("a\x1b(\nb"), "a\nb");
        assert_eq!(strip_ansi("a\x1b[1;\nb"), "a\nb");
        assert_eq!(strip_ansi("a\x1b]8;;url\nb"), "a\nb");
        // ESC + a final byte (0x40..=0x7E) is one escape; any other byte is kept.
        assert_eq!(strip_ansi("a\x1bMb\x1b=c\x1b"), "ab=c");
        assert_eq!(strip_ansi("a\x1b1b"), "a1b");
        assert_eq!(strip_ansi("a\x1b\x1b[0mb"), "ab");
        // Charset designation: `ESC (` / `ESC )` and one more character.
        assert_eq!(strip_ansi("a\x1b(Bb\x1b)0c"), "abc");
    }

    #[test]
    fn strip_ansi_drops_dcs_sos_pm_apc_payloads() {
        // Each payload runs to ST, either `ESC \` or the 8-bit U+009C.
        assert_eq!(strip_ansi("a\x1bP1$r0m\x1b\\b"), "ab");
        assert_eq!(strip_ansi("a\x1bXsos\u{9c}b"), "ab");
        assert_eq!(strip_ansi("a\x1b^pm\x1b\\b"), "ab");
        assert_eq!(strip_ansi("a\x1b_Gi=1;AAAA\x1b\\b"), "ab");
        // BEL ends only an OSC: in a DCS it is part of the payload.
        assert_eq!(strip_ansi("a\x1bPx\x07y\x1b\\b"), "ab");
        // An unterminated one stops at the newline, which is kept, and never joins lines.
        assert_eq!(strip_ansi("a\x1b_payload\nb"), "a\nb");
        assert_eq!(
            strip_ansi("a\x1bPq#0\ntest result: ok"),
            "a\ntest result: ok"
        );
        // Another ESC ends a malformed one and starts the next escape.
        assert_eq!(strip_ansi("a\x1bPjunk\x1b[31mb\x1b[0m"), "ab");
        assert_eq!(strip_ansi("a\x1b_x"), "a");
    }

    /// #672: the 8-bit introducers U+0090 (DCS), U+0098 (SOS), U+009D (OSC), U+009E (PM)
    /// and U+009F (APC) work like their `ESC` forms, with the same terminators.
    #[test]
    fn strip_ansi_drops_8bit_control_strings() {
        assert_eq!(strip_ansi("a\u{90}1$r0m\x1b\\b"), "ab");
        assert_eq!(strip_ansi("a\u{98}sos\u{9c}b"), "ab");
        assert_eq!(strip_ansi("a\u{9e}pm\x1b\\b"), "ab");
        assert_eq!(strip_ansi("a\u{9f}Gi=1;AAAA\u{9c}b"), "ab");
        assert_eq!(
            strip_ansi("see \u{9d}8;;https://x.test\u{9c}docs\u{9d}8;;\x07 here"),
            "see docs here"
        );
        // BEL ends only the OSC.
        assert_eq!(strip_ansi("a\u{90}x\x07y\u{9c}b"), "ab");
        // Unterminated: stops at the newline, or at the next escape.
        assert_eq!(strip_ansi("a\u{9f}payload\nb"), "a\nb");
        assert_eq!(strip_ansi("a\u{9d}0;title\u{9b}31mok"), "aok");
        // The fast path does not skip a string whose only escape is 8-bit.
        for intro in ['\u{90}', '\u{98}', '\u{9d}', '\u{9e}', '\u{9f}'] {
            let s = format!("ok{intro}payload\u{9c}");
            assert_eq!(strip_ansi(&s), "ok", "introducer U+{:04X}", intro as u32);
        }
    }

    /// #684: a lone 8-bit ST (U+009C) outside a control string is dropped, like a lone
    /// `ESC \`; text around it, and a line break after it, are kept.
    #[test]
    fn strip_ansi_drops_a_lone_8bit_st() {
        assert_eq!(strip_ansi("ok\u{9c}"), "ok");
        assert_eq!(strip_ansi("a\u{9c}b\x1b\\c"), "abc");
        assert_eq!(
            strip_ansi("\u{9c}\u{9c}test result: ok\u{9c}\n"),
            "test result: ok\n"
        );
        assert_eq!(strip_ansi("a\u{9c}\r\nb"), "a\r\nb");
        // After a terminated control string, a second ST is lone too.
        assert_eq!(strip_ansi("a\u{9d}0;t\u{9c}\u{9c}b"), "ab");
        assert_eq!(strip_ansi("a\x1bPx\x1b\\\u{9c}b"), "ab");
        // It ends a CSI as a malformed one, then goes too.
        assert_eq!(strip_ansi("a\x1b[31\u{9c}b"), "ab");
        // Next to a C1 control it does not start, nothing else is touched.
        assert_eq!(strip_ansi("a\u{9a}\u{9c}\u{9a}b"), "a\u{9a}\u{9a}b");
    }

    /// #672: a control string cut short by a line break keeps the whole CRLF.
    #[test]
    fn strip_ansi_keeps_crlf_after_a_malformed_control_string() {
        assert_eq!(strip_ansi("a\x1bPx\r\nb"), "a\r\nb");
        assert_eq!(strip_ansi("a\x1b]0;t\r\nb"), "a\r\nb");
        assert_eq!(strip_ansi("a\u{9f}x\r\nb"), "a\r\nb");
        assert_eq!(strip_ansi("a\x1b(\r\nb"), "a\r\nb");
        // A CR not followed by LF is still payload.
        assert_eq!(strip_ansi("a\x1bPx\ry\x1b\\b"), "ab");
    }

    /// A CSI with no parameters takes the next character as its final byte when that is a
    /// letter: `ESC [m` is a real SGR reset, so a stray `ESC [` before text eats a letter.
    #[test]
    fn strip_ansi_bare_csi_takes_the_next_letter_as_final() {
        assert_eq!(strip_ansi("\x1b[test result"), "est result");
        assert_eq!(strip_ansi("a\x1b[mb"), "ab");
        assert_eq!(strip_ansi("\u{9b}Kok"), "ok");
        // A character that cannot be a final byte is kept.
        assert_eq!(strip_ansi("a\x1b[\u{e9}b"), "a\u{e9}b");
    }

    #[test]
    fn strip_ansi_drops_osc_and_8bit_csi() {
        // OSC 8 hyperlinks, terminated by ST (`ESC \`) or BEL.
        assert_eq!(
            strip_ansi("see \x1b]8;;https://x.test/a\x1b\\docs\x1b]8;;\x1b\\ here"),
            "see docs here"
        );
        assert_eq!(
            strip_ansi("\x1b]8;;file:///w/src/lib.rs\x07src/lib.rs\x1b]8;;\x07:3"),
            "src/lib.rs:3"
        );
        assert_eq!(strip_ansi("\x1b]0;title\u{9c}ok"), "ok");
        // An unterminated OSC ends at the next escape, which is still stripped.
        assert_eq!(strip_ansi("\x1b]0;title\x1b[31mok\x1b[0m"), "ok");
        // 8-bit CSI (U+009B).
        assert_eq!(strip_ansi("\u{9b}31mFAILED\u{9b}0m."), "FAILED.");
        let out = "test it::two ... \u{9b}31mFAILED\u{9b}0m\n\
                   test result: \x1b]8;;https://x.test\x1b\\FAILED\x1b]8;;\x1b\\. \
                   1 passed; 1 failed; 0 ignored\n";
        let s = parse_cargo_summary(&strip_ansi(out));
        assert_eq!((s.passed, s.failed), (Some(1), Some(1)));
        assert_eq!(s.first_failure.as_deref(), Some("it::two"));
    }

    #[test]
    fn smoke_script_checks_and_injections_match_the_validator() {
        let script = include_str!("../../../examples/smoke_toolchain_rust.py");
        for needle in [
            "/api/host/exec_test",
            "\"/api/review\"",
            "c.tool(\"project\")",
            "--self-test",
            "\"verified\"",
        ] {
            assert!(script.contains(needle), "smoke script lost {needle}");
        }
        for (fragment, body) in [
            ("{\"kind\": \"fmt\"}", json!({ "kind": "fmt" })),
            (
                "{\"kind\": \"clippy\", \"lib\": True}",
                json!({ "kind": "clippy", "lib": true }),
            ),
            (
                "{\"kind\": \"test\", \"lib\": True, \"skip\": [\"tests::slow_network\"]}",
                json!({ "kind": "test", "lib": true, "skip": ["tests::slow_network"] }),
            ),
        ] {
            assert!(script.contains(fragment), "{fragment}");
            parse_request(&body).unwrap();
        }
        for (fragment, body) in [
            (
                "\"; rm -rf /\"",
                json!({ "kind": "test", "filter": "; rm -rf /" }),
            ),
            (
                "\"--config=build.rustc='sh'\"",
                json!({ "kind": "test", "filter": "--config=build.rustc='sh'" }),
            ),
            (
                "[\"../etc\"]",
                json!({ "kind": "test", "skip": ["../etc"] }),
            ),
            (
                "\"package\": \"a b\"",
                json!({ "kind": "test", "package": "a b" }),
            ),
        ] {
            assert!(script.contains(fragment), "{fragment}");
            assert!(parse_request(&body).is_err(), "{body}");
        }
    }

    #[test]
    fn unittest_and_node_summaries() {
        let py = parse_unittest_summary(
            "F.s\n=====\nFAIL: test_add (tests.T.test_add)\n-----\nRan 3 tests in 0.001s\n\n\
             FAILED (failures=1, skipped=1)\n",
        );
        assert_eq!(
            (py.passed, py.failed, py.ignored),
            (Some(1), Some(1), Some(1))
        );
        assert_eq!(
            py.first_failure.as_deref(),
            Some("test_add (tests.T.test_add)")
        );
        let ok = parse_unittest_summary("..\nRan 2 tests in 0.0s\n\nOK\n");
        assert_eq!((ok.passed, ok.failed), (Some(2), Some(0)));

        let node = parse_node_summary(
            "TAP version 13\nnot ok 2 - adds\n# tests 3\n# pass 2\n# fail 1\n# skipped 0\n",
        );
        assert_eq!(
            (node.passed, node.failed, node.ignored),
            (Some(2), Some(1), Some(0))
        );
        assert_eq!(node.first_failure.as_deref(), Some("adds"));
        assert_eq!(parse_node_summary("nothing here").passed, None);
    }
}
