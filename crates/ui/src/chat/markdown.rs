// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Syntax-tinted Markdown parser and egui renderer for assistant messages in the Agents stream.
//!
//! Supports headings, paragraphs, blockquotes, horizontal rules, pipe tables, bullet/numbered
//! lists, fenced code blocks with zero-dependency syntax tinting (Rust, C/C++, Python, ASM/x86,
//! Shell, JSON, Diff), 28-line collapse/expand bars, one-click copy, inline code, file-path
//! tags, bold/italic, `[label](url)` links, and clickable Petard deep links (`0x...`, `op-NNNN`, `Rev #N`).

use super::palette;
use crate::icons;
use crate::theme::Tokens;
use eframe::egui::{
    self, text::LayoutJob, Color32, CornerRadius, CursorIcon, FontId, Frame, Id, Label, Order,
    Pos2, Rect, RichText, Sense, Stroke, StrokeKind, TextFormat, Ui, Vec2,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const CODE_BG: Color32 = palette::INSET_BG;
const CODE_HEADER_BG: Color32 = palette::SURFACE_1;
const INLINE_CODE_BG: Color32 = palette::SURFACE_2;
const INLINE_CODE_BG_HOVER: Color32 = palette::SURFACE_3;
const INLINE_CODE_BORDER: Color32 = palette::DOT_SEP;
const INLINE_CODE_BORDER_HOVER: Color32 = Color32::from_rgb(0x3E, 0x45, 0x60);
const FILE_CHIP_BORDER: Color32 = Color32::from_rgba_premultiplied(24, 62, 58, 96);
const FILE_CHIP_BORDER_HOVER: Color32 = Color32::from_rgba_premultiplied(45, 118, 108, 150);
const GIT_REF_BORDER: Color32 = Color32::from_rgba_premultiplied(64, 52, 108, 110);
const GIT_REF_BORDER_HOVER: Color32 = Color32::from_rgba_premultiplied(110, 88, 178, 170);
const AMBER_CHIP_BORDER: Color32 = Color32::from_rgba_premultiplied(104, 80, 24, 110);
const AMBER_CHIP_BORDER_HOVER: Color32 = Color32::from_rgba_premultiplied(156, 118, 32, 170);
const COPIED_CHIP_BORDER: Color32 = Color32::from_rgba_premultiplied(30, 128, 92, 170);
const TABLE_HEADER_BG: Color32 = palette::SURFACE_1;
const TABLE_ROW_ALT_BG: Color32 = palette::SURFACE_2;
const COPY_FLASH: Duration = Duration::from_millis(1400);
const MAX_INDEXED_FILES: usize = 20_000;

/// Cached workspace file & git-ref index used to verify whether inline backtick tokens
/// resolve to real project files before rendering them as clickable file chips.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceFileIndex {
    root: PathBuf,
    relative_paths: HashSet<String>,
    by_basename: HashMap<String, Vec<String>>,
    git_refs: HashSet<String>,
}

