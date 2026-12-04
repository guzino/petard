// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Builds the Facts index from one walk: safe reads, frontmatter metadata, link / trust /
//! override state, pointer and duplicate detection, and redacted MCP server configs.

use super::compile;
use super::detect::{self, Fnv64, Found, Spec, WalkOut};
use super::frontmatter::{self, Frontmatter};
use super::glob;
use super::model::*;
use super::store::{self, FactsOverrides};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const MAX_FILE_BYTES: u64 = 256 * 1024;
/// Items larger than this omit `body` / `raw_text` in list responses.
pub const LIST_BODY_MAX: usize = 8 * 1024;
const PREVIEW_MAX: usize = 120;
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// The project being indexed.
#[derive(Debug, Clone)]
pub struct ProjectRef {
    pub id: String,
    pub kind: String,
    pub root: PathBuf,
}

pub enum ScanOutcome {
    /// Fingerprint matches the previous scan; nothing was parsed.
    Unchanged,
    Built {
        fingerprint: u64,
        index: Box<FactsIndex>,
    },
}

/// Walks the project; parses only when the fingerprint differs from `prev` (or `force`).
/// The returned index has `scan_epoch` 0; the caller stamps it.
pub fn scan(project: &ProjectRef, prev: Option<u64>, force: bool) -> ScanOutcome {
    let walked = detect::walk(&project.root);
    let (overrides, overrides_raw, overrides_diag) = store::load(&project.root);
    let mut h = Fnv64::new();
    h.write(&walked.fingerprint().to_le_bytes());
    h.write(&overrides_raw);
    let fingerprint = h.finish();
    if !force && prev == Some(fingerprint) {
        return ScanOutcome::Unchanged;
    }
    let index = Box::new(build(project, walked, &overrides, overrides_diag));
    ScanOutcome::Built { fingerprint, index }
}

fn build(
    project: &ProjectRef,
    walked: WalkOut,
    overrides: &FactsOverrides,
    overrides_diag: Option<Diagnostic>,
) -> FactsIndex {
    let root_canon = project
        .root
        .canonicalize()
        .unwrap_or_else(|_| project.root.clone());
    let trusted = store::is_trusted(&project.kind, overrides);
    let mut warnings = walked.warnings;
    warnings.extend(overrides_diag);

    let mut all: Vec<FactItem> = walked
        .facts
        .iter()
        .map(|(f, s)| build_item(&root_canon, f, s, overrides, trusted))
        .collect();
    mark_copies(&mut all, overrides);
    let known: HashMap<String, String> = all
        .iter()
        .filter(|i| i.link_mode != LinkMode::Detected)
        .map(|i| (i.rel_path.clone(), i.id.clone()))
        .collect();
    mark_duplicates(&mut all, &known);

    let (mut items, mut detected_items): (Vec<FactItem>, Vec<FactItem>) = all
        .into_iter()
        .partition(|i| i.link_mode != LinkMode::Detected);
    items.sort_by(|a, b| {
        (a.precedence, depth(&a.rel_path), &a.rel_path).cmp(&(
            b.precedence,
            depth(&b.rel_path),
            &b.rel_path,
        ))
    });
    detected_items.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    for meta in items
        .iter_mut()
        .chain(detected_items.iter_mut())
        .filter_map(|i| i.rule_meta.as_mut())
        .filter(|m| !m.globs.is_empty())
    {
        meta.matched_files_count = Some(glob::count_matches(&meta.globs, &walked.files));
    }
    let detected = detected_items
        .iter()
        .map(|i| DetectedFile {
            id: i.id.clone(),
            rel_path: i.rel_path.clone(),
            suggested_kind: i.kind,
            origin: i.origin,
            tier: i.tier,
            size_bytes: i.size_bytes,
            preview_line: preview_line(i.body.as_deref().unwrap_or("")),
            ignored: overrides.is_ignored(&i.rel_path),
        })
        .collect();

    let mut mcp_servers = Vec::new();
    for (f, origin) in &walked.mcp {
        match read_mcp(&root_canon, f, *origin) {
            Ok(mut servers) => mcp_servers.append(&mut servers),
            Err(msg) => warnings.push(Diagnostic::warn(
                "mcp_config_invalid",
                format!("{}: {msg}", f.rel),
                None,
            )),
        }
    }

    let budget = compile::compile(&items, compile::budget_chars(overrides.budget_chars)).report();
    let index_hash = index_hash(&items, trusted, budget.cap_chars);
    FactsIndex {
        project_id: project.id.clone(),
        project_root: project.root.display().to_string(),
        scan_epoch: 0,
        scanned_at_unix: 0,
        index_hash,
        trusted,
        items,
        detected,
        detected_items,
        tools: Vec::new(),
        detached_tools: super::tools::effective_detached(&overrides.detached_tools()),
        mcp_servers,
        budget,
        warnings,
    }
}

