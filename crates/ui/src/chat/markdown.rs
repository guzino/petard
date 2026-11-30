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
    self, text::LayoutJob, Color32, CornerRadius, CursorIcon, FontId, Frame, Label, RichText,
    Sense, TextFormat, Ui, Vec2,
};
use std::collections::HashSet;
use std::time::{Duration, Instant};

const CODE_BG: Color32 = palette::INSET_BG;
const CODE_HEADER_BG: Color32 = palette::SURFACE_1;
const INLINE_CODE_BG: Color32 = palette::SURFACE_2;
const TABLE_HEADER_BG: Color32 = palette::SURFACE_1;
const TABLE_ROW_ALT_BG: Color32 = palette::SURFACE_2;
const COPY_FLASH: Duration = Duration::from_millis(1400);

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
    /// Backtick span that is a file path, painted as a `file` tag.
    Path(String),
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
    pub copied_key: Option<String>,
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
        if let Some(rest) = trimmed.strip_prefix("```") {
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
                || t.starts_with("```")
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

fn ends_list(line: &str) -> bool {
    if line.starts_with('\t') {
        return false;
    }
    let indent = line.bytes().take_while(|b| *b == b' ').count();
    if indent > 3 {
        return false;
    }
    let trimmed = line.trim();
    trimmed.starts_with("```")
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

fn role_color(role: SyntaxRole, _t: &Tokens) -> Color32 {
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
pub fn parse_inlines(text: &str) -> Vec<Inline> {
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
        // Inline code: `...`
        if bytes[i] == b'`' {
            if let Some(end_rel) = text[i + 1..].find('`') {
                let code = &text[i + 1..i + 1 + end_rel];
                if !code.is_empty() {
                    flush_buf(&mut buf, &mut out);
                    if let Some(dl) = exact_deep_link(code) {
                        out.push(Inline::DeepLink(dl));
                    } else if is_inline_file_path(code) {
                        out.push(Inline::Path(code.trim().to_string()));
                    } else {
                        out.push(Inline::Code(code.to_string()));
                    }
                    i = i + 2 + end_rel;
                    continue;
                }
            }
        }

        // Bold: **...** (unwrap **`code`** cleanly so models don't render raw backticks)
        if text[i..].starts_with("**") {
            if let Some(end_rel) = text[i + 2..].find("**") {
                let inner = &text[i + 2..i + 2 + end_rel];
                if !inner.is_empty() {
                    flush_buf(&mut buf, &mut out);
                    if inner.starts_with('`') && inner.ends_with('`') && inner.len() > 2 {
                        let code = &inner[1..inner.len() - 1];
                        if let Some(dl) = exact_deep_link(code) {
                            out.push(Inline::DeepLink(dl));
                        } else if is_inline_file_path(code) {
                            out.push(Inline::Path(code.trim().to_string()));
                        } else {
                            out.push(Inline::Code(code.to_string()));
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
                out.push(Inline::Link {
                    label: label.to_string(),
                    url: url.to_string(),
                });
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

/// True when a backtick span is a file path, such as `docs/info.md`.
/// Ordinary code (`uint32_t`, `main.rs`, `foo()`) stays inline code.
fn is_inline_file_path(raw: &str) -> bool {
    let s = raw.trim();
    if !(3..=300).contains(&s.len()) || s.chars().any(char::is_whitespace) {
        return false;
    }
    if s.contains("://") || s.starts_with("//") {
        return false;
    }
    let body = if let Some(rest) = windows_drive_rest(s) {
        strip_optional_line_suffix(rest)
    } else {
        let stripped = strip_optional_line_suffix(s);
        if stripped.contains(':') {
            return false;
        }
        stripped
    };
    if !body.contains('/') && !body.contains('\\') {
        return false;
    }
    if !s.chars().any(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    let mut names = Vec::new();
    for (idx, seg) in body.split(['/', '\\']).enumerate() {
        if seg.is_empty() {
            if idx == 0 {
                continue;
            }
            return false;
        }
        names.push(seg);
    }
    if names.len() < 2 {
        return false;
    }
    let last = names.len() - 1;
    names
        .iter()
        .enumerate()
        .all(|(i, seg)| path_segment_ok(seg, i == last))
}

fn strip_optional_line_suffix(s: &str) -> &str {
    if let Some((base, tail)) = s.rsplit_once(':') {
        if !base.is_empty()
            && !tail.is_empty()
            && tail.bytes().all(|b| b.is_ascii_digit() || b == b'-')
            && tail.bytes().any(|b| b.is_ascii_digit())
        {
            return base;
        }
    }
    s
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

fn path_segment_ok(seg: &str, last: bool) -> bool {
    if matches!(seg, "." | ".." | "~") {
        return !last;
    }
    if seg.starts_with('~') || seg.ends_with('.') || seg.is_empty() {
        return false;
    }
    seg.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+'))
        && seg.chars().any(|c| c.is_ascii_alphanumeric())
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

fn strip_inline_markers(text: &str) -> String {
    let mut out = String::new();
    for tok in parse_inlines(text) {
        match tok {
            Inline::Text(s)
            | Inline::Bold(s)
            | Inline::Italic(s)
            | Inline::Code(s)
            | Inline::Path(s) => {
                out.push_str(&s);
            }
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

/// Renders Markdown into `ui` and reports clicked deep-link chips and copied code blocks.
pub fn render(
    ui: &mut Ui,
    t: &Tokens,
    msg_key: &str,
    markdown: &str,
    copied_feedback: Option<&(String, Instant)>,
    expanded_code: &mut HashSet<String>,
) -> MarkdownOutput {
    let mut out = MarkdownOutput::default();
    let blocks = parse_blocks(markdown);
    if blocks.is_empty() {
        return out;
    }

    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 10.0;
        for (idx, block) in blocks.into_iter().enumerate() {
            match block {
                Block::Heading { level, text } => {
                    if idx > 0 {
                        ui.add_space(4.0);
                    }
                    let (size, lh) = match level {
                        1 => (19.0, 25.0),
                        2 => (17.5, 23.0),
                        3 => (17.0, 22.5),
                        _ => (15.5, 20.5),
                    };
                    let job = build_heading_layout_job(&text, size, lh);
                    ui.add(Label::new(job).wrap());
                }
                Block::Paragraph(text) => {
                    render_inlines(ui, t, &text, &mut out);
                }
                Block::Blockquote(text) => {
                    render_blockquote(ui, t, &text, &mut out);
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
                                        render_inlines(ui, t, &item, &mut out);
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
                                        render_inlines(ui, t, &item, &mut out);
                                    });
                                }
                            });
                        }
                    });
                }
                Block::Table { headers, rows } => {
                    render_table(ui, t, msg_key, idx, &headers, &rows, &mut out);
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

fn build_heading_layout_job(text: &str, size: f32, line_height: f32) -> LayoutJob {
    let mut job = LayoutJob::default();
    let base_font = FontId::proportional(size);
    let code_font = FontId::monospace((size - 1.5).max(11.5));
    for tok in parse_inlines(text) {
        match tok {
            Inline::Text(s) | Inline::Bold(s) => {
                job.append(
                    &s,
                    0.0,
                    TextFormat {
                        font_id: base_font.clone(),
                        color: palette::TEXT_HEADING,
                        line_height: Some(line_height),
                        ..Default::default()
                    },
                );
            }
            Inline::Italic(s) => {
                job.append(
                    &s,
                    0.0,
                    TextFormat {
                        font_id: base_font.clone(),
                        color: palette::TEXT_HEADING,
                        italics: true,
                        line_height: Some(line_height),
                        ..Default::default()
                    },
                );
            }
            Inline::Code(s) | Inline::Path(s) => {
                job.append(
                    &format!(" {s} "),
                    0.0,
                    TextFormat {
                        font_id: code_font.clone(),
                        color: palette::CODE_TEXT,
                        background: palette::SURFACE_2,
                        line_height: Some(line_height),
                        ..Default::default()
                    },
                );
            }
            Inline::Link { label, .. } => {
                job.append(
                    &label,
                    0.0,
                    TextFormat {
                        font_id: base_font.clone(),
                        color: palette::TEAL_TEXT,
                        line_height: Some(line_height),
                        ..Default::default()
                    },
                );
            }
            Inline::DeepLink(dl) => {
                let raw = match dl {
                    DeepLinkToken::Address { raw, .. } | DeepLinkToken::ReviewRev { raw, .. } => {
                        raw
                    }
                    DeepLinkToken::OpId(id) => id,
                    DeepLinkToken::FilePath { path, .. } => path,
                };
                job.append(
                    &format!(" {raw} "),
                    0.0,
                    TextFormat {
                        font_id: code_font.clone(),
                        color: palette::TEAL_TEXT,
                        background: palette::TEAL_TINT,
                        line_height: Some(line_height),
                        ..Default::default()
                    },
                );
            }
        }
    }
    job
}

fn render_blockquote(ui: &mut Ui, t: &Tokens, text: &str, out: &mut MarkdownOutput) {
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
                    render_inlines(ui, t, line, out);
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

fn render_table(
    ui: &mut Ui,
    t: &Tokens,
    msg_key: &str,
    block_idx: usize,
    headers: &[String],
    rows: &[Vec<String>],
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
                                            render_inlines(ui, t, cell, out);
                                        });
                                }
                                ui.end_row();
                            }
                        });
                });
        });
}

/// Extra width a chip frame adds around its label (inner margin, padding).
const CHIP_CHROME_W: f32 = 16.0;

/// Moves a non-wrapping chip of label width `label_w` to a new wrapped row when it would run
/// past the column edge. Returns `false` when it is wider than a whole row, so the caller
/// lets it wrap instead.
fn make_room_for_chip(ui: &mut Ui, label_w: f32) -> bool {
    let w = label_w + CHIP_CHROME_W;
    if w > ui.max_rect().width() {
        return false;
    }
    if w > ui.available_size_before_wrap().x {
        ui.end_row();
    }
    true
}

fn chip_label_w(ui: &Ui, text: &str, size: f32) -> f32 {
    ui.fonts(|f| {
        f.layout_no_wrap(text.to_string(), FontId::monospace(size), Color32::WHITE)
            .size()
            .x
    })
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

fn render_inlines(ui: &mut Ui, _t: &Tokens, text: &str, out: &mut MarkdownOutput) {
    let tokens = parse_inlines(text);
    let has_interactive = tokens.iter().any(|tok| {
        matches!(
            tok,
            Inline::Path(_) | Inline::Link { .. } | Inline::DeepLink(_)
        )
    });

    // Single-LayoutJob path for non-interactive prose (plain text, bold, italic, inline code):
    // wraps natively with editorial 1.6x line height and zero jagged sub-columns.
    if !has_interactive {
        let mut job = LayoutJob::default();
        let body_font = FontId::proportional(14.0);
        let code_font = FontId::monospace(12.0);
        for tok in tokens {
            match tok {
                Inline::Text(s) => {
                    job.append(
                        &s,
                        0.0,
                        TextFormat {
                            font_id: body_font.clone(),
                            color: palette::TEXT_PRIMARY,
                            line_height: Some(22.5),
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
                            color: palette::TEXT_HEADING,
                            line_height: Some(22.5),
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
                            color: palette::TEXT_PRIMARY,
                            italics: true,
                            line_height: Some(22.5),
                            ..Default::default()
                        },
                    );
                }
                Inline::Code(s) => {
                    job.append(
                        &format!(" {s} "),
                        0.0,
                        TextFormat {
                            font_id: code_font.clone(),
                            color: palette::CODE_TEXT,
                            background: INLINE_CODE_BG,
                            line_height: Some(22.5),
                            ..Default::default()
                        },
                    );
                }
                Inline::Path(_) | Inline::Link { .. } | Inline::DeepLink(_) => {}
            }
        }
        ui.add(Label::new(job).wrap());
        return;
    }

    // Mixed interactive path (contains clickable file chips, links, or deep links):
    // emit word-level runs with `item_spacing.x = 0.0` so text wraps seamlessly back to left edge
    // and punctuation hugs adjacent chips cleanly.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.spacing_mut().item_spacing.y = 4.0;
        for tok in tokens {
            match tok {
                Inline::Text(s) => {
                    for chunk in split_word_runs(&s) {
                        ui.add(
                            Label::new(
                                RichText::new(chunk).size(14.0).color(palette::TEXT_PRIMARY),
                            )
                            .wrap_mode(egui::TextWrapMode::Extend),
                        );
                    }
                }
                Inline::Bold(s) => {
                    for chunk in split_word_runs(&s) {
                        ui.add(
                            Label::new(
                                RichText::new(chunk)
                                    .size(14.0)
                                    .strong()
                                    .color(palette::TEXT_HEADING),
                            )
                            .wrap_mode(egui::TextWrapMode::Extend),
                        );
                    }
                }
                Inline::Italic(s) => {
                    for chunk in split_word_runs(&s) {
                        ui.add(
                            Label::new(
                                RichText::new(chunk)
                                    .size(14.0)
                                    .italics()
                                    .color(palette::TEXT_PRIMARY),
                            )
                            .wrap_mode(egui::TextWrapMode::Extend),
                        );
                    }
                }
                Inline::Code(s) => {
                    let fits = make_room_for_chip(ui, chip_label_w(ui, &s, 12.0));
                    Frame::NONE
                        .fill(INLINE_CODE_BG)
                        .corner_radius(palette::R_CHIP)
                        .inner_margin(egui::Margin::symmetric(6, 1))
                        .show(ui, |ui| {
                            ui.add(
                                Label::new(
                                    RichText::new(s)
                                        .font(FontId::monospace(12.0))
                                        .color(palette::CODE_TEXT),
                                )
                                .wrap_mode(if fits {
                                    egui::TextWrapMode::Extend
                                } else {
                                    egui::TextWrapMode::Wrap
                                }),
                            );
                        });
                }
                Inline::Path(path) => {
                    let label_w = chip_label_w(ui, &path, 11.8) + 14.0;
                    let _ = make_room_for_chip(ui, label_w);
                    let resp = palette::flat_pill_button(
                        ui,
                        &path,
                        FontId::monospace(11.8),
                        palette::TEAL_TINT,
                        palette::TEAL_TINT_HI,
                        palette::TEAL_TEXT,
                        palette::TEAL_TEXT,
                        Vec2::new(7.0, 1.5),
                        palette::R_CHIP,
                    )
                    .on_hover_text(format!("Open {path}"));
                    if resp.clicked() {
                        let (clean_path, line) = split_path_and_line(&path);
                        out.clicked_links.push(DeepLinkToken::FilePath {
                            path: clean_path,
                            line,
                        });
                    }
                }
                Inline::Link { label, url } => {
                    let resp = ui
                        .add(
                            Label::new(
                                RichText::new(label)
                                    .color(palette::TEAL_TEXT)
                                    .underline()
                                    .size(14.0),
                            )
                            .wrap_mode(egui::TextWrapMode::Extend)
                            .sense(Sense::click()),
                        )
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text(&url);
                    if resp.clicked() {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                    }
                }
                Inline::DeepLink(dl) => {
                    let (label, bg, bg_hover, fg, tip) = match &dl {
                        DeepLinkToken::Address { raw, .. } => (
                            raw.as_str(),
                            palette::TEAL_TINT,
                            palette::TEAL_TINT_HI,
                            palette::TEAL_TEXT,
                            "Inspect address in Memory",
                        ),
                        DeepLinkToken::OpId(id) => (
                            id.as_str(),
                            palette::VIOLET_TINT,
                            palette::VIOLET_TINT_HI,
                            palette::VIOLET_TEXT,
                            "Reveal op in Console",
                        ),
                        DeepLinkToken::ReviewRev { raw, .. } => (
                            raw.as_str(),
                            palette::AMBER_TINT,
                            palette::AMBER_TINT_HI,
                            palette::AMBER_TEXT,
                            "Open Review revision",
                        ),
                        DeepLinkToken::FilePath { path, .. } => (
                            path.as_str(),
                            palette::TEAL_TINT,
                            palette::TEAL_TINT_HI,
                            palette::TEAL_TEXT,
                            "Open file",
                        ),
                    };
                    make_room_for_chip(ui, chip_label_w(ui, label, 11.8));
                    let resp = palette::flat_pill_button(
                        ui,
                        label,
                        FontId::monospace(11.8),
                        bg,
                        bg_hover,
                        fg,
                        fg,
                        Vec2::new(7.0, 1.5),
                        palette::R_CHIP,
                    )
                    .on_hover_text(tip);
                    if resp.clicked() {
                        out.clicked_links.push(dl);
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
                    let job = build_code_layout_job(syntax, visible_lines, t);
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
    fn backtick_paths_become_file_tags_and_other_code_stays_code() {
        let inlines = parse_inlines(
            "Read `docs/info.md`, `crates/ui/src/main.rs`, `./README.md`, `../docs/info.md`, \
             and `C:\\repos\\petard\\README.md`. Keep `main.rs`, `uint32_t`, `std::vector`, \
             `foo()`, and `https://example.com/docs/info.md` as code. `op-0012` stays a link.",
        );
        let paths: Vec<&str> = inlines
            .iter()
            .filter_map(|t| match t {
                Inline::Path(p) => Some(p.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            paths,
            [
                "docs/info.md",
                "crates/ui/src/main.rs",
                "./README.md",
                "../docs/info.md",
                "C:\\repos\\petard\\README.md",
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
                "main.rs",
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
    fn file_path_tag_paints_a_file_label_and_leaves_plain_code() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut expanded = HashSet::new();
        let md = "See `docs/info.md` and `uint32_t`.";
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
        assert!(
            texts.iter().any(|s| s.contains("docs/info.md")),
            "{texts:?}"
        );
        assert!(texts.iter().any(|s| s.contains("uint32_t")), "{texts:?}");
        assert!(
            out.shapes.iter().any(|c| matches!(
                &c.shape,
                egui::Shape::Rect(r) if r.fill == crate::chat::palette::TEAL_TINT && r.stroke.width == 0.0
            )),
            "file path renders as a borderless teal chip"
        );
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
}