impl WorkspaceFileIndex {
    /// Scans `root` for project files (skipping build/VCS dirs) and local/remote git refs.
    pub fn scan(root: &Path) -> Self {
        let mut idx = Self {
            root: root.to_path_buf(),
            relative_paths: HashSet::new(),
            by_basename: HashMap::new(),
            git_refs: HashSet::new(),
        };
        if !root.is_dir() {
            return idx;
        }
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            if idx.relative_paths.len() >= MAX_INDEXED_FILES {
                break;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else { continue };
                let name = entry.file_name().to_string_lossy().to_string();
                if ft.is_symlink() {
                    continue;
                }
                if ft.is_dir() {
                    if !crate::entry::flows::local::SKIP_DIRS
                        .iter()
                        .any(|s| s.eq_ignore_ascii_case(&name))
                    {
                        stack.push(entry.path());
                    }
                } else if ft.is_file() {
                    if let Ok(rel) = entry.path().strip_prefix(root) {
                        let norm = normalize_rel_path(&rel.to_string_lossy());
                        if !norm.is_empty() {
                            idx.insert_file(norm);
                            if idx.relative_paths.len() >= MAX_INDEXED_FILES {
                                break;
                            }
                        }
                    }
                }
            }
        }
        for paths in idx.by_basename.values_mut() {
            paths.sort();
            paths.dedup();
        }
        idx.scan_git_refs(root);
        idx
    }

    /// Constructs an in-memory file index from a root and relative file paths (handy for tests).
    #[cfg(test)]
    pub fn from_files(root: PathBuf, files: impl IntoIterator<Item = impl Into<String>>) -> Self {
        let mut idx = Self {
            root,
            relative_paths: HashSet::new(),
            by_basename: HashMap::new(),
            git_refs: HashSet::new(),
        };
        for f in files {
            let norm = normalize_rel_path(&f.into());
            if !norm.is_empty() {
                idx.insert_file(norm);
            }
        }
        for paths in idx.by_basename.values_mut() {
            paths.sort();
            paths.dedup();
        }
        idx
    }

    /// Every indexed file, relative to the root with `/` separators, sorted.
    pub fn files(&self) -> impl Iterator<Item = &str> {
        let mut all: Vec<&str> = self.relative_paths.iter().map(String::as_str).collect();
        all.sort_unstable();
        all.into_iter()
    }

    fn insert_file(&mut self, norm: String) {
        if self.relative_paths.insert(norm.clone()) {
            if let Some(base) = norm.rsplit('/').next() {
                if !base.is_empty() {
                    self.by_basename
                        .entry(base.to_string())
                        .or_default()
                        .push(norm);
                }
            }
        }
    }

    fn scan_git_refs(&mut self, root: &Path) {
        let git_entry = root.join(".git");
        let git_dir = if git_entry.is_dir() {
            git_entry
        } else if git_entry.is_file() {
            let Ok(text) = std::fs::read_to_string(&git_entry) else {
                return;
            };
            let Some(rest) = text.trim().strip_prefix("gitdir:") else {
                return;
            };
            let p = PathBuf::from(rest.trim());
            if p.is_absolute() {
                p
            } else {
                root.join(p)
            }
        } else {
            return;
        };

        if let Ok(head) = std::fs::read_to_string(git_dir.join("HEAD")) {
            if let Some(branch) = head.trim().strip_prefix("ref: refs/heads/") {
                self.git_refs.insert(branch.to_string());
            }
        }
        for sub in ["refs/heads", "refs/remotes", "refs/tags"] {
            let base = git_dir.join(sub);
            if !base.is_dir() {
                continue;
            }
            let mut stack = vec![base.clone()];
            while let Some(dir) = stack.pop() {
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let Ok(ft) = entry.file_type() else { continue };
                    if ft.is_dir() {
                        stack.push(entry.path());
                    } else if ft.is_file() {
                        if let Ok(rel) = entry.path().strip_prefix(&base) {
                            let name = normalize_rel_path(&rel.to_string_lossy());
                            if !name.is_empty() && !name.ends_with("/HEAD") {
                                self.git_refs.insert(name);
                            }
                        }
                    }
                }
            }
        }
        if let Ok(packed) = std::fs::read_to_string(git_dir.join("packed-refs")) {
            for line in packed.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('^') {
                    continue;
                }
                if let Some((_, refname)) = trimmed.split_once(' ') {
                    for prefix in ["refs/heads/", "refs/remotes/", "refs/tags/"] {
                        if let Some(short) = refname.trim().strip_prefix(prefix) {
                            if !short.is_empty() {
                                self.git_refs.insert(short.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn is_known_git_ref(&self, token: &str) -> bool {
        self.git_refs.contains(token)
    }

    /// Resolves `raw` (optionally carrying `:line` or `:start-end`) against real files in this
    /// workspace. Returns `(resolved_path, optional_line)` only when verified.
    pub fn resolve_file(&self, raw: &str) -> Option<(String, Option<usize>)> {
        let trimmed = raw.trim();
        if !(2..=300).contains(&trimmed.len()) || trimmed.chars().any(char::is_whitespace) {
            return None;
        }
        if trimmed.contains("://")
            || trimmed.starts_with("//")
            || trimmed.contains("::")
            || trimmed.contains('(')
            || trimmed.contains(')')
        {
            return None;
        }

        let (base_raw, line) = split_path_and_line(trimmed);
        let base_path = Path::new(&base_raw);

        // 1. Absolute path: a real file on this machine, or a sandbox/container path such as
        //    `/workspace/projects/<id>/src/a.c` that maps onto a file in this workspace.
        let posix_abs = base_raw.starts_with('/');
        if base_path.is_absolute() || posix_abs || windows_drive_rest(&base_raw).is_some() {
            // `/workspace/../etc/passwd` climbs out of where it claims to be: no tag, on
            // any OS (on Linux and macOS the file it names exists).
            if base_raw.split(['/', '\\']).any(|seg| seg == "..") {
                return None;
            }
            if base_path.is_file() {
                return Some((base_raw, line));
            }
            return self.map_foreign_absolute(&base_raw).map(|rel| (rel, line));
        }

        // Reject stray colons (e.g. `nw: 0` or `foo:bar`) after stripping `:line`.
        if base_raw.contains(':') {
            return None;
        }

        let norm = normalize_rel_path(&base_raw);
        if norm.is_empty() || norm.split('/').any(|s| s == "..") {
            return None;
        }

        // 2. Exact workspace-relative match (indexed or freshly created on disk).
        if self.relative_paths.contains(&norm) || self.root.join(&norm).is_file() {
            return Some((norm, line));
        }

        // 3. Unique suffix match for partial paths like `chat/mod.rs` or `chat/header.rs`.
        if norm.contains('/') {
            let suffix = format!("/{norm}");
            let mut matched: Option<&String> = None;
            for rel in &self.relative_paths {
                if rel.ends_with(&suffix) {
                    if matched.is_some() {
                        return None;
                    }
                    matched = Some(rel);
                }
            }
            if let Some(m) = matched {
                return Some((m.clone(), line));
            }
            return None;
        }

        // 4. Verified bare filename (e.g., `header.rs`, `Cargo.toml`) resolving uniquely in project.
        if looks_like_bare_filename(&norm) {
            if let Some(matches) = self.by_basename.get(&norm) {
                if matches.len() == 1 {
                    return Some((matches[0].clone(), line));
                }
            }
        }

        None
    }
}

impl WorkspaceFileIndex {
    /// Maps an absolute path from another filesystem (the sandbox container, a teammate's
    /// checkout) onto this workspace: the longest trailing segment run that is an exact
    /// workspace-relative file wins, so `/workspace/projects/p-x/src/a.c` -> `src/a.c`.
    fn map_foreign_absolute(&self, raw: &str) -> Option<String> {
        let norm = raw.replace('\\', "/");
        let segs: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
        if segs.contains(&"..") {
            return None;
        }
        (1..segs.len()).find_map(|i| {
            let cand = segs[i..].join("/");
            (self.relative_paths.contains(&cand) || self.root.join(&cand).is_file()).then_some(cand)
        })
    }
}

fn normalize_rel_path(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    s.trim_end_matches('/').to_string()
}

fn looks_like_bare_filename(name: &str) -> bool {
    if name.is_empty() || name.contains('/') || name.ends_with('.') {
        return false;
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+'))
    {
        return false;
    }
    if matches!(
        name,
        "Makefile" | "Dockerfile" | "Justfile" | "LICENSE" | "README" | "CHANGELOG" | "Cargo.lock"
    ) {
        return true;
    }
    if let Some((stem, ext)) = name.rsplit_once('.') {
        if !stem.is_empty()
            && (1..=10).contains(&ext.len())
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
            && ext.chars().any(|c| c.is_ascii_alphabetic())
        {
            return true;
        }
    }
    false
}

/// Fenced code blocks longer than this many lines start collapsed with a `"Show all N lines"` bar.
pub const CODE_COLLAPSE_LINES: usize = 28;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeepLinkToken {
    Address { raw: String, addr: u64 },
    OpId(String),
    ReviewRev { raw: String, rev: u32 },
    FilePath { path: String, line: Option<usize> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Heading {
        level: u8,
        text: String,
    },
    Paragraph(String),
    Blockquote(String),
    HorizontalRule,
    CodeFence {
        lang: Option<String>,
        code: String,
    },
    List {
        ordered: bool,
        items: Vec<String>,
    },
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inline {
    Text(String),
    Bold(String),
    Italic(String),
    Code(String),
    /// Backtick span verified against the workspace filesystem / file index.
    Path {
        display: String,
        resolved: String,
        line: Option<usize>,
    },
    /// Backtick span recognized as a git branch or ref (copies on click; never opens file modal).
    GitRef(String),
    Link {
        label: String,
        url: String,
    },
    DeepLink(DeepLinkToken),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntaxLang {
    Rust,
    C,
    Python,
    Asm,
    Shell,
    Json,
    Diff,
    Plain,
}

impl SyntaxLang {
    pub fn from_tag(tag: Option<&str>) -> Self {
        let Some(raw) = tag else {
            return Self::Plain;
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "rs" | "rust" => Self::Rust,
            "c" | "h" | "cpp" | "cc" | "cxx" | "hpp" | "c++" => Self::C,
            "py" | "python" | "python3" => Self::Python,
            "asm" | "x86" | "x86_64" | "nasm" | "s" | "disasm" | "arm" | "aarch64" => Self::Asm,
            "sh" | "bash" | "zsh" | "shell" | "ps1" | "powershell" => Self::Shell,
            "json" | "jsonc" => Self::Json,
            "diff" | "patch" => Self::Diff,
            _ => Self::Plain,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntaxRole {
    Plain,
    Keyword,
    TypeOrReg,
    StringLit,
    Number,
    Comment,
    DiffAdd,
    DiffDel,
    DiffHunk,
}

#[derive(Debug, Default)]
pub struct MarkdownOutput {
    pub clicked_links: Vec<DeepLinkToken>,
    /// Memory address and Console op chips middle-clicked: queue their page without
    /// leaving this one (#295).
    pub background_links: Vec<DeepLinkToken>,
    pub copied_key: Option<String>,
    pub copied_toast: Option<String>,
}

/// Parses a Markdown document into top-level blocks.
pub fn parse_blocks(input: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let lines: Vec<&str> = input.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Fenced code block: ```lang
        if let Some(rest) = trimmed
            .strip_prefix("```")
            .filter(|_| is_fence_open(trimmed))
        {
            let lang = rest.trim();
            let lang = (!lang.is_empty()).then(|| lang.to_string());
            i += 1;
            let mut code_lines = Vec::new();
            while i < lines.len() {
                if lines[i].trim().starts_with("```") {
                    i += 1;
                    break;
                }
                code_lines.push(lines[i]);
                i += 1;
            }
            blocks.push(Block::CodeFence {
                lang,
                code: code_lines.join("\n"),
            });
            continue;
        }

        // Horizontal rule: ---, ***, ___
        if is_horizontal_rule(trimmed) {
            blocks.push(Block::HorizontalRule);
            i += 1;
            continue;
        }

        // Heading: #, ##, ###
        if let Some((level, text)) = parse_heading(trimmed) {
            blocks.push(Block::Heading {
                level,
                text: text.to_string(),
            });
            i += 1;
            continue;
        }

        // Blockquote: > ...
        if trimmed.starts_with('>') {
            let mut quote_lines = Vec::new();
            while i < lines.len() {
                let t = lines[i].trim();
                if let Some(rest) = t.strip_prefix('>') {
                    quote_lines.push(rest.trim_start().to_string());
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(Block::Blockquote(quote_lines.join("\n")));
            continue;
        }

        // Pipe table: header row followed by | --- | --- | separator.
        if i + 1 < lines.len() && is_table_header_and_sep(trimmed, lines[i + 1].trim()) {
            let headers = split_table_row(trimmed);
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() {
                let row_trimmed = lines[i].trim();
                if row_trimmed.is_empty() || !row_trimmed.contains('|') {
                    break;
                }
                let mut cells = split_table_row(row_trimmed);
                if cells.len() < headers.len() {
                    cells.resize(headers.len(), String::new());
                }
                rows.push(cells);
                i += 1;
            }
            blocks.push(Block::Table { headers, rows });
            continue;
        }

        // Unordered list: - item or * item. Blank lines and wrapped sentences
        // stay in the same list so a later item is not painted as its own list.
        if parse_unordered_item(trimmed).is_some() {
            let (items, next) = collect_list(&lines, i, ListKind::Unordered);
            i = next;
            blocks.push(Block::List {
                ordered: false,
                items,
            });
            continue;
        }

        // Ordered list: 1. item. The source marker is not the counter. Models
        // often write every step as "1." with a blank line or a sentence between.
        if parse_ordered_item(trimmed).is_some() {
            let (items, next) = collect_list(&lines, i, ListKind::Ordered);
            i = next;
            blocks.push(Block::List {
                ordered: true,
                items,
            });
            continue;
        }

        // Paragraph: join contiguous plain lines until blank line or block opener.
        let mut para = Vec::new();
        while i < lines.len() {
            let t = lines[i].trim();
            if t.is_empty()
                || is_fence_open(t)
                || t.starts_with('>')
                || is_horizontal_rule(t)
                || parse_heading(t).is_some()
                || parse_unordered_item(t).is_some()
                || parse_ordered_item(t).is_some()
                || (i + 1 < lines.len() && is_table_header_and_sep(t, lines[i + 1].trim()))
            {
                break;
            }
            para.push(t);
            i += 1;
        }
        if !para.is_empty() {
            blocks.push(Block::Paragraph(para.join(" ")));
        }
    }

    blocks
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let bytes = trimmed.as_bytes();
    if bytes.len() < 3 {
        return false;
    }
    let ch = bytes[0];
    if !matches!(ch, b'-' | b'*' | b'_') {
        return false;
    }
    let mut count = 0usize;
    for &b in bytes {
        if b == ch {
            count += 1;
        } else if b != b' ' {
            return false;
        }
    }
    count >= 3
}

fn is_table_header_and_sep(header: &str, sep: &str) -> bool {
    if !header.contains('|') || !sep.contains('|') {
        return false;
    }
    let h_cells = split_table_row(header);
    let s_cells = split_table_row(sep);
    if h_cells.is_empty() || s_cells.is_empty() {
        return false;
    }
    s_cells.iter().all(|cell| {
        let c = cell.trim().trim_matches(':');
        c.len() >= 3 && c.bytes().all(|b| b == b'-')
    })
}

fn split_table_row(line: &str) -> Vec<String> {
    let trimmed = line.trim().trim_matches('|');
    trimmed
        .split('|')
        .map(|cell| cell.trim().to_string())
        .collect()
}

fn parse_heading(trimmed: &str) -> Option<(u8, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=4).contains(&hashes) {
        let rest = &trimmed[hashes..];
        if let Some(text) = rest.strip_prefix(' ') {
            return Some((hashes as u8, text.trim()));
        }
    }
    None
}

fn parse_unordered_item(trimmed: &str) -> Option<&str> {
    trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .map(str::trim)
}

fn parse_ordered_item(trimmed: &str) -> Option<&str> {
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let rest = &trimmed[digits..];
    rest.strip_prefix(". ").map(str::trim)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListKind {
    Unordered,
    Ordered,
}

/// One list, including items split by a blank line or a following sentence.
/// A heading, fence, rule, quote, or the other list kind still ends it.
fn collect_list(lines: &[&str], start: usize, kind: ListKind) -> (Vec<String>, usize) {
    let Some(first) = item_text(lines[start], kind) else {
        return (Vec::new(), start);
    };
    let mut items = vec![first.to_string()];
    let mut i = start + 1;
    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            let mut j = i + 1;
            while j < lines.len() && lines[j].trim().is_empty() {
                j += 1;
            }
            if j < lines.len() && sibling_item(lines[j], kind).is_some() {
                i = j;
                continue;
            }
            break;
        }
        if let Some(item) = sibling_item(line, kind) {
            items.push(item.to_string());
            i += 1;
            continue;
        }
        if ends_list(line) {
            break;
        }
        let extra = line.trim();
        if let Some(last) = items.last_mut() {
            if !extra.is_empty() {
                if !last.is_empty() {
                    last.push(' ');
                }
                last.push_str(extra);
            }
        }
        i += 1;
    }
    (items, i)
}

fn item_text(line: &str, kind: ListKind) -> Option<&str> {
    let trimmed = line.trim();
    match kind {
        ListKind::Unordered => parse_unordered_item(trimmed),
        ListKind::Ordered => parse_ordered_item(trimmed),
    }
}

/// A same-kind marker indented at most three spaces. Deeper markers stay
/// inside the current item instead of starting a new counter.
fn sibling_item(line: &str, kind: ListKind) -> Option<&str> {
    if line.starts_with('\t') {
        return None;
    }
    let indent = line.bytes().take_while(|b| *b == b' ').count();
    if indent > 3 {
        return None;
    }
    item_text(line, kind)
}

/// A line that opens a code fence. A backtick fence's info string cannot contain a
/// backtick (CommonMark), so "```x```" on one line is an inline code span, not a fence
/// that would swallow the rest of the message.
fn is_fence_open(trimmed: &str) -> bool {
    let ticks = trimmed.bytes().take_while(|b| *b == b'`').count();
    ticks >= 3 && !trimmed[ticks..].contains('`')
}

fn ends_list(line: &str) -> bool {
    if line.starts_with('\t') {
        return false;
    }
    let indent = line.bytes().take_while(|b| *b == b' ').count();
    if indent > 3 {
        return false;
    }
    let trimmed = line.trim();
    is_fence_open(trimmed)
        || trimmed.starts_with('>')
        || is_horizontal_rule(trimmed)
        || parse_heading(trimmed).is_some()
        || parse_unordered_item(trimmed).is_some()
        || parse_ordered_item(trimmed).is_some()
}

/// Tokenizes one line of code into `(slice, SyntaxRole)` spans for dark-neon tinting.
pub fn highlight_code_line(lang: SyntaxLang, line: &str) -> Vec<(String, SyntaxRole)> {
    if line.is_empty() {
        return Vec::new();
    }
    if lang == SyntaxLang::Plain {
        return vec![(line.to_string(), SyntaxRole::Plain)];
    }
    if lang == SyntaxLang::Diff {
        return highlight_diff_line(line);
    }

    let mut out: Vec<(String, SyntaxRole)> = Vec::new();
    let bytes = line.as_bytes();
    let n = bytes.len();
    let mut i = 0;

    // C/C++ preprocessor directive at start of line.
    if lang == SyntaxLang::C && line.trim_start().starts_with('#') {
        return vec![(line.to_string(), SyntaxRole::Keyword)];
    }

    while i < n {
        let b = bytes[i];

        // Line comments
        if matches!(lang, SyntaxLang::Rust | SyntaxLang::C | SyntaxLang::Asm)
            && i + 1 < n
            && bytes[i] == b'/'
            && bytes[i + 1] == b'/'
        {
            push_span(&mut out, &line[i..], SyntaxRole::Comment);
            break;
        }
        if matches!(lang, SyntaxLang::Python | SyntaxLang::Shell) && b == b'#' {
            push_span(&mut out, &line[i..], SyntaxRole::Comment);
            break;
        }
        if lang == SyntaxLang::Asm && (b == b';' || b == b'#') {
            push_span(&mut out, &line[i..], SyntaxRole::Comment);
            break;
        }

        // String literals
        if b == b'"' || (b == b'\'' && !matches!(lang, SyntaxLang::Rust | SyntaxLang::Json)) {
            let quote = b;
            let start = i;
            i += 1;
            while i < n {
                if bytes[i] == b'\\' && i + 1 < n {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            let slice = &line[start..i];
            let role = if lang == SyntaxLang::Json {
                // Distinguish JSON object keys ("key":) from string values.
                let after = line[i..].trim_start();
                if after.starts_with(':') {
                    SyntaxRole::TypeOrReg
                } else {
                    SyntaxRole::StringLit
                }
            } else {
                SyntaxRole::StringLit
            };
            push_span(&mut out, slice, role);
            continue;
        }

        // Shell variables ($FOO) and CLI flags (--flag)
        if lang == SyntaxLang::Shell && b == b'$' {
            let start = i;
            i += 1;
            while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            push_span(&mut out, &line[start..i], SyntaxRole::TypeOrReg);
            continue;
        }
        if lang == SyntaxLang::Shell
            && b == b'-'
            && (i == 0 || bytes[i - 1].is_ascii_whitespace())
            && i + 1 < n
            && (bytes[i + 1] == b'-' || bytes[i + 1].is_ascii_alphabetic())
        {
            let start = i;
            i += 1;
            while i < n
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b'_')
            {
                i += 1;
            }
            push_span(&mut out, &line[start..i], SyntaxRole::TypeOrReg);
            continue;
        }

        // Numbers (hex 0x... or decimal)
        if b.is_ascii_digit()
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            let start = i;
            if b == b'0' && i + 1 < n && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X') {
                i += 2;
                while i < n && (bytes[i].is_ascii_hexdigit() || bytes[i] == b'_') {
                    i += 1;
                }
            } else {
                while i < n && (bytes[i].is_ascii_digit() || bytes[i] == b'.' || bytes[i] == b'_') {
                    i += 1;
                }
            }
            push_span(&mut out, &line[start..i], SyntaxRole::Number);
            continue;
        }

        // Identifiers / keywords / registers / types
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            // Include Rust macro `!`
            if lang == SyntaxLang::Rust && i < n && bytes[i] == b'!' {
                i += 1;
                push_span(&mut out, &line[start..i], SyntaxRole::TypeOrReg);
                continue;
            }
            let word = &line[start..i];
            let role = classify_word(lang, word);
            push_span(&mut out, word, role);
            continue;
        }

        // Advance one UTF-8 character as plain text.
        let ch_len = line[i..].chars().next().map_or(1, char::len_utf8);
        push_span(&mut out, &line[i..i + ch_len], SyntaxRole::Plain);
        i += ch_len;
    }

    out
}

fn highlight_diff_line(line: &str) -> Vec<(String, SyntaxRole)> {
    if line.starts_with("@@") {
        vec![(line.to_string(), SyntaxRole::DiffHunk)]
    } else if line.starts_with("+++") || line.starts_with("---") {
        vec![(line.to_string(), SyntaxRole::Comment)]
    } else if line.starts_with('+') {
        vec![(line.to_string(), SyntaxRole::DiffAdd)]
    } else if line.starts_with('-') {
        vec![(line.to_string(), SyntaxRole::DiffDel)]
    } else {
        vec![(line.to_string(), SyntaxRole::Plain)]
    }
}

fn push_span(out: &mut Vec<(String, SyntaxRole)>, text: &str, role: SyntaxRole) {
    if text.is_empty() {
        return;
    }
    if let Some((last_text, last_role)) = out.last_mut() {
        if *last_role == role {
            last_text.push_str(text);
            return;
        }
    }
    out.push((text.to_string(), role));
}

fn classify_word(lang: SyntaxLang, word: &str) -> SyntaxRole {
    match lang {
        SyntaxLang::Rust => {
            if matches!(
                word,
                "fn" | "let"
                    | "mut"
                    | "pub"
                    | "struct"
                    | "enum"
                    | "impl"
                    | "trait"
                    | "for"
                    | "while"
                    | "loop"
                    | "match"
                    | "if"
                    | "else"
                    | "return"
                    | "use"
                    | "mod"
                    | "crate"
                    | "self"
                    | "Self"
                    | "const"
                    | "static"
                    | "type"
                    | "where"
                    | "async"
                    | "await"
                    | "move"
                    | "ref"
                    | "in"
                    | "as"
                    | "unsafe"
                    | "extern"
                    | "true"
                    | "false"
            ) {
                SyntaxRole::Keyword
            } else if matches!(
                word,
                "u8" | "u16"
                    | "u32"
                    | "u64"
                    | "u128"
                    | "usize"
                    | "i8"
                    | "i16"
                    | "i32"
                    | "i64"
                    | "i128"
                    | "isize"
                    | "f32"
                    | "f64"
                    | "bool"
                    | "str"
                    | "String"
                    | "Vec"
                    | "Option"
                    | "Result"
                    | "Some"
                    | "None"
                    | "Ok"
                    | "Err"
                    | "Arc"
                    | "Mutex"
            ) {
                SyntaxRole::TypeOrReg
            } else {
                SyntaxRole::Plain
            }
        }
        SyntaxLang::C => {
            if matches!(
                word,
                "if" | "else"
                    | "for"
                    | "while"
                    | "do"
                    | "switch"
                    | "case"
                    | "default"
                    | "break"
                    | "continue"
                    | "return"
                    | "struct"
                    | "union"
                    | "enum"
                    | "typedef"
                    | "sizeof"
                    | "const"
                    | "static"
                    | "volatile"
                    | "extern"
                    | "inline"
                    | "class"
                    | "template"
                    | "namespace"
                    | "auto"
                    | "true"
                    | "false"
                    | "NULL"
                    | "nullptr"
            ) {
                SyntaxRole::Keyword
            } else if matches!(
                word,
                "void"
                    | "char"
                    | "short"
                    | "int"
                    | "long"
                    | "float"
                    | "double"
                    | "unsigned"
                    | "signed"
                    | "bool"
                    | "size_t"
                    | "uintptr_t"
                    | "uint8_t"
                    | "uint16_t"
                    | "uint32_t"
                    | "uint64_t"
                    | "int8_t"
                    | "int16_t"
                    | "int32_t"
                    | "int64_t"
            ) {
                SyntaxRole::TypeOrReg
            } else {
                SyntaxRole::Plain
            }
        }
        SyntaxLang::Python => {
            if matches!(
                word,
                "def"
                    | "class"
                    | "import"
                    | "from"
                    | "as"
                    | "return"
                    | "yield"
                    | "if"
                    | "elif"
                    | "else"
                    | "for"
                    | "while"
                    | "in"
                    | "not"
                    | "and"
                    | "or"
                    | "is"
                    | "None"
                    | "True"
                    | "False"
                    | "try"
                    | "except"
                    | "finally"
                    | "with"
                    | "raise"
                    | "pass"
                    | "break"
                    | "continue"
                    | "lambda"
                    | "async"
                    | "await"
            ) {
                SyntaxRole::Keyword
            } else {
                SyntaxRole::Plain
            }
        }
        SyntaxLang::Asm => {
            let lower = word.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "mov"
                    | "movzx"
                    | "movsx"
                    | "lea"
                    | "push"
                    | "pop"
                    | "call"
                    | "ret"
                    | "jmp"
                    | "je"
                    | "jne"
                    | "jz"
                    | "jnz"
                    | "jg"
                    | "jge"
                    | "jl"
                    | "jle"
                    | "ja"
                    | "jae"
                    | "jb"
                    | "jbe"
                    | "cmp"
                    | "test"
                    | "add"
                    | "sub"
                    | "mul"
                    | "imul"
                    | "div"
                    | "idiv"
                    | "and"
                    | "or"
                    | "xor"
                    | "not"
                    | "shl"
                    | "shr"
                    | "sar"
                    | "nop"
                    | "int"
                    | "syscall"
                    | "ldr"
                    | "str"
                    | "bl"
                    | "b"
                    | "cbz"
                    | "cbnz"
            ) {
                SyntaxRole::Keyword
            } else if matches!(
                lower.as_str(),
                "rax"
                    | "rbx"
                    | "rcx"
                    | "rdx"
                    | "rsi"
                    | "rdi"
                    | "rbp"
                    | "rsp"
                    | "rip"
                    | "r8"
                    | "r9"
                    | "r10"
                    | "r11"
                    | "r12"
                    | "r13"
                    | "r14"
                    | "r15"
                    | "eax"
                    | "ebx"
                    | "ecx"
                    | "edx"
                    | "esi"
                    | "edi"
                    | "ebp"
                    | "esp"
                    | "eip"
                    | "al"
                    | "bl"
                    | "cl"
                    | "dl"
                    | "sp"
                    | "lr"
                    | "pc"
                    | "x0"
                    | "x1"
                    | "x2"
                    | "x3"
            ) {
                SyntaxRole::TypeOrReg
            } else {
                SyntaxRole::Plain
            }
        }
        SyntaxLang::Shell => {
            if matches!(
                word,
                "if" | "then"
                    | "else"
                    | "elif"
                    | "fi"
                    | "for"
                    | "do"
                    | "done"
                    | "while"
                    | "case"
                    | "esac"
                    | "export"
                    | "local"
                    | "return"
                    | "echo"
                    | "cd"
                    | "git"
                    | "cargo"
                    | "python"
                    | "curl"
            ) {
                SyntaxRole::Keyword
            } else {
                SyntaxRole::Plain
            }
        }
        SyntaxLang::Json => {
            if matches!(word, "true" | "false" | "null") {
                SyntaxRole::Keyword
            } else {
                SyntaxRole::Plain
            }
        }
        SyntaxLang::Diff | SyntaxLang::Plain => SyntaxRole::Plain,
    }
}

pub(crate) fn role_color(role: SyntaxRole, _t: &Tokens) -> Color32 {
    match role {
        SyntaxRole::Plain => palette::CODE_TEXT,
        SyntaxRole::Keyword => palette::VIOLET_TEXT,
        SyntaxRole::TypeOrReg => palette::TEAL_TEXT,
        SyntaxRole::StringLit => palette::GREEN_TEXT,
        SyntaxRole::Number => palette::AMBER_TEXT,
        SyntaxRole::Comment => palette::TEXT_MUTED,
        SyntaxRole::DiffAdd => palette::DIFF_ADD_TEXT,
        SyntaxRole::DiffDel => palette::DIFF_DEL_TEXT,
        SyntaxRole::DiffHunk => palette::VIOLET_TEXT,
    }
}

fn build_code_layout_job(lang: SyntaxLang, lines: &[&str], t: &Tokens) -> LayoutJob {
    let mut job = LayoutJob::default();
    let font = FontId::monospace(11.6);
    for (idx, line) in lines.iter().enumerate() {
        let spans = highlight_code_line(lang, line);
        if spans.is_empty() {
            job.append(
                "",
                0.0,
                TextFormat {
                    font_id: font.clone(),
                    color: palette::CODE_TEXT,
                    line_height: Some(18.0),
                    ..Default::default()
                },
            );
        } else {
            for (text, role) in spans {
                let mut fmt = TextFormat {
                    font_id: font.clone(),
                    color: role_color(role, t),
                    italics: role == SyntaxRole::Comment,
                    line_height: Some(18.0),
                    ..Default::default()
                };
                if role == SyntaxRole::DiffAdd {
                    fmt.background = palette::DIFF_ADD_BG;
                } else if role == SyntaxRole::DiffDel {
                    fmt.background = palette::DIFF_DEL_BG;
                }
                job.append(&text, 0.0, fmt);
            }
        }
        if idx + 1 < lines.len() {
            job.append(
                "\n",
                0.0,
                TextFormat {
                    font_id: font.clone(),
                    color: palette::CODE_TEXT,
                    line_height: Some(18.0),
                    ..Default::default()
                },
            );
        }
    }
    job
}

/// Parses inline markdown (code, bold, italic, links) plus Petard deep-link tokens.
/// Without a workspace file index, no backtick token is promoted to a clickable project file.
pub fn parse_inlines(text: &str) -> Vec<Inline> {
    parse_inlines_with_index(text, None)
}

/// Parses inline markdown while verifying file-path candidates against `file_index`.
pub fn parse_inlines_with_index(
    text: &str,
    file_index: Option<&WorkspaceFileIndex>,
) -> Vec<Inline> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut buf = String::new();

    let flush_buf = |buf: &mut String, out: &mut Vec<Inline>| {
        if !buf.is_empty() {
            split_deep_links(buf, out);
            buf.clear();
        }
    };

    while i < bytes.len() {
        // Inline code: `...`, ``...``, matched by backtick run length; an unclosed run
        // is literal text.
        if bytes[i] == b'`' {
            match code_span_at(text, i) {
                Ok((code, end)) if !code.is_empty() => {
                    flush_buf(&mut buf, &mut out);
                    if let Some(tok) = classify_inline_code(code, file_index) {
                        out.push(tok);
                    }
                    i = end;
                }
                Ok((_, end)) | Err(end) => {
                    buf.push_str(&text[i..end]);
                    i = end;
                }
            }
            continue;
        }

        // Bold: **...** (unwrap **`code`** cleanly so models don't render raw backticks)
        if text[i..].starts_with("**") {
            if let Some(end_rel) = text[i + 2..].find("**") {
                let inner = &text[i + 2..i + 2 + end_rel];
                if !inner.is_empty() {
                    flush_buf(&mut buf, &mut out);
                    if inner.starts_with('`') && inner.ends_with('`') && inner.len() > 2 {
                        let code = &inner[1..inner.len() - 1];
                        if let Some(tok) = classify_inline_code(code, file_index) {
                            out.push(tok);
                        }
                    } else {
                        out.push(Inline::Bold(inner.to_string()));
                    }
                    i = i + 4 + end_rel;
                    continue;
                }
            }
        }

        // Italic: *...* (single asterisk, not followed by whitespace)
        if bytes[i] == b'*' && !text[i..].starts_with("**") {
            if let Some(end_rel) = text[i + 1..].find('*') {
                let inner = &text[i + 1..i + 1 + end_rel];
                if !inner.is_empty() && !inner.starts_with(' ') && !inner.ends_with(' ') {
                    flush_buf(&mut buf, &mut out);
                    out.push(Inline::Italic(inner.to_string()));
                    i = i + 2 + end_rel;
                    continue;
                }
            }
        }

        // Markdown link: [label](url)
        if bytes[i] == b'[' {
            if let Some((label, url, consumed)) = parse_link(&text[i..]) {
                flush_buf(&mut buf, &mut out);
                // `[header.rs](crates/ui/src/chat/header.rs:42)` is a file tag, not a web link.
                let file = file_index
                    .filter(|_| !url.contains("://"))
                    .and_then(|idx| idx.resolve_file(url));
                if let Some((resolved, line)) = file {
                    out.push(Inline::Path {
                        display: label.to_string(),
                        resolved,
                        line,
                    });
                } else {
                    out.push(Inline::Link {
                        label: label.to_string(),
                        url: url.to_string(),
                    });
                }
                i += consumed;
                continue;
            }
        }

        let ch = text[i..].chars().next().unwrap();
        buf.push(ch);
        i += ch.len_utf8();
    }

    flush_buf(&mut buf, &mut out);
    out
}

fn classify_inline_code(raw: &str, file_index: Option<&WorkspaceFileIndex>) -> Option<Inline> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(dl) = exact_deep_link(trimmed) {
        return Some(Inline::DeepLink(dl));
    }
    if let Some(idx) = file_index {
        if let Some((resolved, line)) = idx.resolve_file(trimmed) {
            return Some(Inline::Path {
                display: trimmed.to_string(),
                resolved,
                line,
            });
        }
    }
    if is_git_ref(trimmed, file_index) {
        return Some(Inline::GitRef(trimmed.to_string()));
    }
    Some(Inline::Code(trimmed.to_string()))
}

fn parse_link(s: &str) -> Option<(&str, &str, usize)> {
    let rest = s.strip_prefix('[')?;
    let close_bracket = rest.find(']')?;
    let label = &rest[..close_bracket];
    let after_bracket = &rest[close_bracket + 1..];
    let after_paren = after_bracket.strip_prefix('(')?;
    let close_paren = after_paren.find(')')?;
    let url = &after_paren[..close_paren];
    if label.is_empty() || url.is_empty() {
        return None;
    }
    let consumed = 1 + close_bracket + 2 + close_paren + 1;
    Some((label, url, consumed))
}

/// True when a backtick token (that did not resolve to a real workspace file) looks like a
/// slash-qualified git branch or ref such as `fix/top-bar-tabs-polish`,
/// `feat/redesign-top-header-tabs`, `origin/petard/rev-1`, or `petard/rev-1`.
pub fn is_git_ref(raw: &str, file_index: Option<&WorkspaceFileIndex>) -> bool {
    let s = raw.trim();
    if !(3..=200).contains(&s.len())
        || !s.contains('/')
        || s.starts_with('/')
        || s.ends_with('/')
        || s.contains("//")
        || s.contains("..")
        || s.contains("://")
        || s.contains('\\')
        || s.chars().any(char::is_whitespace)
    {
        return false;
    }
    if !s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'))
    {
        return false;
    }
    if file_index.is_some_and(|idx| idx.is_known_git_ref(s)) {
        return true;
    }
    let segs: Vec<&str> = s.split('/').collect();
    if segs.len() < 2
        || segs
            .iter()
            .any(|seg| seg.is_empty() || *seg == "." || *seg == "..")
    {
        return false;
    }
    let first = segs[0];
    // Strong remote / ref-namespace prefixes are always git refs.
    if matches!(first, "origin" | "upstream" | "refs" | "remotes" | "petard") {
        return true;
    }
    // Conventional branch prefixes: exclude tokens whose tail has a common source/doc file ext
    // so non-existent file paths stay neutral inline code rather than violet git refs.
    if matches!(
        first,
        "feat"
            | "feature"
            | "fix"
            | "bugfix"
            | "hotfix"
            | "chore"
            | "refactor"
            | "release"
            | "rel"
            | "revert"
            | "ci"
            | "perf"
            | "style"
            | "wip"
            | "exp"
            | "codex"
            | "dependabot"
            | "renovate"
            | "docs"
            | "test"
            | "tests"
            | "build"
    ) {
        let last = segs[segs.len() - 1];
        return !has_common_file_extension(last);
    }
    false
}

fn has_common_file_extension(segment: &str) -> bool {
    let Some((_, ext)) = segment.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "rs" | "c"
            | "h"
            | "cc"
            | "cpp"
            | "cxx"
            | "hpp"
            | "py"
            | "js"
            | "jsx"
            | "ts"
            | "tsx"
            | "md"
            | "toml"
            | "json"
            | "yml"
            | "yaml"
            | "txt"
            | "sh"
            | "bash"
            | "zsh"
            | "ps1"
            | "html"
            | "css"
            | "scss"
            | "svg"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "lock"
            | "sql"
            | "go"
            | "java"
            | "kt"
            | "rb"
            | "xml"
            | "ini"
            | "cfg"
            | "conf"
            | "log"
            | "patch"
            | "diff"
    )
}

fn windows_drive_rest(s: &str) -> Option<&str> {
    let mut chars = s.chars();
    let drive = chars.next()?;
    if !drive.is_ascii_alphabetic() || chars.next()? != ':' {
        return None;
    }
    let rest = &s[drive.len_utf8() + 1..];
    if rest.starts_with(['/', '\\']) {
        Some(rest)
    } else {
        None
    }
}

/// Checks whether a standalone token (such as an inline-code span) is a Petard deep link.
pub fn exact_deep_link(s: &str) -> Option<DeepLinkToken> {
    let trimmed = s.trim();
    if let Some((tok, len)) = match_deep_link_at(trimmed) {
        if len == trimmed.len() {
            return Some(tok);
        }
    }
    None
}

fn split_deep_links(s: &str, out: &mut Vec<Inline>) {
    let mut i = 0;
    let mut text_start = 0;
    let bytes = s.as_bytes();

    while i < bytes.len() {
        let at_boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_';
        if at_boundary {
            if let Some((tok, len)) = match_deep_link_at(&s[i..]) {
                let end = i + len;
                let end_ok = end == bytes.len()
                    || (!bytes[end].is_ascii_alphanumeric() && bytes[end] != b'_');
                if end_ok {
                    if i > text_start {
                        out.push(Inline::Text(s[text_start..i].to_string()));
                    }
                    out.push(Inline::DeepLink(tok));
                    i = end;
                    text_start = end;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }

    if text_start < s.len() {
        out.push(Inline::Text(s[text_start..].to_string()));
    }
}

fn match_deep_link_at(s: &str) -> Option<(DeepLinkToken, usize)> {
    // 1. Hex address: 0x[0-9a-fA-F]{4,16}
    if s.starts_with("0x") || s.starts_with("0X") {
        let hex_len = s[2..].bytes().take_while(|b| b.is_ascii_hexdigit()).count();
        if (4..=16).contains(&hex_len) {
            let raw = &s[..2 + hex_len];
            if let Ok(addr) = u64::from_str_radix(&s[2..2 + hex_len], 16) {
                return Some((
                    DeepLinkToken::Address {
                        raw: raw.to_string(),
                        addr,
                    },
                    2 + hex_len,
                ));
            }
        }
    }

    // 2. Op id: op-[0-9]{1,8}
    if let Some(rest) = s.strip_prefix("op-") {
        let dig = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if (1..=8).contains(&dig) {
            let raw = &s[..3 + dig];
            return Some((DeepLinkToken::OpId(raw.to_string()), 3 + dig));
        }
    }

    // 3. Review revision: Rev #<N> or rev #<N>
    if let Some(rest) = s.strip_prefix("Rev #").or_else(|| s.strip_prefix("rev #")) {
        let dig = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if (1..=6).contains(&dig) {
            if let Ok(rev) = rest[..dig].parse::<u32>() {
                let len = 5 + dig;
                return Some((
                    DeepLinkToken::ReviewRev {
                        raw: s[..len].to_string(),
                        rev,
                    },
                    len,
                ));
            }
        }
    }

    None
}

/// Extracts a clean plain-text preview snippet (stripping markdown markers) for the Turn Rail.
pub fn plain_snippet(markdown: &str) -> String {
    let blocks = parse_blocks(markdown);
    for b in &blocks {
        if let Block::Paragraph(p) = b {
            return strip_inline_markers(p);
        }
    }
    for b in &blocks {
        match b {
            Block::Heading { text, .. } => return strip_inline_markers(text),
            Block::List { items, .. } if !items.is_empty() => {
                return strip_inline_markers(&items[0]);
            }
            Block::Blockquote(q) => return strip_inline_markers(q),
            _ => {}
        }
    }
    strip_inline_markers(markdown)
}

/// The whole message as plain text, line by line: inline markers stripped, links as
/// `label (url)`, images as their alt text, headings and quotes without their markers,
/// list items keeping their number and indent (bullets as `- `), code fences as bare code,
/// tables as tab-separated rows. What "Copy as plain text" puts on the clipboard.
pub fn plain_text(markdown: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut in_fence = false;
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        let fence = if in_fence {
            trimmed.starts_with("```") || trimmed.starts_with("~~~")
        } else {
            is_fence_open(trimmed) || trimmed.starts_with("~~~")
        };
        if fence {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            out.push(line.to_string());
            continue;
        }
        let indent = &line[..line.len() - trimmed.len()];
        let body = trimmed.trim_end();
        // Horizontal rules and table separator rows carry no text.
        let rule = body.len() >= 3
            && body.chars().all(|c| matches!(c, '-' | '*' | '_' | ' '))
            && body.chars().filter(|c| !c.is_whitespace()).count() >= 3;
        let table_sep =
            body.starts_with('|') && body.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '));
        if rule || table_sep {
            continue;
        }
        let text = if let Some(rest) = heading_text(body) {
            plain_inline(rest)
        } else if let Some(rest) = body.strip_prefix('>') {
            plain_inline(rest.trim_start_matches('>').trim_start())
        } else if let Some(rest) = ["- ", "* ", "+ "].iter().find_map(|m| body.strip_prefix(m)) {
            format!("{indent}- {}", plain_inline(rest))
        } else if let Some((num, rest)) = ordered_item(body) {
            format!("{indent}{num}. {}", plain_inline(rest))
        } else if body.starts_with('|') {
            body.trim_matches('|')
                .split('|')
                .map(|cell| plain_inline(cell.trim()))
                .collect::<Vec<_>>()
                .join("	")
        } else {
            plain_inline(body)
        };
        out.push(text);
    }
    // Collapse runs of blank lines left by dropped markers.
    let mut lines: Vec<String> = Vec::new();
    for l in out {
        if l.trim().is_empty() && lines.last().is_none_or(|p| p.trim().is_empty()) {
            continue;
        }
        lines.push(l);
    }
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    lines.join(
        "
",
    )
}

/// First private-use code point standing in for a masked code span.
const CODE_SPAN_MARK: u32 = 0xF0000;

/// The code span whose opening backtick run starts at `open` (CommonMark): a run of N
/// backticks closes at the next run of exactly N, and one space is trimmed from each side
/// when both are there. `Ok((code, end))` with `end` past the closing run; an unclosed
/// run is text, `Err(end)` past the run.
fn code_span_at(text: &str, open: usize) -> Result<(&str, usize), usize> {
    let run_len = |s: &str| s.bytes().take_while(|b| *b == b'`').count();
    let n = run_len(&text[open..]);
    let start = open + n;
    let mut at = start;
    while let Some(i) = text[at..].find('`') {
        let m = run_len(&text[at + i..]);
        if m == n {
            let code = &text[start..at + i];
            let code = match code.strip_prefix(' ').and_then(|c| c.strip_suffix(' ')) {
                Some(inner) if !code.trim().is_empty() => inner,
                _ => code,
            };
            return Ok((code, at + i + m));
        }
        at += i + m;
    }
    Err(start)
}

/// Code spans swapped for one placeholder char each, so the other passes never touch
/// their content. Spans follow [`code_span_at`].
fn mask_code_spans(text: &str) -> (String, Vec<String>) {
    let mut out = String::new();
    let mut spans = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('`') {
        // A backslash-escaped backtick is literal: masked too, so no later pass reads it
        // as code.
        if rest[..open].ends_with('\\') {
            if let Some(mark) = char::from_u32(CODE_SPAN_MARK + spans.len() as u32) {
                out.push_str(&rest[..open - 1]);
                spans.push("`".to_string());
                out.push(mark);
                rest = &rest[open + 1..];
                continue;
            }
        }
        out.push_str(&rest[..open]);
        let mark = char::from_u32(CODE_SPAN_MARK + spans.len() as u32);
        match (code_span_at(rest, open), mark) {
            (Ok((code, end)), Some(mark)) => {
                spans.push(code.to_string());
                out.push(mark);
                rest = &rest[end..];
            }
            (Err(end), _) | (Ok((_, end)), None) => {
                out.push_str(&rest[open..end]);
                rest = &rest[end..];
            }
        }
    }
    out.push_str(rest);
    (out, spans)
}

fn unmask_code_spans(text: &str, spans: &[String]) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match (c as u32).checked_sub(CODE_SPAN_MARK) {
            Some(i) if (i as usize) < spans.len() => out.push_str(&spans[i as usize]),
            _ => out.push(c),
        }
    }
    out
}

/// `~~gone~~` → `gone`, only for a closed pair (code spans are masked before this).
fn strip_strikethrough(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find("~~") {
        let after = &rest[open + 2..];
        match after.find("~~") {
            Some(close) if close > 0 => {
                out.push_str(&rest[..open]);
                out.push_str(&after[..close]);
                rest = &after[close + 2..];
            }
            _ => break,
        }
    }
    out.push_str(rest);
    out
}

/// `<https://x>` → `https://x` (also `http:` and `mailto:`).
fn unwrap_autolinks(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        let after = &rest[open + 1..];
        let is_link = ["https://", "http://", "mailto:"]
            .iter()
            .any(|p| after.starts_with(p));
        match after.find('>') {
            Some(close) if is_link && !after[..close].contains(char::is_whitespace) => {
                out.push_str(&rest[..open]);
                out.push_str(&after[..close]);
                rest = &after[close + 1..];
            }
            _ => {
                out.push_str(&rest[..=open]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// `## Title` → `Title`.
fn heading_text(line: &str) -> Option<&str> {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&hashes) && line[hashes..].starts_with(' ') {
        Some(line[hashes..].trim())
    } else {
        None
    }
}

/// `12. text` → `("12", "text")`.
fn ordered_item(line: &str) -> Option<(&str, &str)> {
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 9 {
        return None;
    }
    let rest = line[digits..]
        .strip_prefix(". ")
        .or_else(|| line[digits..].strip_prefix(") "))?;
    Some((&line[..digits], rest))
}

/// One line's inline markers stripped, keeping its spacing; links read `label (url)` and
/// images (`![alt](url)`) their alt text.
fn plain_inline(text: &str) -> String {
    let (masked, spans) = mask_code_spans(text);
    unmask_code_spans(&plain_inline_masked(&masked), &spans)
}

fn plain_inline_masked(text: &str) -> String {
    let mut out = String::new();
    let text = unwrap_autolinks(&strip_strikethrough(text));
    for tok in parse_inlines(&text) {
        match tok {
            Inline::Text(s)
            | Inline::Bold(s)
            | Inline::Italic(s)
            | Inline::Code(s)
            | Inline::GitRef(s) => out.push_str(&s),
            Inline::Path { display, .. } => out.push_str(&display),
            Inline::Link { label, url } => {
                let label = plain_inline_masked(&label);
                if out.ends_with('!') {
                    out.pop();
                    out.push_str(&label);
                } else if label == url || url.is_empty() {
                    out.push_str(&label);
                } else {
                    out.push_str(&format!("{label} ({url})"));
                }
            }
            Inline::DeepLink(dl) => match dl {
                DeepLinkToken::Address { raw, .. } | DeepLinkToken::ReviewRev { raw, .. } => {
                    out.push_str(&raw);
                }
                DeepLinkToken::OpId(id) => out.push_str(&id),
                DeepLinkToken::FilePath { path, .. } => out.push_str(&path),
            },
        }
    }
    out
}

fn strip_inline_markers(text: &str) -> String {
    let mut out = String::new();
    for tok in parse_inlines(text) {
        match tok {
            Inline::Text(s)
            | Inline::Bold(s)
            | Inline::Italic(s)
            | Inline::Code(s)
            | Inline::GitRef(s) => {
                out.push_str(&s);
            }
            Inline::Path { display, .. } => out.push_str(&display),
            Inline::Link { label, .. } => out.push_str(&label),
            Inline::DeepLink(dl) => match dl {
                DeepLinkToken::Address { raw, .. } | DeepLinkToken::ReviewRev { raw, .. } => {
                    out.push_str(&raw);
                }
                DeepLinkToken::OpId(id) => out.push_str(&id),
                DeepLinkToken::FilePath { path, .. } => out.push_str(&path),
            },
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Clone, Copy)]
struct InlineStyle {
    text_size: f32,
    line_height: f32,
    chip_size: f32,
    text_color: Color32,
    bold_color: Color32,
    strong_base: bool,
}

impl InlineStyle {
    const PROSE: Self = Self {
        text_size: 14.0,
        line_height: 22.5,
        chip_size: 12.0,
        text_color: palette::TEXT_PRIMARY,
        bold_color: palette::TEXT_HEADING,
        strong_base: false,
    };

    fn heading(level: u8) -> Self {
        let (text_size, line_height, chip_size) = match level {
            1 => (19.0, 25.0, 15.5),
            2 => (17.5, 23.0, 14.5),
            3 => (17.0, 22.5, 14.0),
            _ => (15.5, 20.5, 13.0),
        };
        Self {
            text_size,
            line_height,
            chip_size,
            text_color: palette::TEXT_HEADING,
            bold_color: palette::TEXT_HEADING,
            strong_base: true,
        }
    }
}

struct InlineRenderCtx<'a> {
    msg_key: &'a str,
    copied_feedback: Option<&'a (String, Instant)>,
    file_index: Option<&'a WorkspaceFileIndex>,
    chip_seq: usize,
}

/// Renders Markdown into `ui` without a workspace file index (no backtick token opens the file
/// viewer modal). Prefer [`render_with_index`] when a workspace is open.
#[cfg(test)]
pub fn render(
    ui: &mut Ui,
    t: &Tokens,
    msg_key: &str,
    markdown: &str,
    copied_feedback: Option<&(String, Instant)>,
    expanded_code: &mut HashSet<String>,
) -> MarkdownOutput {
    render_with_index(
        ui,
        t,
        msg_key,
        markdown,
        copied_feedback,
        expanded_code,
        None,
    )
}

/// Renders Markdown into `ui`, verifying file-path chips against `file_index`, and reports
/// clicked deep-link chips and copied chips/code blocks.
pub fn render_with_index(
    ui: &mut Ui,
    t: &Tokens,
    msg_key: &str,
    markdown: &str,
    copied_feedback: Option<&(String, Instant)>,
    expanded_code: &mut HashSet<String>,
    file_index: Option<&WorkspaceFileIndex>,
) -> MarkdownOutput {
    let mut out = MarkdownOutput::default();
    let blocks = parse_blocks(markdown);
    if blocks.is_empty() {
        return out;
    }
    let mut rctx = InlineRenderCtx {
        msg_key,
        copied_feedback,
        file_index,
        chip_seq: 0,
    };

    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 10.0;
        for (idx, block) in blocks.into_iter().enumerate() {
            match block {
                Block::Heading { level, text } => {
                    if idx > 0 {
                        ui.add_space(4.0);
                    }
                    render_inlines_styled(
                        ui,
                        t,
                        &text,
                        InlineStyle::heading(level),
                        &mut rctx,
                        &mut out,
                    );
                }
                Block::Paragraph(text) => {
                    render_inlines_styled(ui, t, &text, InlineStyle::PROSE, &mut rctx, &mut out);
                }
                Block::Blockquote(text) => {
                    render_blockquote(ui, t, &text, &mut rctx, &mut out);
                }
                Block::HorizontalRule => {
                    let (rect, _) = ui.allocate_exact_size(
                        Vec2::new(ui.available_width().max(24.0), 8.0),
                        Sense::hover(),
                    );
                    let bar = egui::Rect::from_min_size(
                        egui::pos2(rect.left(), rect.center().y - 1.0),
                        Vec2::new(rect.width(), 2.0),
                    );
                    ui.painter()
                        .rect_filled(bar, CornerRadius::same(1), palette::SURFACE_2);
                }
                Block::List { ordered, items } => {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 7.0;
                        for (n, item) in items.into_iter().enumerate() {
                            let avail = ui.available_width();
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = 0.0;
                                if ordered {
                                    let gutter_w = 24.0;
                                    let (g_rect, _) = ui.allocate_exact_size(
                                        Vec2::new(gutter_w, 22.0),
                                        Sense::hover(),
                                    );
                                    ui.painter().text(
                                        egui::pos2(g_rect.right() - 6.0, g_rect.top() + 11.0),
                                        egui::Align2::RIGHT_CENTER,
                                        format!("{}.", n + 1),
                                        FontId::monospace(12.5),
                                        palette::TEXT_MUTED,
                                    );
                                    ui.vertical(|ui| {
                                        ui.set_width((avail - gutter_w).max(40.0));
                                        render_inlines_styled(
                                            ui,
                                            t,
                                            &item,
                                            InlineStyle::PROSE,
                                            &mut rctx,
                                            &mut out,
                                        );
                                    });
                                } else {
                                    // Match HTML `.prose li`: 18pt left indent, 4.5pt `#737B92` dot.
                                    let gutter_w = 20.0;
                                    let (g_rect, _) = ui.allocate_exact_size(
                                        Vec2::new(gutter_w, 22.0),
                                        Sense::hover(),
                                    );
                                    ui.painter().circle_filled(
                                        egui::pos2(g_rect.left() + 8.0, g_rect.top() + 11.0),
                                        2.25,
                                        palette::BULLET_DOT,
                                    );
                                    ui.vertical(|ui| {
                                        ui.set_width((avail - gutter_w).max(40.0));
                                        render_inlines_styled(
                                            ui,
                                            t,
                                            &item,
                                            InlineStyle::PROSE,
                                            &mut rctx,
                                            &mut out,
                                        );
                                    });
                                }
                            });
                        }
                    });
                }
                Block::Table { headers, rows } => {
                    render_table(ui, t, msg_key, idx, &headers, &rows, &mut rctx, &mut out);
                }
                Block::CodeFence { lang, code } => {
                    let copy_key = format!("code:{msg_key}:{idx}");
                    let just_copied = copied_feedback
                        .is_some_and(|(k, at)| k == &copy_key && at.elapsed() < COPY_FLASH);
                    let expanded = expanded_code.contains(&copy_key);
                    let (clicked_copy, toggle_expand) = render_code_fence(
                        ui,
                        t,
                        lang.as_deref(),
                        &code,
                        &copy_key,
                        just_copied,
                        expanded,
                    );
                    if clicked_copy {
                        ui.ctx().copy_text(code);
                        out.copied_key = Some(copy_key.clone());
                    }
                    if toggle_expand {
                        if expanded {
                            expanded_code.remove(&copy_key);
                        } else {
                            expanded_code.insert(copy_key);
                        }
                    }
                }
            }
        }
    });

    out
}

fn render_blockquote(
    ui: &mut Ui,
    t: &Tokens,
    text: &str,
    rctx: &mut InlineRenderCtx<'_>,
    out: &mut MarkdownOutput,
) {
    let resp = Frame::NONE
        .fill(palette::SURFACE_1)
        .corner_radius(palette::R_CTRL)
        .inner_margin(egui::Margin {
            left: 14,
            right: 12,
            top: 8,
            bottom: 8,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                for line in text.lines() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    render_inlines_styled(ui, t, line, InlineStyle::PROSE, rctx, out);
                }
            });
        });
    let bar = egui::Rect::from_min_size(
        resp.response.rect.min + Vec2::new(3.0, 5.0),
        Vec2::new(2.5, (resp.response.rect.height() - 10.0).max(4.0)),
    );
    ui.painter()
        .rect_filled(bar, CornerRadius::same(2), palette::VIOLET);
}