fn depth(rel: &str) -> usize {
    rel.matches('/').count()
}

/// `.petard/` copies recorded in `facts.json`: provenance plus whether the source file
/// changed since the copy (or is gone).
fn mark_copies(all: &mut [FactItem], overrides: &FactsOverrides) {
    if overrides.copies.is_empty() {
        return;
    }
    let etags: HashMap<String, String> = all
        .iter()
        .map(|i| (i.rel_path.clone(), i.etag.clone()))
        .collect();
    for item in all.iter_mut().filter(|i| i.link_mode == LinkMode::Petard) {
        let Some(rec) = overrides.copies.get(&item.rel_path) else {
            continue;
        };
        item.link_mode = LinkMode::Copied;
        item.imported_from = Some(rec.from.clone());
        item.source_diverged = match etags.get(&rec.from) {
            Some(etag) => *etag != rec.from_etag,
            None => {
                item.warnings.push(Diagnostic::info(
                    "copy_source_missing",
                    format!("{} (the copied source) is no longer on disk", rec.from),
                    None,
                ));
                true
            }
        };
    }
}

/// Hash of everything that changes the compiled prompt.
fn index_hash(items: &[FactItem], trusted: bool, budget_chars: u32) -> String {
    let mut h = Fnv64::new();
    h.write(&[trusted as u8]);
    h.write(&budget_chars.to_le_bytes());
    for i in items {
        h.write(i.id.as_bytes());
        h.write(i.etag.as_bytes());
        h.write(&[i.enabled as u8]);
        h.write(&i.precedence.to_le_bytes());
        h.write(i.duplicate_of.as_deref().unwrap_or("").as_bytes());
        h.write(&[0xff]);
    }
    format!("fnv64:{:016x}", h.finish())
}

struct ReadOut {
    bytes: Option<Vec<u8>>,
    read_only_reason: Option<&'static str>,
    diag: Option<Diagnostic>,
}

/// Reads one candidate. Symlinks must resolve inside the root; oversize files are not read.
fn read_bounded(root_canon: &Path, f: &Found) -> ReadOut {
    let fail = |reason: &'static str, diag: Diagnostic| ReadOut {
        bytes: None,
        read_only_reason: Some(reason),
        diag: Some(diag),
    };
    if f.is_symlink {
        let inside = f
            .full
            .canonicalize()
            .is_ok_and(|t| t.starts_with(root_canon));
        if !inside {
            return fail(
                "symlink_escape",
                Diagnostic::error(
                    "symlink_escape",
                    "symlink points outside the project; content not read",
                    None,
                ),
            );
        }
    }
    if f.len > MAX_FILE_BYTES {
        return fail(
            "too_large",
            Diagnostic::warn(
                "too_large",
                format!(
                    "{} bytes exceeds the 256 KiB Facts limit; content not read",
                    f.len
                ),
                None,
            ),
        );
    }
    match fs::read(&f.full) {
        Ok(b) if b.len() as u64 <= MAX_FILE_BYTES => ReadOut {
            bytes: Some(b),
            read_only_reason: None,
            diag: None,
        },
        Ok(_) => fail(
            "too_large",
            Diagnostic::warn("too_large", "file grew past 256 KiB while reading", None),
        ),
        Err(e) => fail(
            "unreadable",
            Diagnostic::error("unreadable", format!("read failed: {e}"), None),
        ),
    }
}

