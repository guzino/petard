// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Detection matrix and the single bounded, symlink-safe walk that finds agent rule files.

use super::model::{ApplyMode, Diagnostic, FactKind, Origin, Tier};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Directories never descended into (control review `IGNORED_DIRS` plus build output).
/// `.petard` is handled separately: only its native Facts dirs are read.
pub const SKIP_DIRS: [&str; 12] = [
    ".git",
    ".petard",
    "target",
    "build",
    "node_modules",
    "__pycache__",
    ".venv",
    ".mypy_cache",
    ".pytest_cache",
    "dist",
    "vendor",
    ".next",
];
pub const PETARD_FACT_DIRS: [&str; 5] = ["guidelines", "rules", "commands", "skills", "docs"];
pub const MAX_DEPTH: usize = 8;
pub const MAX_RULES_DEPTH: usize = 4;
pub const MAX_VISITED: usize = 5_000;
pub const MAX_INDEXED: usize = 400;
/// Docs are capped on their own so a large `docs/` tree never crowds out rules.
pub const MAX_DOCS: usize = 150;
/// Top-level documentation folders whose Markdown is indexed as Docs.
pub const DOC_DIRS: [&str; 2] = ["docs", "doc"];

/// What a matched path is and how it behaves before any override.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub kind: FactKind,
    pub origin: Origin,
    pub tier: Tier,
    /// Linked without a click (D1): `AGENTS.md`, `CLAUDE.md`, `.petard/*`.
    pub auto_link: bool,
    /// Fallback when frontmatter does not decide.
    pub apply: ApplyMode,
    pub precedence: i32,
    pub scope_dir: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Candidate {
    Fact(Spec),
    McpConfig(Origin),
}

fn spec(kind: FactKind, origin: Origin, tier: Tier, auto_link: bool, precedence: i32) -> Spec {
    let apply = match kind {
        FactKind::Command => ApplyMode::OnInvoke,
        FactKind::Skill | FactKind::Doc => ApplyMode::AgentRequested,
        FactKind::Guideline | FactKind::Rule => ApplyMode::Always,
    };
    Spec {
        kind,
        origin,
        tier,
        auto_link,
        apply,
        precedence,
        scope_dir: None,
    }
}

/// Default precedence tiers (lower = earlier and stronger in the compiled prompt).
pub mod prec {
    pub const PETARD_GUIDELINE: i32 = 30;
    pub const ROOT_AGENTS: i32 = 40;
    pub const NESTED_AGENTS: i32 = 45;
    pub const CLAUDE: i32 = 50;
    pub const NESTED_CLAUDE: i32 = 55;
    pub const COPILOT: i32 = 60;
    pub const RULE: i32 = 70;
    pub const LEGACY: i32 = 80;
    pub const COMMAND: i32 = 90;
    pub const DOC: i32 = 95;
}