#[allow(clippy::too_many_arguments)]
fn render_table(
    ui: &mut Ui,
    t: &Tokens,
    msg_key: &str,
    block_idx: usize,
    headers: &[String],
    rows: &[Vec<String>],
    rctx: &mut InlineRenderCtx<'_>,
    out: &mut MarkdownOutput,
) {
    Frame::NONE
        .fill(CODE_BG)
        .corner_radius(palette::R_CARD)
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            egui::ScrollArea::horizontal()
                .id_salt(("md_table", msg_key, block_idx))
                .show(ui, |ui| {
                    egui::Grid::new(("md_table_grid", msg_key, block_idx))
                        .spacing([12.0, 4.0])
                        .striped(false)
                        .show(ui, |ui| {
                            for h in headers {
                                Frame::NONE
                                    .fill(TABLE_HEADER_BG)
                                    .corner_radius(CornerRadius::same(4))
                                    .inner_margin(egui::Margin::symmetric(8, 4))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(h)
                                                .size(12.5)
                                                .strong()
                                                .color(palette::TEXT_HEADING),
                                        );
                                    });
                            }
                            ui.end_row();
                            for (r_idx, row) in rows.iter().enumerate() {
                                let bg = if r_idx % 2 == 1 {
                                    TABLE_ROW_ALT_BG
                                } else {
                                    Color32::TRANSPARENT
                                };
                                for cell in row.iter().take(headers.len()) {
                                    Frame::NONE
                                        .fill(bg)
                                        .corner_radius(CornerRadius::same(3))
                                        .inner_margin(egui::Margin::symmetric(8, 3))
                                        .show(ui, |ui| {
                                            render_inlines_styled(
                                                ui,
                                                t,
                                                cell,
                                                InlineStyle::PROSE,
                                                rctx,
                                                out,
                                            );
                                        });
                                }
                                ui.end_row();
                            }
                        });
                });
        });
}