fn build_item(
    root_canon: &Path,
    f: &Found,
    spec: &Spec,
    overrides: &FactsOverrides,
    trusted: bool,
) -> FactItem {
    let id = format!("{}:{}:{}", spec.kind.as_str(), spec.origin.as_str(), f.rel);
    let mut warnings = Vec::new();
    let read = read_bounded(root_canon, f);
    warnings.extend(read.diag);
    let mut read_only_reason = read.read_only_reason.map(str::to_string);

    let (etag, text, has_bom) = match &read.bytes {
        Some(bytes) => {
            let has_bom = bytes.starts_with(UTF8_BOM);
            let content = if has_bom { &bytes[3..] } else { &bytes[..] };
            let text = match std::str::from_utf8(content) {
                Ok(s) => s.to_string(),
                Err(_) => {
                    read_only_reason.get_or_insert_with(|| "utf8_lossy".into());
                    warnings.push(Diagnostic::warn(
                        "utf8_lossy",
                        "file is not valid UTF-8; shown lossy and read-only",
                        None,
                    ));
                    String::from_utf8_lossy(content).into_owned()
                }
            };
            (detect::etag_of(bytes), Some(text), has_bom)
        }
        None => {
            let stat = format!("{}:{}", f.len, f.mtime_ns);
            (detect::etag_of(stat.as_bytes()), None, false)
        }
    };
    let line_ending = match &text {
        Some(t) if t.contains("\r\n") => "crlf",
        _ => "lf",
    };

    let parsed = text.as_deref().map(frontmatter::parse);
    let fm: Option<&Frontmatter> = parsed.as_ref().and_then(|p| p.frontmatter.as_ref());
    if let Some(p) = &parsed {
        warnings.extend(p.diagnostics.iter().cloned());
    }
    let body = parsed.as_ref().map(|p| p.body.to_string());

    let file_name = f.rel.rsplit('/').next().unwrap_or(&f.rel);
    let slug = slug_for(spec, &f.rel);
    let title = fm
        .and_then(|fm| fm.get_str("name").or(fm.get_str("title")))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| body.as_deref().and_then(first_heading))
        .unwrap_or_else(|| match spec.kind {
            FactKind::Skill => slug.clone(),
            _ => file_name.to_string(),
        });

    let (apply_mode, rule_meta, command_meta) = metadata(spec, fm, &slug, &mut warnings);

    let imports = match spec.origin {
        Origin::Agents | Origin::Claude | Origin::Gemini => imports_of(
            root_canon,
            &f.rel,
            body.as_deref().unwrap_or(""),
            &mut warnings,
        ),
        _ => Vec::new(),
    };

    let ignored = overrides.is_ignored(&f.rel);
    let link_mode = if ignored {
        LinkMode::Detected
    } else if spec.origin == Origin::Petard {
        LinkMode::Petard
    } else if spec.auto_link || overrides.is_linked(&f.rel) {
        LinkMode::Linked
    } else {
        LinkMode::Detected
    };
    let ov = overrides.items.get(&id);
    let (enabled, enabled_source) = if link_mode == LinkMode::Detected {
        (false, EnabledSource::NotLinked)
    } else if !trusted {
        (false, EnabledSource::Untrusted)
    } else if let Some(e) = ov.and_then(|o| o.enabled) {
        (e, EnabledSource::Override)
    } else {
        (true, EnabledSource::Default)
    };
    let precedence = ov.and_then(|o| o.precedence).unwrap_or(spec.precedence);

    let token_estimate = body
        .as_deref()
        .map(|b| (b.chars().count() as u32).div_ceil(4))
        .unwrap_or(0);
    FactItem {
        id,
        kind: spec.kind,
        title,
        slug,
        rel_path: f.rel.clone(),
        origin: spec.origin,
        tier: spec.tier,
        link_mode,
        imported_from: None,
        source_diverged: false,
        read_only: read_only_reason.is_some(),
        read_only_reason,
        enabled,
        enabled_source,
        apply_mode,
        precedence,
        etag,
        modified_unix: f.modified_unix(),
        size_bytes: f.len,
        token_estimate,
        has_bom,
        line_ending,
        scope_dir: spec.scope_dir.clone(),
        rule_meta,
        command_meta,
        imports,
        duplicate_of: None,
        body,
        raw_text: text,
        body_omitted: false,
        warnings,
    }
}