/// Classifies a repo-relative POSIX path (exact case). `None` = not a Facts file.
pub fn classify(rel: &str) -> Option<Candidate> {
    use FactKind::*;
    use Origin as O;
    use Tier::*;
    let fact = |s: Spec| Some(Candidate::Fact(s));
    match rel {
        "AGENTS.md" => return fact(spec(Guideline, O::Agents, P1, true, prec::ROOT_AGENTS)),
        "CLAUDE.md" | ".claude/CLAUDE.md" => {
            return fact(spec(Guideline, O::Claude, P1, true, prec::CLAUDE))
        }
        "CLAUDE.local.md" => return fact(spec(Guideline, O::Claude, P2, false, prec::CLAUDE + 2)),
        "GEMINI.md" => return fact(spec(Guideline, O::Gemini, P2, false, prec::CLAUDE)),
        ".cursorrules" => return fact(spec(Guideline, O::CursorLegacy, P1, false, prec::LEGACY)),
        ".windsurfrules" => return fact(spec(Guideline, O::Windsurf, P1, false, prec::LEGACY)),
        ".clinerules" => return fact(spec(Guideline, O::Cline, P1, false, prec::LEGACY)),
        ".github/copilot-instructions.md" => {
            return fact(spec(Guideline, O::Copilot, P1, false, prec::COPILOT))
        }
        ".cursor/mcp.json" => return Some(Candidate::McpConfig(O::Cursor)),
        ".vscode/mcp.json" => return Some(Candidate::McpConfig(O::Vscode)),
        ".mcp.json" => return Some(Candidate::McpConfig(O::Claude)),
        _ => {}
    }
    let segs: Vec<&str> = rel.split('/').collect();
    let name = *segs.last()?;
    let parent = || segs[..segs.len() - 1].join("/");
    if segs.len() > 1 && name == "AGENTS.md" {
        let mut s = spec(Guideline, O::Agents, P1, true, prec::NESTED_AGENTS);
        s.apply = ApplyMode::PathScoped;
        s.scope_dir = Some(parent());
        return fact(s);
    }
    if segs.len() > 1 && name == "CLAUDE.md" {
        let mut s = spec(Guideline, O::Claude, P2, true, prec::NESTED_CLAUDE);
        s.apply = ApplyMode::PathScoped;
        s.scope_dir = Some(parent());
        return fact(s);
    }
    let is_md = name.ends_with(".md");
    let under = |prefix: &[&str]| segs.len() > prefix.len() && segs[..prefix.len()] == *prefix;
    let below = |prefix: &[&str]| segs.len() - prefix.len();
    if under(&[".cursor", "rules"])
        && (is_md || name.ends_with(".mdc"))
        && below(&[".cursor", "rules"]) <= MAX_RULES_DEPTH
    {
        return fact(spec(Rule, O::Cursor, P1, false, prec::RULE));
    }
    if under(&[".cursor", "commands"]) && segs.len() == 3 && is_md {
        return fact(spec(Command, O::Cursor, P1, false, prec::COMMAND));
    }
    if under(&[".cursor", "skills"]) && segs.len() == 4 && name == "SKILL.md" {
        return fact(spec(Skill, O::Cursor, P1, false, prec::COMMAND));
    }
    if under(&[".claude", "commands"])
        && is_md
        && below(&[".claude", "commands"]) <= MAX_RULES_DEPTH
    {
        return fact(spec(Command, O::Claude, P1, false, prec::COMMAND));
    }
    if under(&[".claude", "skills"]) && segs.len() == 4 && name == "SKILL.md" {
        return fact(spec(Skill, O::Claude, P2, false, prec::COMMAND));
    }
    if under(&[".claude", "rules"]) && segs.len() == 3 && is_md {
        return fact(spec(Rule, O::Claude, P2, false, prec::RULE));
    }
    if under(&[".github", "instructions"])
        && name.ends_with(".instructions.md")
        && below(&[".github", "instructions"]) <= MAX_RULES_DEPTH
    {
        return fact(spec(Rule, O::Copilot, P1, false, prec::RULE));
    }
    if under(&[".github", "prompts"]) && segs.len() == 3 && name.ends_with(".prompt.md") {
        return fact(spec(Command, O::Copilot, P2, false, prec::COMMAND));
    }
    if under(&[".windsurf", "rules"]) && segs.len() == 3 && is_md {
        return fact(spec(Rule, O::Windsurf, P2, false, prec::RULE));
    }
    if under(&[".clinerules"]) && is_md && below(&[".clinerules"]) <= MAX_RULES_DEPTH {
        return fact(spec(Rule, O::Cline, P2, false, prec::RULE));
    }
    if segs.len() == 3 && segs[0] == ".petard" && is_md {
        let s = match segs[1] {
            "docs" => spec(Doc, O::Petard, P1, true, prec::DOC),
            "guidelines" => spec(Guideline, O::Petard, P1, true, prec::PETARD_GUIDELINE),
            "rules" => spec(Rule, O::Petard, P1, true, prec::RULE),
            "commands" => spec(Command, O::Petard, P1, true, prec::COMMAND),
            _ => return None,
        };
        return fact(s);
    }
    if segs.len() == 4 && segs[0] == ".petard" && segs[1] == "skills" && name == "SKILL.md" {
        return fact(spec(Skill, O::Petard, P1, true, prec::COMMAND));
    }
    // Docs: any other root-level Markdown (README, CONTRIBUTING, ...) and Markdown under
    // `docs/` or `doc/`. Linked automatically; offered to the agent on request. Agent file
    // names in the wrong place or case stay unclassified (they get a case warning instead).
    let agent_file_name = ["AGENTS.md", "CLAUDE.md", "GEMINI.md"]
        .iter()
        .any(|w| name.eq_ignore_ascii_case(w));
    if is_md && !name.starts_with('.') && !agent_file_name {
        let in_doc_dir = DOC_DIRS
            .iter()
            .any(|d| under(&[*d]) && below(&[*d]) <= MAX_RULES_DEPTH);
        if segs.len() == 1 || in_doc_dir {
            return fact(spec(Doc, O::Docs, P1, true, prec::DOC));
        }
    }
    None
}