/// Balanced horizontal padding (5.5px) and tight vertical padding (1.5px) shared by every inline
/// tag chip across both body prose and headings.
const INLINE_CHIP_PAD_X: f32 = 5.5;
const INLINE_CHIP_PAD_Y: f32 = 1.5;

fn font_baseline_and_height(ui: &Ui, font: &FontId) -> (f32, f32) {
    ui.fonts(|f| {
        let g = f.layout_no_wrap("H".to_string(), font.clone(), Color32::WHITE);
        let row_h = g.size().y.max(f.row_height(font));
        let baseline = g
            .rows
            .first()
            .and_then(|r| r.glyphs.first())
            .map(|gl| gl.pos.y)
            .unwrap_or(row_h * 0.78);
        (baseline, row_h)
    })
}

struct InlineChipSpec<'a> {
    label: &'a str,
    bg: Color32,
    bg_hover: Color32,
    border: Color32,
    border_hover: Color32,
    fg: Color32,
    fg_hover: Color32,
    tooltip: String,
    just_copied: bool,
}

/// Unified inline pill chip used for all inline code spans, verified project file paths,
/// git branch/ref chips, and Petard deep links in both prose and headings.
///
/// Guarantees:
/// - Uniform `palette::R_CHIP` (5px) corner radius, crisp 1px inner border, tight `1.5px` vertical
///   and `5.5px` horizontal padding.
/// - Baseline alignment with the surrounding proportional text (`body_baseline`, `body_row_h`).
/// - Atomic wrapping so short/medium tags move cleanly to the next line without splitting or
///   leaving stray background slivers.
fn render_inline_chip(
    ui: &mut Ui,
    style: InlineStyle,
    body_baseline: f32,
    body_row_h: f32,
    spec: InlineChipSpec<'_>,
) -> egui::Response {
    let chip_font = FontId::monospace(style.chip_size);
    let max_row_w = ui.max_rect().width().max(48.0);
    let nowrap =
        ui.painter()
            .layout_no_wrap(spec.label.to_string(), chip_font.clone(), Color32::WHITE);
    let single_w = (nowrap.size().x + INLINE_CHIP_PAD_X * 2.0).ceil();

    let galley = if single_w <= max_row_w {
        if single_w > ui.available_size_before_wrap().x {
            ui.end_row();
        }
        nowrap
    } else {
        if ui.available_size_before_wrap().x < max_row_w * 0.9 {
            ui.end_row();
        }
        let wrap_w = (max_row_w - INLINE_CHIP_PAD_X * 2.0).max(24.0);
        ui.painter()
            .layout(spec.label.to_string(), chip_font, Color32::WHITE, wrap_w)
    };

    let chip_baseline = galley
        .rows
        .first()
        .and_then(|r| r.glyphs.first())
        .map(|gl| gl.pos.y)
        .unwrap_or(galley.size().y * 0.78);
    let text_top_offset = (body_baseline - chip_baseline).max(INLINE_CHIP_PAD_Y);
    let pill_top_offset = text_top_offset - INLINE_CHIP_PAD_Y;
    let pill_h = (galley.size().y + INLINE_CHIP_PAD_Y * 2.0).ceil();
    let slot_w = (galley.size().x + INLINE_CHIP_PAD_X * 2.0).ceil();
    let slot_h = body_row_h.max(pill_top_offset + pill_h).ceil();

    let (slot_rect, resp) = ui.allocate_exact_size(Vec2::new(slot_w, slot_h), Sense::click());
    let pill_rect = Rect::from_min_size(
        Pos2::new(slot_rect.left(), slot_rect.top() + pill_top_offset),
        Vec2::new(slot_w, pill_h),
    );

    if ui.is_rect_visible(pill_rect) {
        let hovered = resp.hovered();
        let (fill, border, ink) = if spec.just_copied {
            (palette::GREEN_TINT, COPIED_CHIP_BORDER, palette::GREEN_TEXT)
        } else if hovered {
            (spec.bg_hover, spec.border_hover, spec.fg_hover)
        } else {
            (spec.bg, spec.border, spec.fg)
        };
        ui.painter().rect(
            pill_rect,
            palette::R_CHIP,
            fill,
            Stroke::new(1.0_f32, border),
            StrokeKind::Inside,
        );
        ui.painter().galley(
            Pos2::new(
                pill_rect.left() + INLINE_CHIP_PAD_X,
                slot_rect.top() + text_top_offset,
            ),
            galley,
            ink,
        );

        if spec.just_copied {
            let badge_layer = ui.ctx().layer_painter(egui::LayerId::new(
                Order::Tooltip,
                Id::new("petard_inline_chip_copied_badge"),
            ));
            let bg_galley = badge_layer.layout_no_wrap(
                "Copied".to_string(),
                FontId::proportional(10.5),
                palette::GREEN_TEXT,
            );
            let bw = (bg_galley.size().x + 22.0).ceil();
            let bh = 18.0;
            let bx = (pill_rect.center().x - bw * 0.5).max(4.0);
            let by = (pill_rect.top() - bh - 4.0).max(4.0);
            let badge_rect = Rect::from_min_size(Pos2::new(bx, by), Vec2::new(bw, bh));
            badge_layer.rect(
                badge_rect,
                palette::R_CHIP,
                palette::GREEN_TINT,
                Stroke::new(1.0_f32, COPIED_CHIP_BORDER),
                StrokeKind::Inside,
            );
            palette::paint_glyph_icon(
                &badge_layer,
                Pos2::new(badge_rect.left() + 9.0, badge_rect.center().y),
                palette::GlyphIcon::Check,
                palette::GREEN_TEXT,
            );
            badge_layer.galley(
                Pos2::new(
                    badge_rect.left() + 16.0,
                    badge_rect.center().y - bg_galley.size().y * 0.5,
                ),
                bg_galley,
                palette::GREEN_TEXT,
            );
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
    }

    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let tip = if spec.just_copied {
        "Copied to clipboard".to_string()
    } else {
        spec.tooltip
    };
    resp.on_hover_text(tip)
}

/// Splits text into word-sized chunks (preserving trailing whitespace on each chunk) so
/// `horizontal_wrapped` flows words naturally across lines and wraps back to `x = 0`.
fn split_word_runs(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        while i < bytes.len() && !s[i..].chars().next().unwrap().is_whitespace() {
            i += s[i..].chars().next().unwrap().len_utf8();
        }
        while i < bytes.len() && s[i..].chars().next().unwrap().is_whitespace() {
            i += s[i..].chars().next().unwrap().len_utf8();
        }
        out.push(&s[start..i]);
    }
    out
}

