// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Small glob matcher for Cursor `globs` and Copilot `applyTo`: `*`, `**`, `?`, `{a,b}`
//! and `[...]` classes. Paths are repo-relative POSIX; a pattern without `/` matches the
//! basename anywhere (`*.rs` == `**/*.rs`), as both tools do.

/// Brace expansion stops here so a hostile pattern cannot blow up.
const MAX_ALTERNATIVES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glob {
    alternatives: Vec<Vec<String>>,
}

impl Glob {
    /// `None` for an empty pattern.
    pub fn new(pattern: &str) -> Option<Self> {
        let p = pattern.trim().trim_matches(|c| c == '"' || c == '\'');
        let p = p.replace('\\', "/");
        let p = p.trim_start_matches("./").trim_start_matches('/');
        if p.is_empty() {
            return None;
        }
        let mut alternatives = Vec::new();
        for alt in expand_braces(p) {
            let mut alt = alt;
            if alt.ends_with('/') {
                alt.push_str("**");
            }
            if !alt.contains('/') {
                alt = format!("**/{alt}");
            }
            let segs: Vec<String> = alt
                .split('/')
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            if !segs.is_empty() && !alternatives.contains(&segs) {
                alternatives.push(segs);
            }
        }
        (!alternatives.is_empty()).then_some(Self { alternatives })
    }

    pub fn matches(&self, path: &str) -> bool {
        let path = path.trim_start_matches("./");
        let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        self.alternatives
            .iter()
            .any(|alt| match_segments(alt, &segs))
    }
}

/// True when any pattern in `globs` matches `path`.
pub fn any_match(globs: &[String], path: &str) -> bool {
    globs
        .iter()
        .filter_map(|g| Glob::new(g))
        .any(|g| g.matches(path))
}

/// Number of `files` matched by at least one pattern.
pub fn count_matches(globs: &[String], files: &[String]) -> u32 {
    let compiled: Vec<Glob> = globs.iter().filter_map(|g| Glob::new(g)).collect();
    if compiled.is_empty() {
        return 0;
    }
    files
        .iter()
        .filter(|f| compiled.iter().any(|g| g.matches(f)))
        .count() as u32
}

fn expand_braces(p: &str) -> Vec<String> {
    let mut out = Vec::new();
    expand_into(p, &mut out);
    out
}

fn expand_into(p: &str, out: &mut Vec<String>) {
    if out.len() >= MAX_ALTERNATIVES {
        return;
    }
    let b = p.as_bytes();
    let Some(open) = b.iter().position(|&c| c == b'{') else {
        out.push(p.to_string());
        return;
    };
    let mut depth = 0usize;
    let mut close = None;
    let mut commas = Vec::new();
    for (i, &c) in b.iter().enumerate().skip(open) {
        match c {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(i);
                    break;
                }
            }
            b',' if depth == 1 => commas.push(i),
            _ => {}
        }
    }
    let Some(close) = close else {
        out.push(p.to_string());
        return;
    };
    let (head, tail) = (&p[..open], &p[close + 1..]);
    let mut start = open + 1;
    for end in commas.into_iter().chain(std::iter::once(close)) {
        expand_into(&format!("{head}{}{tail}", &p[start..end]), out);
        start = end + 1;
    }
}

fn match_segments(pat: &[String], path: &[&str]) -> bool {
    match pat.split_first() {
        None => path.is_empty(),
        Some((first, rest)) if first == "**" => {
            (0..=path.len()).any(|skip| match_segments(rest, &path[skip..]))
        }
        Some((first, rest)) => match path.split_first() {
            Some((seg, tail)) => match_segment(first, seg) && match_segments(rest, tail),
            None => false,
        },
    }
}