fn slug_for(spec: &Spec, rel: &str) -> String {
    let segs: Vec<&str> = rel.split('/').collect();
    let name = segs.last().copied().unwrap_or(rel);
    match spec.kind {
        FactKind::Skill => segs
            .get(segs.len().saturating_sub(2))
            .copied()
            .unwrap_or(name)
            .to_string(),
        FactKind::Command => {
            // Claude namespaces nested commands as `dir:name`.
            let start = segs
                .iter()
                .position(|s| *s == "commands" || *s == "prompts")
                .map(|i| i + 1)
                .unwrap_or(segs.len() - 1);
            strip_ext(&segs[start..].join(":")).to_string()
        }
        _ => {
            let stem = strip_ext(name);
            stem.trim_start_matches('.').to_string()
        }
    }
}

fn strip_ext(name: &str) -> &str {
    for ext in [".instructions.md", ".prompt.md", ".mdc", ".md"] {
        if let Some(s) = name.strip_suffix(ext) {
            return s;
        }
    }
    name
}

fn first_heading(body: &str) -> Option<String> {
    body.lines()
        .map(str::trim)
        .find_map(|l| l.strip_prefix("# "))
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
}

const RULE_KEYS: [&str; 5] = ["description", "globs", "alwaysApply", "applyTo", "trigger"];
const COMMAND_KEYS: [&str; 2] = ["description", "argument-hint"];
const SKILL_KEYS: [&str; 2] = ["name", "description"];

fn metadata(
    spec: &Spec,
    fm: Option<&Frontmatter>,
    slug: &str,
    warnings: &mut Vec<Diagnostic>,
) -> (ApplyMode, Option<RuleMeta>, Option<CommandMeta>) {
    let desc = fm
        .and_then(|f| f.get_str("description"))
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    match spec.kind {
        FactKind::Guideline | FactKind::Doc => (spec.apply, None, None),
        FactKind::Rule => {
            let globs = fm
                .map(|f| {
                    if spec.origin == Origin::Copilot {
                        f.get_list("applyTo")
                    } else {
                        f.get_list("globs")
                    }
                })
                .unwrap_or_default();
            let mode = rule_apply_mode(spec, fm, &globs, desc.is_some());
            let meta = RuleMeta {
                apply_mode: mode,
                description: desc,
                globs,
                matched_files_count: None,
                extra_frontmatter: fm.map(|f| f.extra_raw(&RULE_KEYS)).unwrap_or_default(),
                extra_frontmatter_preserved: true,
            };
            (mode, Some(meta), None)
        }
        FactKind::Command => {
            let collides = super::commands::is_builtin(slug);
            if collides {
                warnings.push(Diagnostic::warn(
                    "collides_with_builtin",
                    format!(
                        "/{slug} is a built-in composer command; invoke this one as /{}:{slug}",
                        spec.origin.as_str()
                    ),
                    None,
                ));
            }
            (
                ApplyMode::OnInvoke,
                None,
                Some(CommandMeta {
                    invocation: format!("/{slug}"),
                    namespaced_invocation: format!("/{}:{slug}", spec.origin.as_str()),
                    collides_with_builtin: collides,
                    description: desc,
                    argument_hint: fm
                        .and_then(|f| f.get_str("argument-hint"))
                        .map(str::to_string),
                    extra_frontmatter: fm.map(|f| f.extra_raw(&COMMAND_KEYS)).unwrap_or_default(),
                }),
            )
        }
        FactKind::Skill => {
            if desc.is_none() {
                warnings.push(Diagnostic::warn(
                    "skill_no_description",
                    "skills need a `description` so the agent knows when to load them",
                    None,
                ));
            }
            (
                ApplyMode::AgentRequested,
                None,
                Some(CommandMeta {
                    invocation: format!("/{slug}"),
                    namespaced_invocation: format!("/{}:{slug}", spec.origin.as_str()),
                    collides_with_builtin: false,
                    description: desc,
                    argument_hint: None,
                    extra_frontmatter: fm.map(|f| f.extra_raw(&SKILL_KEYS)).unwrap_or_default(),
                }),
            )
        }
    }
}