/// A word run in the chip flow is one label: when it holds a find match (#273), the whole
/// run gets the match background.
fn find_mark(ui: &Ui, rt: RichText, chunk: &str) -> RichText {
    match crate::chat::find::term(ui.ctx()) {
        Some(term) if !crate::chat::find::find_ranges(chunk, &term).is_empty() => {
            rt.background_color(crate::chat::find::MATCH_BG)
        }
        _ => rt,
    }
}

fn render_inlines_styled(
    ui: &mut Ui,
    _t: &Tokens,
    text: &str,
    style: InlineStyle,
    rctx: &mut InlineRenderCtx<'_>,
    out: &mut MarkdownOutput,
) {
    let tokens = parse_inlines_with_index(text, rctx.file_index);
    let has_chips_or_links = tokens.iter().any(|tok| {
        matches!(
            tok,
            Inline::Code(_)
                | Inline::Path { .. }
                | Inline::GitRef(_)
                | Inline::Link { .. }
                | Inline::DeepLink(_)
        )
    });

    // Single-LayoutJob fast path ONLY for pure plain/bold/italic text with zero inline chips:
    // wraps natively with editorial line height and zero jagged sub-columns.
    if !has_chips_or_links {
        let mut job = LayoutJob::default();
        let body_font = FontId::proportional(style.text_size);
        for tok in tokens {
            match tok {
                Inline::Text(s) => {
                    job.append(
                        &s,
                        0.0,
                        TextFormat {
                            font_id: body_font.clone(),
                            color: style.text_color,
                            line_height: Some(style.line_height),
                            ..Default::default()
                        },
                    );
                }
                Inline::Bold(s) => {
                    job.append(
                        &s,
                        0.0,
                        TextFormat {
                            font_id: body_font.clone(),
                            color: style.bold_color,
                            line_height: Some(style.line_height),
                            ..Default::default()
                        },
                    );
                }
                Inline::Italic(s) => {
                    job.append(
                        &s,
                        0.0,
                        TextFormat {
                            font_id: body_font.clone(),
                            color: style.text_color,
                            italics: true,
                            line_height: Some(style.line_height),
                            ..Default::default()
                        },
                    );
                }
                Inline::Code(_)
                | Inline::Path { .. }
                | Inline::GitRef(_)
                | Inline::Link { .. }
                | Inline::DeepLink(_) => {}
            }
        }
        crate::chat::find::highlight_active(ui.ctx(), &mut job);
        ui.add(Label::new(job).wrap());
        return;
    }

    let body_font = FontId::proportional(style.text_size);
    let (body_baseline, body_row_h) = font_baseline_and_height(ui, &body_font);
    let row_start_x = ui.cursor().left();

    // Unified inline flow path (paragraphs and headings containing any inline code, file chip,
    // git-ref chip, link, or Petard deep link): every inline tag goes through `render_inline_chip`.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.spacing_mut().item_spacing.y = 4.0;
        for tok in tokens {
            match tok {
                Inline::Text(s) => {
                    for chunk in split_word_runs(&s) {
                        if chunk.trim().is_empty() && ui.cursor().left() <= row_start_x + 1.0 {
                            continue;
                        }
                        let mut rt = RichText::new(chunk)
                            .size(style.text_size)
                            .color(style.text_color);
                        if style.strong_base {
                            rt = rt.strong();
                        }
                        rt = find_mark(ui, rt, chunk);
                        ui.add(Label::new(rt).wrap_mode(egui::TextWrapMode::Extend));
                    }
                }
                Inline::Bold(s) => {
                    for chunk in split_word_runs(&s) {
                        if chunk.trim().is_empty() && ui.cursor().left() <= row_start_x + 1.0 {
                            continue;
                        }
                        let rt = RichText::new(chunk)
                            .size(style.text_size)
                            .strong()
                            .color(style.bold_color);
                        ui.add(
                            Label::new(find_mark(ui, rt, chunk))
                                .wrap_mode(egui::TextWrapMode::Extend),
                        );
                    }
                }
                Inline::Italic(s) => {
                    for chunk in split_word_runs(&s) {
                        if chunk.trim().is_empty() && ui.cursor().left() <= row_start_x + 1.0 {
                            continue;
                        }
                        let mut rt = RichText::new(chunk)
                            .size(style.text_size)
                            .italics()
                            .color(style.text_color);
                        if style.strong_base {
                            rt = rt.strong();
                        }
                        rt = find_mark(ui, rt, chunk);
                        ui.add(Label::new(rt).wrap_mode(egui::TextWrapMode::Extend));
                    }
                }
                Inline::Code(s) => {
                    let seq = rctx.chip_seq;
                    rctx.chip_seq += 1;
                    let copy_key = format!("chip:{}:{seq}", rctx.msg_key);
                    let just_copied = rctx
                        .copied_feedback
                        .is_some_and(|(k, at)| k == &copy_key && at.elapsed() < COPY_FLASH);
                    let resp = render_inline_chip(
                        ui,
                        style,
                        body_baseline,
                        body_row_h,
                        InlineChipSpec {
                            label: &s,
                            bg: INLINE_CODE_BG,
                            bg_hover: INLINE_CODE_BG_HOVER,
                            border: INLINE_CODE_BORDER,
                            border_hover: INLINE_CODE_BORDER_HOVER,
                            fg: palette::CODE_TEXT,
                            fg_hover: palette::TEXT_HEADING,
                            tooltip: format!("Click to copy `{s}`"),
                            just_copied,
                        },
                    );
                    if resp.clicked() {
                        ui.ctx().copy_text(s.clone());
                        out.copied_key = Some(copy_key);
                        out.copied_toast = Some(format!("Copied {s}"));
                    }
                }
                Inline::GitRef(branch) => {
                    let seq = rctx.chip_seq;
                    rctx.chip_seq += 1;
                    let copy_key = format!("chip:{}:{seq}", rctx.msg_key);
                    let just_copied = rctx
                        .copied_feedback
                        .is_some_and(|(k, at)| k == &copy_key && at.elapsed() < COPY_FLASH);
                    let resp = render_inline_chip(
                        ui,
                        style,
                        body_baseline,
                        body_row_h,
                        InlineChipSpec {
                            label: &branch,
                            bg: palette::VIOLET_TINT,
                            bg_hover: palette::VIOLET_TINT_HI,
                            border: GIT_REF_BORDER,
                            border_hover: GIT_REF_BORDER_HOVER,
                            fg: palette::VIOLET_TEXT,
                            fg_hover: palette::TEXT_HEADING,
                            tooltip: format!("Copy git ref `{branch}`"),
                            just_copied,
                        },
                    );
                    if resp.clicked() {
                        ui.ctx().copy_text(branch.clone());
                        out.copied_key = Some(copy_key);
                        out.copied_toast = Some(format!("Copied {branch}"));
                    }
                }
                Inline::Path {
                    display,
                    resolved,
                    line,
                } => {
                    let tip = match line {
                        Some(l) => format!("Open {resolved}:{l}"),
                        None => format!("Open {resolved}"),
                    };
                    let resp = render_inline_chip(
                        ui,
                        style,
                        body_baseline,
                        body_row_h,
                        InlineChipSpec {
                            label: &display,
                            bg: palette::TEAL_TINT,
                            bg_hover: palette::TEAL_TINT_HI,
                            border: FILE_CHIP_BORDER,
                            border_hover: FILE_CHIP_BORDER_HOVER,
                            fg: palette::TEAL_TEXT,
                            fg_hover: palette::TEAL_TEXT,
                            tooltip: tip,
                            just_copied: false,
                        },
                    );
                    // Middle-click opens it too: the file viewer is a popup over this page. The
                    // chip takes the press, so the transcript does not start autoscrolling.
                    crate::shell::claim_middle_press(ui, &resp);
                    if resp.clicked() || resp.middle_clicked() {
                        out.clicked_links.push(DeepLinkToken::FilePath {
                            path: resolved,
                            line,
                        });
                    }
                }
                Inline::Link { label, url } => {
                    // Word by word, like plain text: one non-wrapping label ran a long link
                    // past the column edge.
                    let mut clicked = false;
                    for chunk in split_word_runs(&label) {
                        if chunk.trim().is_empty() && ui.cursor().left() <= row_start_x + 1.0 {
                            continue;
                        }
                        let resp = ui
                            .add(
                                Label::new(
                                    RichText::new(chunk)
                                        .color(palette::TEAL_TEXT)
                                        .underline()
                                        .size(style.text_size),
                                )
                                .wrap_mode(egui::TextWrapMode::Extend)
                                .sense(Sense::click()),
                            )
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_text(&url);
                        crate::shell::claim_middle_press(ui, &resp);
                        // Middle-click opens it too: links already open in a browser tab.
                        clicked |= resp.clicked() || resp.middle_clicked();
                    }
                    if clicked {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                    }
                }
                Inline::DeepLink(dl) => {
                    let (label, bg, bg_hover, border, border_hover, fg, tip) = match &dl {
                        DeepLinkToken::Address { raw, .. } => (
                            raw.as_str(),
                            palette::TEAL_TINT,
                            palette::TEAL_TINT_HI,
                            FILE_CHIP_BORDER,
                            FILE_CHIP_BORDER_HOVER,
                            palette::TEAL_TEXT,
                            "Inspect address in Memory (middle-click: queue it, stay here)",
                        ),
                        DeepLinkToken::OpId(id) => (
                            id.as_str(),
                            palette::VIOLET_TINT,
                            palette::VIOLET_TINT_HI,
                            GIT_REF_BORDER,
                            GIT_REF_BORDER_HOVER,
                            palette::VIOLET_TEXT,
                            "Reveal op in Console (middle-click: queue it, stay here)",
                        ),
                        DeepLinkToken::ReviewRev { raw, .. } => (
                            raw.as_str(),
                            palette::AMBER_TINT,
                            palette::AMBER_TINT_HI,
                            AMBER_CHIP_BORDER,
                            AMBER_CHIP_BORDER_HOVER,
                            palette::AMBER_TEXT,
                            "Open Review revision",
                        ),
                        DeepLinkToken::FilePath { path, .. } => (
                            path.as_str(),
                            palette::TEAL_TINT,
                            palette::TEAL_TINT_HI,
                            FILE_CHIP_BORDER,
                            FILE_CHIP_BORDER_HOVER,
                            palette::TEAL_TEXT,
                            "Open file",
                        ),
                    };
                    let resp = render_inline_chip(
                        ui,
                        style,
                        body_baseline,
                        body_row_h,
                        InlineChipSpec {
                            label,
                            bg,
                            bg_hover,
                            border,
                            border_hover,
                            fg,
                            fg_hover: fg,
                            tooltip: tip.to_string(),
                            just_copied: false,
                        },
                    );
                    crate::shell::claim_middle_press(ui, &resp);
                    if resp.clicked() {
                        out.clicked_links.push(dl);
                    } else if resp.middle_clicked() {
                        match dl {
                            // Pages of their own: queue them and stay here.
                            DeepLinkToken::Address { .. } | DeepLinkToken::OpId(_) => {
                                out.background_links.push(dl);
                            }
                            // The file viewer and the Review dock open over this page.
                            DeepLinkToken::ReviewRev { .. } | DeepLinkToken::FilePath { .. } => {
                                out.clicked_links.push(dl);
                            }
                        }
                    }
                }
            }
        }
    });
}