/// One path segment: `*`, `?`, `[abc]`, `[a-z]`, `[!x]` / `[^x]`.
fn match_segment(pat: &str, seg: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let s: Vec<char> = seg.chars().collect();
    let (mut pi, mut si) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    while pi < p.len() && p[pi] == '*' {
                        pi += 1;
                    }
                    star = Some((pi, si));
                    continue;
                }
                '?' => {
                    pi += 1;
                    si += 1;
                    continue;
                }
                '[' => {
                    if let Some((hit, next)) = class_match(&p, pi, s[si]) {
                        if hit {
                            pi = next;
                            si += 1;
                            continue;
                        }
                    } else if s[si] == '[' {
                        pi += 1;
                        si += 1;
                        continue;
                    }
                }
                c if c == s[si] => {
                    pi += 1;
                    si += 1;
                    continue;
                }
                _ => {}
            }
        }
        match star {
            Some((sp, ss)) => {
                pi = sp;
                si = ss + 1;
                star = Some((sp, ss + 1));
            }
            None => return false,
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

/// `(matched, index after ])`, or `None` when the `[` is unclosed (then it is literal).
fn class_match(p: &[char], open: usize, c: char) -> Option<(bool, usize)> {
    let mut i = open + 1;
    let negate = matches!(p.get(i), Some('!') | Some('^'));
    if negate {
        i += 1;
    }
    let mut hit = false;
    let mut first = true;
    while i < p.len() {
        if p[i] == ']' && !first {
            return Some((hit != negate, i + 1));
        }
        first = false;
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            if p[i] <= c && c <= p[i + 2] {
                hit = true;
            }
            i += 3;
        } else {
            if p[i] == c {
                hit = true;
            }
            i += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(pat: &str, path: &str) -> bool {
        Glob::new(pat).is_some_and(|g| g.matches(path))
    }

    #[test]
    fn stars_and_double_stars() {
        assert!(m("src/**/*.rs", "src/lib.rs"));
        assert!(m("src/**/*.rs", "src/a/b/c.rs"));
        assert!(!m("src/**/*.rs", "tests/a.rs"));
        assert!(!m("src/*.rs", "src/a/b.rs"));
        assert!(m("src/*.rs", "src/b.rs"));
        assert!(m("**", "any/thing.txt"));
        assert!(m("**/*", "x"));
        assert!(m("docs/", "docs/a/b.md"));
        assert!(m("./src/**", "src/x"));
        assert!(m("/src/*.c", "src/main.c"));
        assert!(m("a*b*c", "a-b-c") && !m("a*b*c", "a-b-d"));
    }

    #[test]
    fn basename_patterns_match_anywhere() {
        assert!(m("*.ts", "web/app/main.ts"));
        assert!(m("*.ts", "main.ts"));
        assert!(m("Makefile", "sub/Makefile"));
        assert!(!m("*.ts", "main.tsx"));
    }

    #[test]
    fn braces_classes_and_question_marks() {
        assert!(m("**/*.{ts,tsx}", "a/b.tsx"));
        assert!(m("{src,lib}/**/*.rs", "lib/x.rs"));
        assert!(!m("{src,lib}/**/*.rs", "bin/x.rs"));
        assert!(m("{a,{b,c}}.md", "c.md"));
        assert!(m("file?.c", "file1.c") && !m("file?.c", "file10.c"));
        assert!(m("[abc].rs", "b.rs") && !m("[abc].rs", "d.rs"));
        assert!(m("v[0-9].txt", "v7.txt") && !m("v[0-9].txt", "vx.txt"));
        assert!(m("[!x]y", "ay") && !m("[!x]y", "xy"));
        assert!(m("odd[.md", "odd[.md"), "unclosed class is literal");
        assert!(m("\"src/**\"", "src/a"), "quoted patterns are unquoted");
        assert!(Glob::new("  ").is_none());
    }

    #[test]
    fn brace_expansion_is_bounded() {
        let pat = "{a,b}{c,d}{e,f}{g,h}{i,j}{k,l}{m,n}{o,p}";
        let g = Glob::new(pat).unwrap();
        assert!(g.alternatives.len() <= MAX_ALTERNATIVES);
    }

    #[test]
    fn counts_files() {
        let files: Vec<String> = ["src/a.rs", "src/b/c.rs", "README.md", "web/x.ts"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(count_matches(&["src/**/*.rs".into()], &files), 2);
        assert_eq!(count_matches(&["*.md".into(), "*.ts".into()], &files), 2);
        assert_eq!(count_matches(&[], &files), 0);
        assert!(any_match(&["**/*.ts".into()], "web/x.ts"));
    }
}