/// One file found by the walk, with the stat data the fingerprint is built from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub rel: String,
    pub full: PathBuf,
    pub is_symlink: bool,
    pub len: u64,
    pub mtime_ns: u128,
}

impl Found {
    pub fn modified_unix(&self) -> u64 {
        (self.mtime_ns / 1_000_000_000) as u64
    }
}

#[derive(Debug, Default)]
pub struct WalkOut {
    pub facts: Vec<(Found, Spec)>,
    pub mcp: Vec<(Found, Origin)>,
    /// Every file the walk saw outside `.petard/` (for glob `matched_files_count`).
    pub files: Vec<String>,
    pub warnings: Vec<Diagnostic>,
}

impl WalkOut {
    /// Stable hash of every candidate's `(rel_path, len, mtime, symlink)` plus the names
    /// of all walked files, so adding a file that a glob matches also re-indexes.
    pub fn fingerprint(&self) -> u64 {
        let mut rows: Vec<&Found> = self
            .facts
            .iter()
            .map(|(f, _)| f)
            .chain(self.mcp.iter().map(|(f, _)| f))
            .collect();
        rows.sort_by(|a, b| a.rel.cmp(&b.rel));
        let mut h = Fnv64::new();
        for f in rows {
            h.write(f.rel.as_bytes());
            h.write(&[0, f.is_symlink as u8]);
            h.write(&f.len.to_le_bytes());
            h.write(&f.mtime_ns.to_le_bytes());
        }
        h.write(&[0xfe]);
        for f in &self.files {
            h.write(f.as_bytes());
            h.write(&[0]);
        }
        h.finish()
    }
}

/// Walks `root` once: depth <= `MAX_DEPTH`, skips `SKIP_DIRS`, never follows a symlinked
/// directory, and stops after `MAX_VISITED` entries or `MAX_INDEXED` matches.
pub fn walk(root: &Path) -> WalkOut {
    let mut out = WalkOut::default();
    let mut visited = 0usize;
    let mut truncated = false;
    let mut docs = 0usize;
    let mut docs_truncated = false;
    let mut stack: Vec<(PathBuf, String, usize)> = vec![(root.to_path_buf(), String::new(), 0)];
    while let Some((dir, prefix, depth)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut names: Vec<(String, PathBuf)> = rd
            .filter_map(Result::ok)
            .filter_map(|e| Some((e.file_name().to_str()?.to_string(), e.path())))
            .collect();
        names.sort();
        let mut subdirs = Vec::new();
        for (name, full) in names {
            visited += 1;
            if visited > MAX_VISITED {
                truncated = true;
                break;
            }
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let Ok(lmeta) = fs::symlink_metadata(&full) else {
                continue;
            };
            let is_symlink = lmeta.file_type().is_symlink();
            if lmeta.is_dir() {
                if rel == ".petard" {
                    for sub in PETARD_FACT_DIRS {
                        let p = full.join(sub);
                        if fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
                            subdirs.push((p, format!(".petard/{sub}"), depth + 1));
                        }
                    }
                } else if !SKIP_DIRS.contains(&name.as_str()) && depth < MAX_DEPTH {
                    subdirs.push((full, rel, depth + 1));
                }
                continue;
            }
            // Symlinks: a directory target is never followed; a file target is kept and
            // checked against the root when it is read.
            let meta = if is_symlink {
                match fs::metadata(&full) {
                    Ok(m) if m.is_file() => m,
                    _ => continue,
                }
            } else if lmeta.is_file() {
                lmeta
            } else {
                continue;
            };
            if !rel.starts_with(".petard/") {
                out.files.push(rel.clone());
            }
            let Some(cand) = classify(&rel) else {
                if let Some(want) = case_near_miss(&name) {
                    out.warnings.push(Diagnostic::info(
                        "case_mismatch",
                        format!("{rel}: other tools only read `{want}` (exact case)"),
                        None,
                    ));
                }
                continue;
            };
            let is_doc = matches!(&cand, Candidate::Fact(s) if s.kind == FactKind::Doc);
            if is_doc {
                if docs >= MAX_DOCS {
                    docs_truncated = true;
                    continue;
                }
                docs += 1;
            } else if out.facts.len() + out.mcp.len() - docs >= MAX_INDEXED {
                truncated = true;
                break;
            }
            let found = Found {
                rel,
                full,
                is_symlink,
                len: meta.len(),
                mtime_ns: meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0),
            };
            match cand {
                Candidate::Fact(s) => out.facts.push((found, s)),
                Candidate::McpConfig(o) => out.mcp.push((found, o)),
            }
        }
        if truncated {
            break;
        }
        // Reverse so the stack pops in name order.
        stack.extend(subdirs.into_iter().rev());
    }
    if docs_truncated {
        out.warnings.push(Diagnostic::info(
            "docs_truncated",
            format!("more than {MAX_DOCS} docs; the rest are not listed"),
            None,
        ));
    }
    if truncated {
        out.warnings.push(Diagnostic::warn(
            "scan_truncated",
            format!(
                "stopped after {MAX_VISITED} entries or {MAX_INDEXED} matches; some files are not indexed"
            ),
            None,
        ));
    }
    out.facts.sort_by(|a, b| a.0.rel.cmp(&b.0.rel));
    out.mcp.sort_by(|a, b| a.0.rel.cmp(&b.0.rel));
    out.files.sort();
    out
}