fn split_path_and_line(raw: &str) -> (String, Option<usize>) {
    if let Some((base, tail)) = raw.rsplit_once(':') {
        let first = tail.split('-').next().unwrap_or(tail);
        if let Ok(line) = first.parse::<usize>() {
            if !base.is_empty() {
                return (base.to_string(), Some(line));
            }
        }
    }
    (raw.to_string(), None)
}

fn render_code_fence(
    ui: &mut Ui,
    t: &Tokens,
    lang: Option<&str>,
    code: &str,
    copy_key: &str,
    just_copied: bool,
    expanded: bool,
) -> (bool, bool) {
    let mut copied = false;
    let mut toggle_expand = false;
    let syntax = SyntaxLang::from_tag(lang);
    let all_lines: Vec<&str> = code.lines().collect();
    let total_lines = all_lines.len();
    let collapsible = total_lines > CODE_COLLAPSE_LINES;
    let visible_lines: &[&str] = if collapsible && !expanded {
        &all_lines[..CODE_COLLAPSE_LINES]
    } else {
        &all_lines
    };

    Frame::NONE
        .fill(CODE_HEADER_BG)
        .corner_radius(palette::R_CARD)
        .inner_margin(egui::Margin::same(6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            // Header strip matching `.artifact-head`: lang tag + line count + flat Copy button.
            ui.horizontal(|ui| {
                ui.add_space(4.0);
                let tag = lang.unwrap_or("text");
                ui.label(
                    RichText::new(tag)
                        .font(FontId::monospace(11.4))
                        .color(palette::TEXT_SECONDARY),
                );
                if collapsible {
                    ui.label(
                        RichText::new(format!("{total_lines} lines"))
                            .font(FontId::monospace(10.5))
                            .color(palette::TEXT_MUTED),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (icon, label, fg) = if just_copied {
                        (
                            Some(palette::GlyphIcon::Check),
                            "Copied",
                            palette::GREEN_TEXT,
                        )
                    } else {
                        (None, "Copy", palette::TEXT_MUTED)
                    };
                    if palette::subtle_icon_button(ui, icon, label, fg)
                        .on_hover_text("Copy code block")
                        .clicked()
                    {
                        copied = true;
                    }
                });
            });

            // Nested recessed `#0B0D13` code well (`r=7`).
            Frame::NONE
                .fill(CODE_BG)
                .corner_radius(palette::R_CTRL)
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    let mut job = build_code_layout_job(syntax, visible_lines, t);
                    crate::chat::find::highlight_active(ui.ctx(), &mut job);
                    egui::ScrollArea::horizontal()
                        .id_salt(("md_code", copy_key))
                        .show(ui, |ui| {
                            ui.add(Label::new(job));
                        });
                });

            if collapsible {
                ui.horizontal(|ui| {
                    ui.add_space(2.0);
                    let bar_label = if expanded {
                        "Collapse".to_string()
                    } else {
                        format!("Show all {total_lines} lines")
                    };
                    let resp = icons::disclosure_button(
                        ui,
                        expanded,
                        RichText::new(bar_label)
                            .font(FontId::monospace(11.0))
                            .color(palette::VIOLET_TEXT),
                        palette::VIOLET_TEXT,
                        palette::TEXT_HEADING,
                    );
                    if resp.clicked() {
                        toggle_expand = true;
                    }
                });
            }
        });
    (copied, toggle_expand)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendered_code_spans_match_backtick_runs() {
        let code_and_text = |s: &str| -> Vec<String> {
            parse_inlines(s)
                .into_iter()
                .map(|t| match t {
                    Inline::Code(c) => format!("code:{c}"),
                    Inline::Text(t) => t,
                    other => format!("{other:?}"),
                })
                .collect()
        };
        // Double and triple runs close only on a run of the same length: no stray ticks.
        assert_eq!(code_and_text("a ``b`` c"), ["a ", "code:b", " c"]);
        assert_eq!(
            code_and_text("```inline triple``` after"),
            ["code:inline triple", " after"]
        );
        assert_eq!(code_and_text("``x ` y`` z"), ["code:x ` y", " z"]);
        // An unclosed run stays literal and does not pair with a shorter later run.
        assert_eq!(code_and_text("an `` open `x`"), ["an `` open ", "code:x"]);
    }

    #[test]
    fn plain_text_cleans_link_labels_autolinks_and_strikethrough() {
        assert_eq!(
            plain_text("See [the **`len`** field](https://x.dev/a) at <https://x.dev/b>."),
            "See the len field (https://x.dev/a) at https://x.dev/b."
        );
        assert_eq!(plain_text("~~old~~ new, a < b > c"), "old new, a < b > c");
        assert_eq!(plain_text("keep my_var_name"), "keep my_var_name");
        assert_eq!(plain_text("run `~~x~~` and ~~drop~~"), "run ~~x~~ and drop");
        // Double-backtick spans keep their inner backticks and spaces (#268).
        assert_eq!(
            plain_text("``~~double `tick` ~~`` done"),
            "~~double `tick` ~~ done"
        );
        // A strike around a code span is still removed; the code stays verbatim.
        assert_eq!(
            plain_text("~~`a ~~ b` in strike~~ kept"),
            "a ~~ b in strike kept"
        );
        assert_eq!(plain_text("[`~~l~~`](http://u)"), "~~l~~ (http://u)");
        assert_eq!(plain_text("an ` unclosed tick"), "an ` unclosed tick");
        // Triple backticks closed on the same line are inline code, not a fence that
        // drops the line and everything after it.
        assert_eq!(
            plain_text("```inline triple``` after"),
            "inline triple after"
        );
        assert_eq!(plain_text("``` `` ```\nnext line"), "``\nnext line");
        // The rendered message keeps that line as text too, and later lines stay prose.
        let blocks = parse_blocks("```inline triple``` after\n\nnext paragraph");
        assert!(
            blocks.iter().all(|b| !matches!(b, Block::CodeFence { .. })),
            "{blocks:?}"
        );
        assert!(
            matches!(&blocks[..], [Block::Paragraph(a), Block::Paragraph(b)]
            if a.contains("inline triple") && b == "next paragraph")
        );
        // An escaped backtick is a literal backtick and opens no span.
        assert_eq!(plain_text(r"\`not code\` ~~s~~"), "`not code` s");
    }

    #[test]
    fn plain_text_strips_markers_but_keeps_structure() {
        let src = "## Root **cause**

The `len` field is *off* by one.

- first
  - nested
- second

3. third
4. fourth

```c
int x = 1;
```

---

| k | v |
|---|---|
| a | `1` |

> quoted a
> quoted b

See [the docs](https://example.com/x) and ![plot](out/plot.png).
hard
break";
        assert_eq!(
            plain_text(src),
            "Root cause

The len field is off by one.

- first
  - nested
- second

3. third
4. fourth

int x = 1;

k	v
a	1

quoted a
quoted b

See the docs (https://example.com/x) and plot.
hard
break"
        );
    }

    #[test]
    fn parses_headings_paragraphs_lists_tables_blockquotes_and_code_fences() {
        let src = "\
# Root Cause
Buffer overflow at `0x401000` in **main**.

> Watch `op-0014` before patching.

---

| Addr | Status |
| --- | --- |
| 0x401000 | patched |

- Check `op-0014`
- Review Rev #3

1. Patch bounds
2. Re-run golden

```c
int sum(int n) { return n; }
```";
        let blocks = parse_blocks(src);
        assert_eq!(blocks.len(), 8);
        assert!(matches!(&blocks[0], Block::Heading { level: 1, text } if text == "Root Cause"));
        assert!(matches!(&blocks[1], Block::Paragraph(_)));
        assert!(matches!(&blocks[2], Block::Blockquote(q) if q.contains("op-0014")));
        assert!(matches!(&blocks[3], Block::HorizontalRule));
        assert!(matches!(
            &blocks[4],
            Block::Table { headers, rows } if headers == &["Addr", "Status"] && rows.len() == 1
        ));
        assert!(matches!(
            &blocks[5],
            Block::List {
                ordered: false,
                items
            } if items.len() == 2
        ));
        assert!(matches!(
            &blocks[6],
            Block::List {
                ordered: true,
                items
            } if items.len() == 2
        ));
        assert!(matches!(
            &blocks[7],
            Block::CodeFence { lang: Some(l), .. } if l == "c"
        ));
    }

    #[test]
    fn ordered_items_stay_one_list_when_split_by_blanks_or_sentences() {
        let src = "\
1. Create a fine-grained token
Go to Developer settings.

1. Store the token

1. Use it for git push

Not a step.

- alpha

- beta
";
        let blocks = parse_blocks(src);
        assert!(
            matches!(
                &blocks[0],
                Block::List { ordered: true, items }
                    if items == &vec![
                        "Create a fine-grained token Go to Developer settings.".to_string(),
                        "Store the token".to_string(),
                        "Use it for git push".to_string(),
                    ]
            ),
            "{blocks:?}"
        );
        assert!(matches!(&blocks[1], Block::Paragraph(p) if p == "Not a step."));
        assert!(matches!(
            &blocks[2],
            Block::List { ordered: false, items } if items == &vec!["alpha".to_string(), "beta".to_string()]
        ));
    }

    #[test]
    fn a_heading_starts_a_fresh_ordered_list() {
        let src = "1. one\n\n1. two\n\n# Next\n\n1. again\n";
        let blocks = parse_blocks(src);
        assert!(matches!(
            &blocks[0],
            Block::List { ordered: true, items } if items.len() == 2
        ));
        assert!(matches!(&blocks[1], Block::Heading { level: 1, .. }));
        assert!(matches!(
            &blocks[2],
            Block::List { ordered: true, items } if items == &vec!["again".to_string()]
        ));
    }

    #[test]
    fn ordered_list_counters_increment_and_bullets_stay_bullets() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let md = "\
1. Create a fine-grained token
Go to Developer settings.

1. Store the token

1. Use it for git push

- alpha

- beta
";
        let mut expanded = HashSet::new();
        let out = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = render(ui, &t, "m", md, None, &mut expanded);
            });
        });
        let texts: Vec<String> = out
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                _ => None,
            })
            .collect();
        let numbers: Vec<&str> = texts
            .iter()
            .filter_map(|s| {
                let s = s.trim();
                (s.ends_with('.') && s.chars().next().is_some_and(|c| c.is_ascii_digit()))
                    .then_some(s)
            })
            .collect();
        assert_eq!(numbers, ["1.", "2.", "3."], "{texts:?}");
        let bullet_dots = out
            .shapes
            .iter()
            .filter(|c| {
                matches!(
                    &c.shape,
                    egui::Shape::Circle(circle) if circle.fill == palette::BULLET_DOT
                )
            })
            .count();
        assert!(
            bullet_dots >= 2,
            "expected painted circular bullet dots: {bullet_dots}"
        );
    }

    #[test]
    fn parses_inlines_and_deep_link_tokens() {
        let inlines = parse_inlines(
            "Patched **bounds** at 0x401000 via `op-0012` (Rev #4) and [docs](https://example.com).",
        );
        assert!(inlines
            .iter()
            .any(|t| matches!(t, Inline::Bold(s) if s == "bounds")));
        assert!(inlines.iter().any(|t| matches!(
            t,
            Inline::DeepLink(DeepLinkToken::Address { addr: 0x401000, .. })
        )));
        assert!(inlines
            .iter()
            .any(|t| matches!(t, Inline::DeepLink(DeepLinkToken::OpId(id)) if id == "op-0012")));
        assert!(inlines
            .iter()
            .any(|t| matches!(t, Inline::DeepLink(DeepLinkToken::ReviewRev { rev: 4, .. }))));
        assert!(inlines.iter().any(
            |t| matches!(t, Inline::Link { label, url } if label == "docs" && url == "https://example.com")
        ));
    }

    #[test]
    fn verified_workspace_files_become_file_tags_and_git_branches_do_not() {
        let idx = WorkspaceFileIndex::from_files(
            PathBuf::from("/fake/ws"),
            [
                "docs/info.md",
                "crates/ui/src/main.rs",
                "crates/ui/src/chat/header.rs",
                "crates/ui/src/chat/mod.rs",
                "crates/ui/src/review/mod.rs",
                "README.md",
            ],
        );

        let inlines = parse_inlines_with_index(
            "Read `docs/info.md`, `crates/ui/src/main.rs`, `./README.md`, `header.rs`, \
             `header.rs:42`, and `chat/mod.rs`. Ignore `nonexistent/foo.rs`, `mod.rs`, \
             `uint32_t`, `std::vector`, `foo()`, `https://example.com/docs/info.md`, and \
             branches `fix/top-bar-tabs-polish`, `feat/redesign-top-header-tabs`, \
             `origin/petard/rev-1`, `petard/rev-1`. `op-0012` stays a link.",
            Some(&idx),
        );

        let paths: Vec<(&str, &str, Option<usize>)> = inlines
            .iter()
            .filter_map(|t| match t {
                Inline::Path {
                    display,
                    resolved,
                    line,
                } => Some((display.as_str(), resolved.as_str(), *line)),
                _ => None,
            })
            .collect();
        assert_eq!(
            paths,
            [
                ("docs/info.md", "docs/info.md", None),
                ("crates/ui/src/main.rs", "crates/ui/src/main.rs", None),
                ("./README.md", "README.md", None),
                ("header.rs", "crates/ui/src/chat/header.rs", None),
                ("header.rs:42", "crates/ui/src/chat/header.rs", Some(42)),
                ("chat/mod.rs", "crates/ui/src/chat/mod.rs", None),
            ]
        );

        let git_refs: Vec<&str> = inlines
            .iter()
            .filter_map(|t| match t {
                Inline::GitRef(b) => Some(b.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            git_refs,
            [
                "fix/top-bar-tabs-polish",
                "feat/redesign-top-header-tabs",
                "origin/petard/rev-1",
                "petard/rev-1",
            ]
        );

        let code: Vec<&str> = inlines
            .iter()
            .filter_map(|t| match t {
                Inline::Code(c) => Some(c.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            code,
            [
                "nonexistent/foo.rs",
                "mod.rs",
                "uint32_t",
                "std::vector",
                "foo()",
                "https://example.com/docs/info.md",
            ]
        );
        assert!(inlines
            .iter()
            .any(|t| matches!(t, Inline::DeepLink(DeepLinkToken::OpId(id)) if id == "op-0012")));
    }

    #[test]
    fn without_workspace_index_no_token_is_treated_as_clickable_file() {
        let inlines = parse_inlines(
            "Check `docs/info.md`, `fix/top-bar-tabs-polish`, `origin/petard/rev-1`, and ` snapshot_ir `.",
        );
        assert!(
            !inlines.iter().any(|t| matches!(t, Inline::Path { .. })),
            "unverified tokens must never become clickable file paths: {inlines:?}"
        );
        assert!(inlines
            .iter()
            .any(|t| matches!(t, Inline::GitRef(b) if b == "fix/top-bar-tabs-polish")));
        assert!(inlines
            .iter()
            .any(|t| matches!(t, Inline::GitRef(b) if b == "origin/petard/rev-1")));
        assert!(
            inlines
                .iter()
                .any(|t| matches!(t, Inline::Code(c) if c == "snapshot_ir")),
            "leading/trailing whitespace inside inline code must be trimmed: {inlines:?}"
        );
    }

    #[test]
    fn unified_inline_chips_render_with_rounded_1px_border_in_prose_and_headings() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut expanded = HashSet::new();
        let idx = WorkspaceFileIndex::from_files(
            PathBuf::from("/fake/ws"),
            ["docs/info.md", "crates/ui/src/chat/header.rs"],
        );
        let md = "## Handling `409 branch_diverged`\n\n\
                  See `docs/info.md`, `header.rs`, `exec_test`, `chat::`, `snapshot_ir`, `project`, \
                  and branch `fix/top-bar-tabs-polish`.";
        let out = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = render_with_index(ui, &t, "m", md, None, &mut expanded, Some(&idx));
            });
        });

        let texts: Vec<String> = out
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(ts) => Some(ts.galley.text().to_string()),
                _ => None,
            })
            .collect();
        for want in [
            "409 branch_diverged",
            "docs/info.md",
            "header.rs",
            "exec_test",
            "chat::",
            "snapshot_ir",
            "project",
            "fix/top-bar-tabs-polish",
        ] {
            assert!(
                texts.iter().any(|s| s == want),
                "missing chip {want}: {texts:?}"
            );
        }

        // Verified file chips use teal tint with uniform R_CHIP rounding and 1px border.
        assert!(
            out.shapes.iter().any(|c| matches!(
                &c.shape,
                egui::Shape::Rect(r)
                    if r.fill == palette::TEAL_TINT
                        && r.corner_radius == palette::R_CHIP
                        && (r.stroke.width - 1.0).abs() < 0.01
            )),
            "verified file path must render as a rounded teal chip with 1px border"
        );
        // Git branch chips use distinct violet tint with uniform R_CHIP rounding and 1px border.
        assert!(
            out.shapes.iter().any(|c| matches!(
                &c.shape,
                egui::Shape::Rect(r)
                    if r.fill == palette::VIOLET_TINT
                        && r.corner_radius == palette::R_CHIP
                        && (r.stroke.width - 1.0).abs() < 0.01
            )),
            "git branch ref must render as a rounded violet chip with 1px border"
        );
        // Inline code chips (including heading tag `409 branch_diverged`) use SURFACE_2 with
        // uniform R_CHIP rounding and 1px border — never 0px sharp rectangles.
        let code_rects: Vec<_> = out
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Rect(r) if r.fill == INLINE_CODE_BG => Some(r),
                _ => None,
            })
            .collect();
        assert!(
            code_rects.len() >= 5,
            "expected rounded pill rects for all inline code tags (prose + heading): {}",
            code_rects.len()
        );
        assert!(
            code_rects
                .iter()
                .all(|r| r.corner_radius == palette::R_CHIP && (r.stroke.width - 1.0).abs() < 0.01),
            "every inline code chip must share uniform R_CHIP rounding and 1px border"
        );
    }

    #[test]
    fn clicking_git_branch_copies_instead_of_opening_file_modal() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut expanded = HashSet::new();
        let idx = WorkspaceFileIndex::from_files(PathBuf::from("/fake/ws"), ["docs/info.md"]);
        let md = "Branch `fix/top-bar-tabs-polish` is ready.";

        // First frame: locate the violet git-ref pill rect.
        let out1 = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = render_with_index(ui, &t, "m", md, None, &mut expanded, Some(&idx));
            });
        });
        let branch_rect = out1
            .shapes
            .iter()
            .find_map(|c| match &c.shape {
                egui::Shape::Rect(r) if r.fill == palette::VIOLET_TINT => Some(r.rect),
                _ => None,
            })
            .expect("violet git-ref chip rect");

        // Second frame: click center of the git-ref pill.
        let click_pos = branch_rect.center();
        let mut clicked_out = MarkdownOutput::default();
        let _ = ctx.run(
            egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(click_pos),
                    egui::Event::PointerButton {
                        pos: click_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos: click_pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    clicked_out =
                        render_with_index(ui, &t, "m", md, None, &mut expanded, Some(&idx));
                });
            },
        );

        assert!(
            clicked_out.clicked_links.is_empty(),
            "clicking git branch must never emit a FilePath link: {:?}",
            clicked_out.clicked_links
        );
        assert!(
            clicked_out.copied_key.is_some(),
            "clicking git branch must record copied_key"
        );
        assert_eq!(
            clicked_out.copied_toast.as_deref(),
            Some("Copied fix/top-bar-tabs-polish")
        );
    }

    #[test]
    fn sandbox_absolute_paths_and_file_links_become_file_tags() {
        let idx = WorkspaceFileIndex::from_files(
            PathBuf::from("/fake/ws"),
            ["crates/ui/src/chat/header.rs", "AGENTS.md"],
        );
        let tag = |raw: &str| match classify_inline_code(raw, Some(&idx)) {
            Some(Inline::Path { resolved, line, .. }) => Some((resolved, line)),
            _ => None,
        };
        assert_eq!(
            tag("/workspace/projects/p-x/crates/ui/src/chat/header.rs:12"),
            Some(("crates/ui/src/chat/header.rs".into(), Some(12)))
        );
        assert_eq!(
            tag("/workspace/AGENTS.md"),
            Some(("AGENTS.md".into(), None))
        );
        assert_eq!(tag("/workspace/projects/p-x/missing.rs"), None);
        assert_eq!(tag("/workspace/../etc/passwd"), None);

        let inlines = parse_inlines_with_index(
            "See [header.rs](crates/ui/src/chat/header.rs:7) and [docs](https://example.com).",
            Some(&idx),
        );
        assert!(
            inlines.iter().any(|t| matches!(
                t,
                Inline::Path { display, resolved, line: Some(7) }
                    if display == "header.rs" && resolved == "crates/ui/src/chat/header.rs"
            )),
            "{inlines:?}"
        );
        assert!(
            inlines
                .iter()
                .any(|t| matches!(t, Inline::Link { url, .. } if url == "https://example.com")),
            "{inlines:?}"
        );
    }

    #[test]
    fn clicking_verified_bare_filename_opens_resolved_workspace_path() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut expanded = HashSet::new();
        let idx = WorkspaceFileIndex::from_files(
            PathBuf::from("/fake/ws"),
            ["crates/ui/src/chat/header.rs"],
        );
        let md = "Updated `header.rs` for top-bar tabs.";

        let out1 = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = render_with_index(ui, &t, "m", md, None, &mut expanded, Some(&idx));
            });
        });
        let file_rect = out1
            .shapes
            .iter()
            .find_map(|c| match &c.shape {
                egui::Shape::Rect(r) if r.fill == palette::TEAL_TINT => Some(r.rect),
                _ => None,
            })
            .expect("teal verified file chip rect");

        let click_pos = file_rect.center();
        let mut clicked_out = MarkdownOutput::default();
        let _ = ctx.run(
            egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(click_pos),
                    egui::Event::PointerButton {
                        pos: click_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos: click_pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    clicked_out =
                        render_with_index(ui, &t, "m", md, None, &mut expanded, Some(&idx));
                });
            },
        );

        assert_eq!(
            clicked_out.clicked_links,
            vec![DeepLinkToken::FilePath {
                path: "crates/ui/src/chat/header.rs".to_string(),
                line: None,
            }]
        );
    }

    #[test]
    fn inline_chips_align_baseline_and_wrap_atomically_without_stray_slivers() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut expanded = HashSet::new();
        let md = "Check `snapshot_ir` after running `exec_test` on `chat::` helpers.";

        // Single-line wide layout: verify chip text baseline aligns with surrounding prose text.
        let wide_out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 200.0))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = render(ui, &t, "m", md, None, &mut expanded);
                });
            },
        );
        let baseline_of = |shapes: &[egui::epaint::ClippedShape], needle: &str| -> f32 {
            shapes
                .iter()
                .find_map(|c| match &c.shape {
                    egui::Shape::Text(ts) if ts.galley.text().trim() == needle => {
                        let gl = ts.galley.rows.first()?.glyphs.first()?;
                        Some(ts.pos.y + gl.pos.y)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing text shape {needle}"))
        };
        let prose_base = baseline_of(&wide_out.shapes, "Check");
        let chip_base = baseline_of(&wide_out.shapes, "snapshot_ir");
        assert!(
            (prose_base - chip_base).abs() <= 1.25,
            "inline chip baseline ({chip_base}) must align with prose baseline ({prose_base})"
        );

        // Narrow wrapping widths: ensure every inline code chip stays a single atomic pill
        // with no tiny stray sliver rect (< 20px wide) left on the prior line.
        for width in (140..=260).step_by(12) {
            let narrow_out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        Pos2::ZERO,
                        Vec2::new(width as f32, 300.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let _ = render(ui, &t, "m", md, None, &mut expanded);
                    });
                },
            );
            let chip_rects: Vec<Rect> = narrow_out
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Rect(r) if r.fill == INLINE_CODE_BG => Some(r.rect),
                    _ => None,
                })
                .collect();
            assert_eq!(
                chip_rects.len(),
                3,
                "width={width}: expected exactly 3 atomic chip rects, got {chip_rects:?}"
            );
            assert!(
                chip_rects
                    .iter()
                    .all(|r| r.width() >= 24.0 && r.height() <= 24.0),
                "width={width}: stray sliver or oversized chip rect detected: {chip_rects:?}"
            );
        }
    }

    #[test]
    fn syntax_tinting_classifies_rust_c_diff_and_json_tokens() {
        let rust_spans = highlight_code_line(
            SyntaxLang::Rust,
            "pub fn foo(x: u64) -> usize { 0x40 } // hi",
        );
        assert!(rust_spans
            .iter()
            .any(|(s, r)| s == "pub" && *r == SyntaxRole::Keyword));
        assert!(rust_spans
            .iter()
            .any(|(s, r)| s == "u64" && *r == SyntaxRole::TypeOrReg));
        assert!(rust_spans
            .iter()
            .any(|(s, r)| s == "0x40" && *r == SyntaxRole::Number));
        assert!(rust_spans
            .iter()
            .any(|(s, r)| s == "// hi" && *r == SyntaxRole::Comment));

        let c_spans = highlight_code_line(SyntaxLang::C, "return (uint32_t)0x10;");
        assert!(c_spans
            .iter()
            .any(|(s, r)| s == "return" && *r == SyntaxRole::Keyword));
        assert!(c_spans
            .iter()
            .any(|(s, r)| s == "uint32_t" && *r == SyntaxRole::TypeOrReg));
        assert!(c_spans
            .iter()
            .any(|(s, r)| s == "0x10" && *r == SyntaxRole::Number));

        let diff_add = highlight_code_line(SyntaxLang::Diff, "+  mov rax, 0x401000");
        assert_eq!(diff_add[0].1, SyntaxRole::DiffAdd);
        let diff_del = highlight_code_line(SyntaxLang::Diff, "-  nop");
        assert_eq!(diff_del[0].1, SyntaxRole::DiffDel);
        let diff_hunk = highlight_code_line(SyntaxLang::Diff, "@@ -1,3 +1,4 @@");
        assert_eq!(diff_hunk[0].1, SyntaxRole::DiffHunk);

        let json_spans =
            highlight_code_line(SyntaxLang::Json, r#"  "addr": "0x401000", "ok": true"#);
        assert!(json_spans
            .iter()
            .any(|(s, r)| s == "\"addr\"" && *r == SyntaxRole::TypeOrReg));
        assert!(json_spans
            .iter()
            .any(|(s, r)| s == "\"0x401000\"" && *r == SyntaxRole::StringLit));
        assert!(json_spans
            .iter()
            .any(|(s, r)| s == "true" && *r == SyntaxRole::Keyword));
    }

    #[test]
    fn long_code_fence_collapses_at_28_lines_and_expands_on_toggle() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let long_code = (1..=40)
            .map(|i| format!("let line_{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n");
        let md = format!("```rust\n{long_code}\n```");
        let mut expanded = HashSet::new();

        // Collapsed by default: shows "Show all 40 lines" and omits line_40.
        let out_collapsed = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let res = render(ui, &t, "m1", &md, None, &mut expanded);
                assert!(res.clicked_links.is_empty());
            });
        });
        let shapes_collapsed = format!("{:?}", out_collapsed.shapes);
        assert!(shapes_collapsed.contains("Show all 40 lines"));
        assert!(shapes_collapsed.contains("line_28"));
        assert!(!shapes_collapsed.contains("line_40"));

        // Expanded: shows "Collapse" and renders line_40.
        expanded.insert("code:m1:0".to_string());
        let out_expanded = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = render(ui, &t, "m1", &md, None, &mut expanded);
            });
        });
        let shapes_expanded = format!("{:?}", out_expanded.shapes);
        assert!(shapes_expanded.contains("Collapse"));
        assert!(shapes_expanded.contains("line_40"));
    }

    #[test]
    fn headless_render_handles_blocks_tables_and_code_fences_without_panicking() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut expanded = HashSet::new();
        let md = "## Summary\n> Check `0x401000`\n\n| Key | Val |\n| --- | --- |\n| op | `op-0001` |\n\n```asm\nmov rax, 0x401000 ; load\n```";
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let res = render(ui, &t, "m1", md, None, &mut expanded);
                assert!(res.clicked_links.is_empty());
                assert!(res.copied_key.is_none());
            });
        });
    }

    #[test]
    fn middle_click_queues_page_chips_and_opens_overlay_chips() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut expanded = HashSet::new();
        let idx = WorkspaceFileIndex::from_files(
            PathBuf::from("/fake/ws"),
            ["crates/ui/src/chat/header.rs"],
        );
        let md = "Wrote 0x401000 in op-0012, see `header.rs`.";
        let draw = |input: egui::RawInput, expanded: &mut HashSet<String>| {
            let mut res = MarkdownOutput::default();
            let full = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    res = render_with_index(ui, &t, "m", md, None, expanded, Some(&idx));
                });
            });
            (res, full)
        };
        let (_, first) = draw(egui::RawInput::default(), &mut expanded);
        let chip = |fill: Color32, nth: usize| {
            first
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Rect(r) if r.fill == fill => Some(r.rect.center()),
                    _ => None,
                })
                .nth(nth)
                .expect("chip rect")
        };
        let (addr, op, file) = (
            chip(palette::TEAL_TINT, 0),
            chip(palette::VIOLET_TINT, 0),
            chip(palette::TEAL_TINT, 1),
        );
        let click = |pos: Pos2, button: egui::PointerButton| egui::RawInput {
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        let middle = egui::PointerButton::Middle;

        let (res, _) = draw(click(addr, middle), &mut expanded);
        assert!(res.clicked_links.is_empty());
        assert!(matches!(
            res.background_links.as_slice(),
            [DeepLinkToken::Address { addr: 0x401000, .. }]
        ));
        let (res, _) = draw(click(op, middle), &mut expanded);
        assert!(res.clicked_links.is_empty());
        assert_eq!(
            res.background_links,
            vec![DeepLinkToken::OpId("op-0012".into())]
        );
        // The file viewer opens over the page: a middle-click opens it like a click.
        let (res, _) = draw(click(file, middle), &mut expanded);
        assert!(res.background_links.is_empty());
        assert_eq!(
            res.clicked_links,
            vec![DeepLinkToken::FilePath {
                path: "crates/ui/src/chat/header.rs".to_string(),
                line: None,
            }]
        );
        // A plain click still goes to the page.
        let (res, _) = draw(click(addr, egui::PointerButton::Primary), &mut expanded);
        assert!(res.background_links.is_empty());
        assert_eq!(res.clicked_links.len(), 1);
    }
}