fn rule_apply_mode(
    spec: &Spec,
    fm: Option<&Frontmatter>,
    globs: &[String],
    has_desc: bool,
) -> ApplyMode {
    let everything = |g: &[String]| g.iter().any(|p| p == "**" || p == "**/*");
    match spec.origin {
        Origin::Copilot => {
            if everything(globs) {
                ApplyMode::Always
            } else if !globs.is_empty() {
                ApplyMode::AutoGlob
            } else {
                ApplyMode::Manual
            }
        }
        Origin::Windsurf if fm.and_then(|f| f.get_str("trigger")).is_some() => {
            match fm.and_then(|f| f.get_str("trigger")).unwrap_or("") {
                "always_on" => ApplyMode::Always,
                "glob" => ApplyMode::AutoGlob,
                "model_decision" => ApplyMode::AgentRequested,
                _ => ApplyMode::Manual,
            }
        }
        _ => match fm {
            // Plain markdown rules from tools without frontmatter conventions apply always;
            // a Cursor rule with no header is manual (Cursor's own behavior).
            None => {
                if spec.origin == Origin::Cursor {
                    ApplyMode::Manual
                } else {
                    spec.apply
                }
            }
            Some(f) => {
                if f.get_bool("alwaysApply") == Some(true) {
                    ApplyMode::Always
                } else if !globs.is_empty() {
                    ApplyMode::AutoGlob
                } else if has_desc {
                    ApplyMode::AgentRequested
                } else if spec.origin == Origin::Cursor || f.get("alwaysApply").is_some() {
                    ApplyMode::Manual
                } else {
                    spec.apply
                }
            }
        },
    }
}

/// `@path` lines (Claude / AGENTS imports), resolved against the file's directory and
/// kept only when they stay inside the root.
fn imports_of(
    root_canon: &Path,
    rel: &str,
    body: &str,
    warnings: &mut Vec<Diagnostic>,
) -> Vec<String> {
    let dir = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    let mut out = Vec::new();
    for line in body.lines() {
        let Some(target) = import_target(line) else {
            continue;
        };
        let joined = if dir.is_empty() {
            target.to_string()
        } else {
            format!("{dir}/{target}")
        };
        match normalize_rel(&joined) {
            Some(n) if root_canon.join(&n).is_file() => {
                if !out.contains(&n) {
                    out.push(n);
                }
            }
            Some(n) => warnings.push(Diagnostic::info(
                "import_missing",
                format!("@{target} -> {n} not found"),
                None,
            )),
            None => warnings.push(Diagnostic::warn(
                "import_outside_root",
                format!("@{target} escapes the project; ignored"),
                None,
            )),
        }
    }
    out
}

fn import_target(line: &str) -> Option<&str> {
    let t = line.trim().strip_prefix('@')?;
    let ok = !t.is_empty()
        && !t.contains(char::is_whitespace)
        && (t.contains('/') || t.contains('.'))
        && !t.starts_with('/');
    ok.then_some(t)
}