fn case_near_miss(name: &str) -> Option<&'static str> {
    ["AGENTS.md", "CLAUDE.md", "GEMINI.md"]
        .into_iter()
        .find(|want| name != *want && name.eq_ignore_ascii_case(want))
}

/// 64-bit FNV-1a; used for etags and fingerprints (not for security).
pub struct Fnv64(u64);

impl Fnv64 {
    pub fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
    pub fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 ^= u64::from(*b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    pub fn finish(&self) -> u64 {
        self.0
    }
}

pub fn fnv64(bytes: &[u8]) -> u64 {
    let mut h = Fnv64::new();
    h.write(bytes);
    h.finish()
}

pub fn etag_of(bytes: &[u8]) -> String {
    format!("fnv64:{:016x}", fnv64(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact(rel: &str) -> Option<Spec> {
        match classify(rel)? {
            Candidate::Fact(s) => Some(s),
            Candidate::McpConfig(_) => None,
        }
    }

    #[test]
    fn matrix_classifies_every_convention() {
        use FactKind::*;
        use Origin as O;
        let cases: &[(&str, FactKind, Origin, Tier, bool)] = &[
            ("AGENTS.md", Guideline, O::Agents, Tier::P1, true),
            (
                "crates/host/AGENTS.md",
                Guideline,
                O::Agents,
                Tier::P1,
                true,
            ),
            ("CLAUDE.md", Guideline, O::Claude, Tier::P1, true),
            (".claude/CLAUDE.md", Guideline, O::Claude, Tier::P1, true),
            ("web/CLAUDE.md", Guideline, O::Claude, Tier::P2, true),
            ("CLAUDE.local.md", Guideline, O::Claude, Tier::P2, false),
            ("GEMINI.md", Guideline, O::Gemini, Tier::P2, false),
            (".cursorrules", Guideline, O::CursorLegacy, Tier::P1, false),
            (".windsurfrules", Guideline, O::Windsurf, Tier::P1, false),
            (".clinerules", Guideline, O::Cline, Tier::P1, false),
            (
                ".github/copilot-instructions.md",
                Guideline,
                O::Copilot,
                Tier::P1,
                false,
            ),
            (".cursor/rules/solid.mdc", Rule, O::Cursor, Tier::P1, false),
            (
                ".cursor/rules/team/web/style.md",
                Rule,
                O::Cursor,
                Tier::P1,
                false,
            ),
            (
                ".cursor/commands/review.md",
                Command,
                O::Cursor,
                Tier::P1,
                false,
            ),
            (
                ".cursor/skills/update-wiki/SKILL.md",
                Skill,
                O::Cursor,
                Tier::P1,
                false,
            ),
            (
                ".claude/commands/fe/component.md",
                Command,
                O::Claude,
                Tier::P1,
                false,
            ),
            (
                ".claude/skills/pdf/SKILL.md",
                Skill,
                O::Claude,
                Tier::P2,
                false,
            ),
            (".claude/rules/style.md", Rule, O::Claude, Tier::P2, false),
            (
                ".github/instructions/ts.instructions.md",
                Rule,
                O::Copilot,
                Tier::P1,
                false,
            ),
            (
                ".github/prompts/plan.prompt.md",
                Command,
                O::Copilot,
                Tier::P2,
                false,
            ),
            (".windsurf/rules/a.md", Rule, O::Windsurf, Tier::P2, false),
            (".clinerules/01-style.md", Rule, O::Cline, Tier::P2, false),
            (
                ".petard/guidelines/house.md",
                Guideline,
                O::Petard,
                Tier::P1,
                true,
            ),
            (".petard/rules/r.md", Rule, O::Petard, Tier::P1, true),
            (".petard/commands/c.md", Command, O::Petard, Tier::P1, true),
            (
                ".petard/skills/s/SKILL.md",
                Skill,
                O::Petard,
                Tier::P1,
                true,
            ),
        ];
        for (rel, kind, origin, tier, auto) in cases {
            let s = fact(rel).unwrap_or_else(|| panic!("{rel} must classify"));
            assert_eq!(
                (s.kind, s.origin, s.tier, s.auto_link),
                (*kind, *origin, *tier, *auto),
                "{rel}"
            );
        }
        let nested = fact("crates/host/AGENTS.md").unwrap();
        assert_eq!(nested.apply, ApplyMode::PathScoped);
        assert_eq!(nested.scope_dir.as_deref(), Some("crates/host"));
        assert_eq!(
            classify(".cursor/mcp.json"),
            Some(Candidate::McpConfig(O::Cursor))
        );
        assert_eq!(
            classify(".vscode/mcp.json"),
            Some(Candidate::McpConfig(O::Vscode))
        );
        assert_eq!(classify(".mcp.json"), Some(Candidate::McpConfig(O::Claude)));
    }

    #[test]
    fn docs_are_root_markdown_and_markdown_under_docs_dirs() {
        for rel in [
            "README.md",
            "CONTRIBUTING.md",
            "docs/design-guidelines.md",
            "doc/api/routes.md",
            ".petard/docs/notes.md",
        ] {
            assert_eq!(fact(rel).map(|s| s.kind), Some(FactKind::Doc), "{rel}");
        }
        for rel in [
            "src/README.md",
            "docs/a/b/c/d/e/deep.md",
            ".hidden.md",
            "docs/agents.md",
            "docs/GEMINI.md",
        ] {
            assert_ne!(fact(rel).map(|s| s.kind), Some(FactKind::Doc), "{rel}");
        }
    }

    #[test]
    fn matrix_rejects_near_misses_and_reserved_petard_files() {
        for rel in [
            "agents.md",
            "src/README.md",
            ".cursor/rules/a/b/c/d/e.mdc",
            ".cursor/rules/notes.txt",
            ".cursor/commands/sub/x.md",
            ".cursor/skills/x/README.md",
            ".github/instructions/ts.md",
            ".petard/meta.json",
            ".petard/chat.json",
            ".petard/facts.json",
            ".petard/tmp/x.md",
            ".petard/guidelines/deep/x.md",
            ".petard/skills/x.md",
            ".petard/skills/x/README.md",
            "docs/GEMINI.md",
        ] {
            assert!(classify(rel).is_none(), "{rel} must not classify");
        }
    }

    #[test]
    fn fnv_is_stable_and_etag_is_prefixed() {
        assert_eq!(fnv64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(etag_of(b"a"), "fnv64:af63dc4c8601ec8c");
    }
}