/// Lexically normalizes a relative path; `None` if it climbs above the root.
fn normalize_rel(p: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for c in Path::new(p).components() {
        match c {
            Component::Normal(s) => parts.push(s.to_str()?.to_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Pointer files (only `@imports` of indexed items) and identical bodies are marked
/// `duplicate_of` so a later compile injects the content once. Runs over linked items in
/// precedence order; the first occurrence wins.
fn mark_duplicates(all: &mut [FactItem], known: &HashMap<String, String>) {
    let mut order: Vec<usize> = (0..all.len())
        .filter(|&i| all[i].link_mode != LinkMode::Detected)
        .collect();
    order.sort_by(|&a, &b| {
        (all[a].precedence, &all[a].rel_path).cmp(&(all[b].precedence, &all[b].rel_path))
    });
    let mut seen: HashMap<u64, String> = HashMap::new();
    for i in order {
        let Some(body) = all[i].body.clone() else {
            continue;
        };
        if let Some(target) = pointer_target(&body, &all[i].rel_path, known) {
            if target != all[i].id {
                all[i].warnings.push(Diagnostic::info(
                    "pointer_file",
                    format!("only imports {target}; its content is used once"),
                    None,
                ));
                all[i].duplicate_of = Some(target);
                continue;
            }
        }
        let norm = body.replace("\r\n", "\n");
        let norm = norm.trim();
        if norm.is_empty() {
            continue;
        }
        let key = detect::fnv64(norm.as_bytes());
        match seen.get(&key) {
            Some(first) => {
                all[i].warnings.push(Diagnostic::info(
                    "duplicate_content",
                    format!("same content as {first}"),
                    None,
                ));
                all[i].duplicate_of = Some(first.clone());
            }
            None => {
                seen.insert(key, all[i].id.clone());
            }
        }
    }
}

fn pointer_target(body: &str, rel: &str, known: &HashMap<String, String>) -> Option<String> {
    let dir = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    let stripped = strip_html_comments(body);
    let mut target = None;
    for line in stripped.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let imp = import_target(t)?;
        let joined = if dir.is_empty() {
            imp.to_string()
        } else {
            format!("{dir}/{imp}")
        };
        let id = known.get(&normalize_rel(&joined)?)?;
        target.get_or_insert_with(|| id.clone());
    }
    target
}

fn strip_html_comments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        match rest[start..].find("-->") {
            Some(end) => rest = &rest[start + end + 3..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

fn preview_line(body: &str) -> String {
    let line = strip_html_comments(body)
        .lines()
        .map(|l| l.trim().trim_start_matches('#').trim().to_string())
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    truncate_chars(&line, PREVIEW_MAX)
}

fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}...", &s[..i]),
        None => s.to_string(),
    }
}

/// Copy of the index for list responses: bodies over `LIST_BODY_MAX` are dropped.
pub fn list_view(index: &FactsIndex) -> FactsIndex {
    let mut v = index.clone();
    v.detected_items.clear();
    for item in &mut v.items {
        let big = item
            .raw_text
            .as_ref()
            .is_some_and(|t| t.len() > LIST_BODY_MAX);
        if big {
            item.body = None;
            item.raw_text = None;
            item.body_omitted = true;
        }
    }
    v
}

// ---- MCP configs (display only) ----

const SECRET_HINTS: [&str; 7] = [
    "token", "secret", "password", "passwd", "key", "auth", "bearer",
];
const REDACTED: &str = "[redacted]";

fn read_mcp(root_canon: &Path, f: &Found, origin: Origin) -> Result<Vec<McpServerEntry>, String> {
    let read = read_bounded(root_canon, f);
    let bytes = read
        .bytes
        .ok_or_else(|| read.read_only_reason.unwrap_or("unreadable").to_string())?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim_start_matches('\u{feff}');
    let v: Value =
        serde_json::from_str(&strip_jsonc(text)).map_err(|e| format!("parse error: {e}"))?;
    let servers = v
        .get("mcpServers")
        .or_else(|| v.get("servers"))
        .and_then(Value::as_object)
        .ok_or_else(|| "no `mcpServers` / `servers` object".to_string())?;
    let mut out: Vec<McpServerEntry> = servers
        .iter()
        .map(|(name, cfg)| {
            let url = cfg.get("url").and_then(Value::as_str).map(sanitize_url);
            let transport = cfg
                .get("type")
                .or_else(|| cfg.get("transport"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| if url.is_some() { "http" } else { "stdio" }.to_string());
            let args: Vec<String> = cfg
                .get("args")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let mut env_keys: Vec<String> = cfg
                .get("env")
                .and_then(Value::as_object)
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            env_keys.sort();
            McpServerEntry {
                id: format!("mcp:{}:{}", origin.as_str(), name),
                name: name.clone(),
                rel_path: f.rel.clone(),
                origin,
                transport,
                command: cfg
                    .get("command")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                args: redact_args(&args),
                url,
                env_keys,
                health: "not_connected",
                fingerprint: crate::mcp_ext::spec_from(name, &f.rel, cfg)
                    .map(|s| s.fingerprint())
                    .unwrap_or_default(),
            }
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

fn looks_secret(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    SECRET_HINTS.iter().any(|h| l.contains(h))
}

fn looks_like_token(s: &str) -> bool {
    s.len() >= 20
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        && s.chars().any(|c| c.is_ascii_digit())
        && s.chars().any(|c| c.is_ascii_alphabetic())
}

/// A JSON Web Token (or any three dot-joined base64url runs of 8+ characters).
fn looks_like_jwt(s: &str) -> bool {
    s.split(|c: char| c.is_whitespace() || c == '=' || c == ':')
        .any(|w| {
            let parts: Vec<&str> = w.split('.').collect();
            parts.len() == 3
                && parts.iter().all(|p| {
                    p.len() >= 8
                        && p.chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
                })
        })
}

/// `scheme://user:pass@host/...` anywhere in `a`, with userinfo, query and fragment dropped.
fn redact_embedded_url(a: &str) -> Option<String> {
    let i = a.find("://")?;
    let start = a[..i]
        .rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-')))
        .map_or(0, |j| j + 1);
    let end = a[i..].find(char::is_whitespace).map_or(a.len(), |j| i + j);
    let url = &a[start..end];
    let clean = sanitize_url(url);
    (clean != url).then(|| format!("{}{clean}{}", &a[..start], &a[end..]))
}

/// The `;`-separated parts of a connection string, keeping a quoted value whole
/// (`Password="a;b"`).
fn connection_parts(a: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut start, mut quote) = (0, None);
    for (i, c) in a.char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, ';') => {
                parts.push(&a[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&a[start..]);
    parts
}

/// `Server=db;User Id=sa;Password=V;`: each part whose key looks secret is hidden, and every
/// other part still gets the URL, JWT and token checks (`Data Source=postgres://u:pw@h`).
fn redact_connection_string(a: &str) -> Option<String> {
    if !a.contains(';') || !a.contains('=') {
        return None;
    }
    let parts: Vec<String> = connection_parts(a)
        .into_iter()
        .map(|part| match part.split_once('=') {
            Some((k, _)) if looks_secret(k) => format!("{k}={REDACTED}"),
            _ => redact_one(part, false),
        })
        .collect();
    let joined = parts.join(";");
    (joined != a).then_some(joined)
}

/// `X-Api-Key: V`, `token:V`: a header-style key whose last word names a secret. Host names
/// (`auth.example.com:443`) and words that only contain one (`monkey:3`, `tokenizer:v2`)
/// are not keys.
fn secret_header(a: &str) -> Option<&str> {
    const WORDS: &[&str] = &[
        "key",
        "apikey",
        "token",
        "secret",
        "password",
        "passwd",
        "pass",
        "pwd",
        "auth",
        "authorization",
        "credential",
        "credentials",
        "cookie",
    ];
    let (k, v) = a.split_once(':')?;
    let last = k.rsplit(['-', '_']).next()?.to_ascii_lowercase();
    let is_key = !k.is_empty()
        && !k.contains([' ', '.', '/', '='])
        && !v.starts_with("//")
        && !v.trim().is_empty()
        && WORDS.contains(&last.as_str());
    is_key.then_some(k)
}

/// A short flag with its value attached, the way `mysql -pPASS` takes a password. Ports,
/// port mappings and versions (`-p8080`, `-p127.0.0.1:8080:80`, `-p3.12`) stay.
fn attached_password(a: &str) -> bool {
    a.strip_prefix("-p").is_some_and(|v| {
        !v.is_empty()
            && !v.starts_with('-')
            && !v.contains([':', '.'])
            && !v.chars().all(|c| c.is_ascii_digit())
    })
}

/// One argument, or one part of a connection string. `prev_secret_flag`: the argument
/// before was a flag like `--token`, so this one is its value.
fn redact_one(a: &str, prev_secret_flag: bool) -> String {
    let lower = a.to_ascii_lowercase();
    if let Some((k, _)) = a.split_once('=').filter(|(k, _)| looks_secret(k)) {
        format!("{k}={REDACTED}")
    } else if let Some(k) = secret_header(a) {
        format!("{k}: {REDACTED}")
    } else if attached_password(a) {
        format!("-p{REDACTED}")
    } else if lower.contains("bearer") || lower.contains("authorization") {
        match a.split_once(':') {
            Some((k, _)) if !k.contains(' ') => format!("{k}: {REDACTED}"),
            _ => REDACTED.to_string(),
        }
    } else if prev_secret_flag || looks_like_token(a) || looks_like_jwt(a) {
        REDACTED.to_string()
    } else if let Some(clean) = redact_embedded_url(a) {
        clean
    } else {
        a.to_string()
    }
}

pub(crate) fn redact_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut prev_secret_flag = false;
    for a in args {
        let red = if prev_secret_flag {
            REDACTED.to_string()
        } else {
            redact_connection_string(a).unwrap_or_else(|| redact_one(a, false))
        };
        prev_secret_flag = a.starts_with('-') && !a.contains('=') && looks_secret(a);
        out.push(red);
    }
    out
}

/// Drops userinfo, query and fragment (common places for credentials).
fn sanitize_url(url: &str) -> String {
    let cut = url.find(['?', '#']).map(|i| &url[..i]).unwrap_or(url);
    match cut.split_once("://") {
        Some((scheme, rest)) => {
            let (auth, path) = rest
                .split_once('/')
                .map(|(a, p)| (a, Some(p)))
                .unwrap_or((rest, None));
            let host = auth.rsplit_once('@').map(|(_, h)| h).unwrap_or(auth);
            match path {
                Some(p) => format!("{scheme}://{host}/{p}"),
                None => format!("{scheme}://{host}"),
            }
        }
        None => cut.to_string(),
    }
}

/// Removes `//` and `/* */` comments outside strings, then trailing commas (VS Code JSONC).
pub(crate) fn strip_jsonc(s: &str) -> String {
    let no_comments = jsonc_pass(s, true);
    jsonc_pass(&no_comments, false)
}

fn jsonc_pass(s: &str, comments: bool) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let mut in_str = false;
    while i < b.len() {
        let c = b[i];
        if in_str {
            let ch_len = utf8_len(c);
            out.push_str(&s[i..i + ch_len]);
            if c == b'\\' && i + 1 < b.len() {
                let n = utf8_len(b[i + 1]);
                out.push_str(&s[i + 1..i + 1 + n]);
                i += 1 + n;
                continue;
            }
            if c == b'"' {
                in_str = false;
            }
            i += ch_len;
            continue;
        }
        match c {
            b'"' => {
                in_str = true;
                out.push('"');
                i += 1;
            }
            b'/' if comments && b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if comments && b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(b.len());
            }
            b',' if !comments => {
                let next = s[i + 1..].trim_start();
                if !(next.starts_with('}') || next.starts_with(']')) {
                    out.push(',');
                }
                i += 1;
            }
            _ => {
                let ch_len = utf8_len(c);
                out.push_str(&s[i..i + ch_len]);
                i += ch_len;
            }
        }
    }
    out
}

fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_follow_each_convention() {
        let s = |rel: &str| match detect::classify(rel).unwrap() {
            detect::Candidate::Fact(sp) => slug_for(&sp, rel),
            _ => unreachable!(),
        };
        assert_eq!(s(".cursor/skills/update-wiki/SKILL.md"), "update-wiki");
        assert_eq!(s(".claude/commands/fe/component.md"), "fe:component");
        assert_eq!(s(".cursor/commands/review.md"), "review");
        assert_eq!(s(".github/prompts/plan.prompt.md"), "plan");
        assert_eq!(s(".github/instructions/ts.instructions.md"), "ts");
        assert_eq!(s(".cursor/rules/solid.mdc"), "solid");
        assert_eq!(s(".cursorrules"), "cursorrules");
    }

    #[test]
    fn normalize_rel_rejects_escapes() {
        assert_eq!(normalize_rel("a/./b/../c.md").as_deref(), Some("a/c.md"));
        assert_eq!(normalize_rel("../x.md"), None);
        assert_eq!(normalize_rel("a/../../x.md"), None);
    }

    #[test]
    fn mcp_args_and_urls_are_redacted() {
        let args: Vec<String> = [
            "-y",
            "@modelcontextprotocol/server-github",
            "--token",
            "abc",
            "--api-key=xyz",
            "ghp_0123456789abcdefABCDEF",
            "--port=3000",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(
            redact_args(&args),
            vec![
                "-y",
                "@modelcontextprotocol/server-github",
                "--token",
                REDACTED,
                "--api-key=[redacted]",
                REDACTED,
                "--port=3000"
            ]
        );
        assert_eq!(
            sanitize_url("https://user:pw@mcp.example.com/sse?key=1#x"),
            "https://mcp.example.com/sse"
        );
        assert_eq!(
            sanitize_url("http://localhost:3000"),
            "http://localhost:3000"
        );
    }

    #[test]
    fn jsonc_comments_and_trailing_commas_are_stripped() {
        let src = "{\n // c\n \"servers\": { \"a\": { \"url\": \"http://x//y\", /* b */ }, },\n}";
        let v: Value = serde_json::from_str(&strip_jsonc(src)).unwrap();
        assert_eq!(v["servers"]["a"]["url"], "http://x//y");
    }

    #[test]
    fn preview_skips_comments_and_heading_marks() {
        assert_eq!(
            preview_line("<!-- x\ny -->\n\n# Claude Code\nmore"),
            "Claude Code"
        );
        let long = "a".repeat(200);
        assert_eq!(preview_line(&long).len(), PREVIEW_MAX + 3);
    }
}
