// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Fixture-repo tests for the Facts index and its HTTP routes. The fixture is written at
//! test time so exact bytes (BOM, CRLF, non-UTF-8) survive git line-ending conversion.

use super::model::*;
use super::*;
use crate::review_client::test_support::closed_surface;
use crate::Project;
use std::fs;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

const SOLID_EXTRA: &str = "x-team:\r\n  owner: core\r\n# keep\r\n";

fn write(root: &Path, rel: &str, bytes: impl AsRef<[u8]>) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, bytes).unwrap();
}

/// A repo using every supported convention, plus things that must be skipped.
fn fixture_repo(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("petard-facts-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    write(&root, "AGENTS.md", "# Agents\n\nUse ports and adapters.\n");
    write(
        &root,
        "CLAUDE.md",
        "<!--\nlicense header\n-->\n\n# Claude Code\n\n@AGENTS.md\n",
    );
    write(&root, "crates/host/AGENTS.md", "# Host\n\nHost rules.\n");
    write(
        &root,
        ".cursor/rules/solid.mdc",
        format!(
            "\u{feff}---\r\ndescription: SOLID\r\n{SOLID_EXTRA}alwaysApply: true\r\n---\r\n# SOLID\r\nBody\r\n"
        ),
    );
    write(
        &root,
        ".cursor/rules/arch.mdc",
        "---\ndescription: Layers\nglobs: src/**/*.rs, tests/*.rs\nalwaysApply: false\n---\nArch\n",
    );
    write(&root, ".cursor/rules/manual.mdc", "Manual rule\n");
    write(
        &root,
        ".cursor/rules/huge.mdc",
        "x".repeat(index::MAX_FILE_BYTES as usize + 1),
    );
    write(
        &root,
        ".cursor/commands/review.md",
        "---\ndescription: Review a PR\nargument-hint: <pr>\n---\nReview $ARGUMENTS\n",
    );
    write(
        &root,
        ".cursor/skills/update-wiki/SKILL.md",
        "---\nname: update-wiki\ndescription: Update the wiki\nlicense: MIT\n---\nSteps\n",
    );
    write(
        &root,
        ".claude/commands/fe/component.md",
        "Make a component\n",
    );
    write(&root, ".cursorrules", "Legacy cursor rules\n");
    write(
        &root,
        ".github/copilot-instructions.md",
        "# Agents\n\nUse ports and adapters.\n",
    );
    write(
        &root,
        ".github/instructions/ts.instructions.md",
        "---\napplyTo: \"**/*.ts,**/*.tsx\"\n---\nTS rules\n",
    );
    write(&root, ".windsurfrules", [0xffu8, 0xfe, b'h', b'i']);
    write(&root, ".clinerules", "Cline rules\n");
    write(&root, "GEMINI.md", "Gemini notes\n");
    write(
        &root,
        ".petard/guidelines/house.md",
        "# House\n\nPetard house rules.\n",
    );
    write(
        &root,
        ".petard/guidelines/long.md",
        format!("# Long\n\n{}\n", "y".repeat(index::LIST_BODY_MAX + 10)),
    );
    write(&root, ".petard/rules/r.md", "Petard rule\n");
    write(&root, ".petard/commands/c.md", "Petard command\n");
    write(&root, ".petard/meta.json", "{}");
    write(&root, ".petard/tmp/AGENTS.md", "never indexed");
    write(&root, "node_modules/pkg/AGENTS.md", "never indexed");
    write(&root, "target/AGENTS.md", "never indexed");
    write(&root, "docs/agents.md", "near miss");
    write(
        &root,
        ".cursor/mcp.json",
        r#"{"mcpServers":{"github":{"command":"npx","args":["-y","server-github","--token","ghp_x"],"env":{"GITHUB_TOKEN":"ghp_secret_value"}},"remote":{"url":"https://u:p@mcp.example.com/sse?key=1"}}}"#,
    );
    write(
        &root,
        ".petard/facts.json",
        r#"{"version":1,"linked":[".github/copilot-instructions.md",".cursor/rules/solid.mdc"],"ignored":["GEMINI.md"],"items":{"rule:cursor:.cursor/rules/solid.mdc":{"precedence":5}}}"#,
    );
    root
}

fn project_ref(root: &Path, kind: &str) -> index::ProjectRef {
    index::ProjectRef {
        id: "p-facts".into(),
        kind: kind.into(),
        root: root.to_path_buf(),
    }
}

fn build(root: &Path, kind: &str) -> FactsIndex {
    match index::scan(&project_ref(root, kind), None, false) {
        ScanOutcome::Built { index, .. } => *index,
        ScanOutcome::Unchanged => unreachable!("no previous fingerprint"),
    }
}

fn find<'a>(idx: &'a FactsIndex, id: &str) -> &'a FactItem {
    idx.items
        .iter()
        .chain(idx.detected_items.iter())
        .find(|i| i.id == id)
        .unwrap_or_else(|| panic!("missing {id}"))
}

#[test]
fn fixture_index_links_d1_defaults_and_lists_vendor_files_as_detected() {
    let root = fixture_repo("d1");
    let idx = build(&root, "local");
    assert!(idx.trusted);
    let linked: Vec<&str> = idx.items.iter().map(|i| i.rel_path.as_str()).collect();
    for rel in [
        "AGENTS.md",
        "CLAUDE.md",
        "crates/host/AGENTS.md",
        ".petard/guidelines/house.md",
        ".petard/rules/r.md",
        ".petard/commands/c.md",
        ".github/copilot-instructions.md",
        ".cursor/rules/solid.mdc",
    ] {
        assert!(linked.contains(&rel), "{rel} linked: {linked:?}");
    }
    let detected: Vec<&str> = idx.detected.iter().map(|d| d.rel_path.as_str()).collect();
    for rel in [
        ".cursor/rules/arch.mdc",
        ".cursor/commands/review.md",
        ".cursor/skills/update-wiki/SKILL.md",
        ".claude/commands/fe/component.md",
        ".cursorrules",
        ".github/instructions/ts.instructions.md",
        ".clinerules",
        "GEMINI.md",
    ] {
        assert!(detected.contains(&rel), "{rel} detected: {detected:?}");
    }
    let gemini = idx
        .detected
        .iter()
        .find(|d| d.rel_path == "GEMINI.md")
        .unwrap();
    assert!(gemini.ignored);
    assert_eq!(gemini.preview_line, "Gemini notes");
    for i in &idx.items {
        assert!(i.enabled, "{} enabled by default", i.id);
    }
    for i in &idx.detected_items {
        assert_eq!(
            (i.enabled, i.enabled_source),
            (false, EnabledSource::NotLinked)
        );
    }
    let all: Vec<&str> = idx
        .items
        .iter()
        .chain(&idx.detected_items)
        .map(|i| i.rel_path.as_str())
        .collect();
    for skipped in [
        ".petard/meta.json",
        ".petard/tmp/AGENTS.md",
        "node_modules/pkg/AGENTS.md",
        "target/AGENTS.md",
        "docs/agents.md",
    ] {
        assert!(!all.contains(&skipped), "{skipped} must not be indexed");
    }
    assert!(idx
        .warnings
        .iter()
        .any(|w| w.code == "case_mismatch" && w.message.contains("docs/agents.md")));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ids_order_and_precedence_overrides() {
    let root = fixture_repo("order");
    let idx = build(&root, "chat");
    let solid = find(&idx, "rule:cursor:.cursor/rules/solid.mdc");
    assert_eq!(solid.precedence, 5, "facts.json override wins");
    let order: Vec<&str> = idx.items.iter().map(|i| i.rel_path.as_str()).collect();
    assert_eq!(order[0], ".cursor/rules/solid.mdc");
    let pos = |rel: &str| order.iter().position(|r| *r == rel).unwrap();
    assert!(pos(".petard/guidelines/house.md") < pos("AGENTS.md"));
    assert!(pos("AGENTS.md") < pos("crates/host/AGENTS.md"));
    assert!(pos("crates/host/AGENTS.md") < pos("CLAUDE.md"));
    assert!(pos("CLAUDE.md") < pos(".github/copilot-instructions.md"));
    assert!(pos(".github/copilot-instructions.md") < pos(".petard/rules/r.md"));
    assert!(pos(".petard/rules/r.md") < pos(".petard/commands/c.md"));
    let nested = find(&idx, "guideline:agents:crates/host/AGENTS.md");
    assert_eq!(nested.apply_mode, ApplyMode::PathScoped);
    assert_eq!(nested.scope_dir.as_deref(), Some("crates/host"));
    let again = build(&root, "chat");
    assert_eq!(again.index_hash, idx.index_hash, "deterministic");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn frontmatter_metadata_bom_crlf_and_extra_keys_survive() {
    let root = fixture_repo("meta");
    let idx = build(&root, "local");
    let solid = find(&idx, "rule:cursor:.cursor/rules/solid.mdc");
    assert!(solid.has_bom);
    assert_eq!(solid.line_ending, "crlf");
    let meta = solid.rule_meta.as_ref().unwrap();
    assert_eq!(meta.apply_mode, ApplyMode::Always);
    assert_eq!(
        meta.extra_frontmatter, SOLID_EXTRA,
        "unknown keys byte-exact"
    );
    assert_eq!(solid.title, "SOLID");
    assert!(solid.raw_text.as_deref().unwrap().starts_with("---\r\n"));
    let on_disk = fs::read(root.join(".cursor/rules/solid.mdc")).unwrap();
    assert_eq!(solid.etag, detect::etag_of(&on_disk));

    let arch = find(&idx, "rule:cursor:.cursor/rules/arch.mdc");
    let am = arch.rule_meta.as_ref().unwrap();
    assert_eq!(am.apply_mode, ApplyMode::AutoGlob);
    assert_eq!(am.globs, vec!["src/**/*.rs", "tests/*.rs"]);
    let manual = find(&idx, "rule:cursor:.cursor/rules/manual.mdc");
    assert_eq!(manual.apply_mode, ApplyMode::Manual);
    let ts = find(&idx, "rule:copilot:.github/instructions/ts.instructions.md");
    assert_eq!(ts.apply_mode, ApplyMode::AutoGlob);
    assert_eq!(
        ts.rule_meta.as_ref().unwrap().globs,
        vec!["**/*.ts", "**/*.tsx"]
    );

    let review = find(&idx, "command:cursor:.cursor/commands/review.md");
    let cm = review.command_meta.as_ref().unwrap();
    assert_eq!(cm.invocation, "/review");
    assert_eq!(cm.argument_hint.as_deref(), Some("<pr>"));
    let fe = find(&idx, "command:claude:.claude/commands/fe/component.md");
    assert_eq!(
        fe.command_meta.as_ref().unwrap().invocation,
        "/fe:component"
    );
    let skill = find(&idx, "skill:cursor:.cursor/skills/update-wiki/SKILL.md");
    assert_eq!(skill.apply_mode, ApplyMode::AgentRequested);
    assert_eq!(skill.title, "update-wiki");
    assert_eq!(
        skill.command_meta.as_ref().unwrap().extra_frontmatter,
        "license: MIT\n"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn unsafe_or_odd_files_are_read_only_with_reasons() {
    let root = fixture_repo("safety");
    let idx = build(&root, "local");
    let huge = find(&idx, "rule:cursor:.cursor/rules/huge.mdc");
    assert_eq!(huge.read_only_reason.as_deref(), Some("too_large"));
    assert!(huge.read_only && huge.raw_text.is_none());
    let ws = find(&idx, "guideline:windsurf:.windsurfrules");
    assert_eq!(ws.read_only_reason.as_deref(), Some("utf8_lossy"));
    assert!(ws.warnings.iter().any(|w| w.code == "utf8_lossy"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn pointer_and_duplicate_content_are_marked_once() {
    let root = fixture_repo("dupes");
    let idx = build(&root, "local");
    let claude = find(&idx, "guideline:claude:CLAUDE.md");
    assert_eq!(
        claude.duplicate_of.as_deref(),
        Some("guideline:agents:AGENTS.md")
    );
    assert_eq!(claude.imports, vec!["AGENTS.md"]);
    let copilot = find(&idx, "guideline:copilot:.github/copilot-instructions.md");
    assert_eq!(
        copilot.duplicate_of.as_deref(),
        Some("guideline:agents:AGENTS.md")
    );
    assert!(find(&idx, "guideline:agents:AGENTS.md")
        .duplicate_of
        .is_none());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn mcp_configs_are_listed_without_secrets() {
    let root = fixture_repo("mcp");
    let idx = build(&root, "local");
    let names: Vec<&str> = idx.mcp_servers.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["github", "remote"]);
    let gh = &idx.mcp_servers[0];
    assert_eq!(gh.id, "mcp:cursor:github");
    assert_eq!(gh.transport, "stdio");
    assert_eq!(gh.env_keys, vec!["GITHUB_TOKEN"]);
    assert_eq!(
        gh.args,
        vec!["-y", "server-github", "--token", "[redacted]"]
    );
    assert_eq!(gh.health, "not_connected");
    assert_eq!(
        idx.mcp_servers[1].url.as_deref(),
        Some("https://mcp.example.com/sse")
    );
    let json = serde_json::to_string(&idx).unwrap();
    for secret in ["ghp_secret_value", "ghp_x", "u:p@", "key=1"] {
        assert!(!json.contains(secret), "{secret} leaked");
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn mcp_args_hide_url_credentials_bearer_headers_and_jwts() {
    // Joined at run time, so no line of this file looks like a real token to a scanner.
    let jwt = [
        "eyJhbGciOiJIUzI1NiJ9",
        "eyJzdWIiOiIxMjM0NTY3ODkwIn0",
        "dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
    ]
    .join(".");
    let conn_with_jwt = format!("Server=db;Password=P;Extra={jwt}");
    let args: Vec<String> = [
        "postgresql://user:PASS@db.local:5432/app",
        "--db=postgresql://user:PASS@db.local/app?sslkey=k",
        "Authorization: Bearer abc.def.ghi",
        "--header",
        "Bearer xyz",
        jwt.as_str(),
        "https://example.com/plain",
        "X-Api-Key: HDRVAL",
        "token:TOKVAL",
        "-pMYPASS",
        "Server=db.local;User Id=sa;Password=CONNVAL;",
        "-p8080",
        "Data Source=postgres://u:URLPW@h/db;Password=X",
        conn_with_jwt.as_str(),
        "Server=db;Password=\"QA;QB\";Port=5",
        "keycloak.local:8443",
        "auth.example.com:443",
        "monkey:3",
        "tokenizer:v2",
        "-p8080:80",
        "-p127.0.0.1:8080:80",
        "-p3.12",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let out = index::redact_args(&args).join(" ");
    for secret in [
        "PASS",
        "abc.def.ghi",
        "xyz",
        "eyJhbGci",
        "sslkey",
        "HDRVAL",
        "TOKVAL",
        "MYPASS",
        "CONNVAL",
        "URLPW",
        "QB",
    ] {
        assert!(!out.contains(secret), "{secret}: {out}");
    }
    for kept in [
        "X-Api-Key:",
        "Server=db.local;User Id=sa;Password=",
        "-p8080",
        "postgres://h/db",
        ";Port=5",
        "keycloak.local:8443",
        "auth.example.com:443",
        "monkey:3",
        "tokenizer:v2",
        "-p8080:80",
        "-p127.0.0.1:8080:80",
        "-p3.12",
    ] {
        assert!(out.contains(kept), "{kept}: {out}");
    }
    assert!(out.contains("postgresql://db.local:5432/app"), "{out}");
    assert!(out.contains("https://example.com/plain"), "{out}");
}

#[test]
fn clone_and_github_projects_index_disabled_until_trusted() {
    let root = fixture_repo("trust");
    for kind in ["clone", "github"] {
        let idx = build(&root, kind);
        assert!(!idx.trusted);
        assert!(!idx.items.is_empty());
        for i in &idx.items {
            assert_eq!(
                (i.enabled, i.enabled_source),
                (false, EnabledSource::Untrusted)
            );
        }
    }
    write(
        &root,
        ".petard/facts.json",
        r#"{"trust_repo":true,"items":{"guideline:agents:AGENTS.md":{"enabled":false}}}"#,
    );
    let idx = build(&root, "github");
    assert!(idx.trusted);
    let agents = find(&idx, "guideline:agents:AGENTS.md");
    assert_eq!(
        (agents.enabled, agents.enabled_source),
        (false, EnabledSource::Override)
    );
    assert!(find(&idx, "guideline:claude:CLAUDE.md").enabled);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn fingerprint_skips_parse_until_a_candidate_changes() {
    let root = fixture_repo("fp");
    let p = project_ref(&root, "local");
    let ScanOutcome::Built { fingerprint, .. } = index::scan(&p, None, false) else {
        panic!("first scan builds");
    };
    assert!(matches!(
        index::scan(&p, Some(fingerprint), false),
        ScanOutcome::Unchanged
    ));
    assert!(matches!(
        index::scan(&p, Some(fingerprint), true),
        ScanOutcome::Built { .. }
    ));
    write(&root, "AGENTS.md", "# Agents\n\nChanged and longer.\n");
    let ScanOutcome::Built {
        fingerprint: fp2, ..
    } = index::scan(&p, Some(fingerprint), false)
    else {
        panic!("edit must rebuild");
    };
    assert_ne!(fp2, fingerprint);
    write(&root, ".petard/facts.json", r#"{"ignored":["AGENTS.md"]}"#);
    assert!(matches!(
        index::scan(&p, Some(fp2), false),
        ScanOutcome::Built { .. }
    ));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn list_view_omits_large_bodies_but_keeps_small_ones() {
    let root = fixture_repo("list");
    let idx = build(&root, "local");
    let view = index::list_view(&idx);
    let long = view
        .items
        .iter()
        .find(|i| i.rel_path == ".petard/guidelines/long.md")
        .unwrap();
    assert!(long.body_omitted && long.body.is_none() && long.raw_text.is_none());
    let house = view
        .items
        .iter()
        .find(|i| i.rel_path == ".petard/guidelines/house.md")
        .unwrap();
    assert!(!house.body_omitted);
    assert_eq!(
        house.body.as_deref(),
        Some("# House\n\nPetard house rules.\n")
    );
    let json = serde_json::to_value(&view).unwrap();
    assert!(json.get("detected_items").is_none());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn walk_limits_depth() {
    let root = fixture_repo("depth");
    let deep = (0..=detect::MAX_DEPTH)
        .map(|i| format!("d{i}"))
        .collect::<Vec<_>>();
    write(&root, &format!("{}/AGENTS.md", deep.join("/")), "too deep");
    let ok = deep[..detect::MAX_DEPTH].join("/");
    write(&root, &format!("{ok}/AGENTS.md"), "deep enough");
    let idx = build(&root, "local");
    let rels: Vec<&str> = idx.items.iter().map(|i| i.rel_path.as_str()).collect();
    assert!(rels.contains(&format!("{ok}/AGENTS.md").as_str()));
    assert!(!rels.iter().any(|r| r.starts_with(&deep.join("/"))));
    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn symlinked_dirs_are_not_followed_and_escaping_file_links_are_not_read() {
    use std::os::unix::fs::symlink;
    let root = fixture_repo("symlink");
    let outside = std::env::temp_dir().join(format!("petard-facts-outside-{}", std::process::id()));
    let _ = fs::remove_dir_all(&outside);
    fs::create_dir_all(outside.join("pkg")).unwrap();
    fs::write(outside.join("pkg/AGENTS.md"), "outside secret").unwrap();
    fs::write(outside.join("rules.md"), "outside secret").unwrap();
    symlink(outside.join("pkg"), root.join("linked-dir")).unwrap();
    fs::create_dir_all(root.join(".claude/rules")).unwrap();
    symlink(
        outside.join("rules.md"),
        root.join(".claude/rules/escape.md"),
    )
    .unwrap();
    symlink(root.join("AGENTS.md"), root.join(".claude/rules/inside.md")).unwrap();
    let idx = build(&root, "local");
    let all: Vec<&FactItem> = idx.items.iter().chain(&idx.detected_items).collect();
    assert!(!all.iter().any(|i| i.rel_path.starts_with("linked-dir")));
    let esc = find(&idx, "rule:claude:.claude/rules/escape.md");
    assert_eq!(esc.read_only_reason.as_deref(), Some("symlink_escape"));
    assert!(esc.raw_text.is_none());
    let inside = find(&idx, "rule:claude:.claude/rules/inside.md");
    assert!(!inside.read_only);
    assert!(inside
        .raw_text
        .as_deref()
        .unwrap()
        .contains("ports and adapters"));
    let json = serde_json::to_string(&idx).unwrap();
    assert!(!json.contains("outside secret"));
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&outside);
}

#[test]
fn percent_decode_is_strict() {
    assert_eq!(
        percent_decode("rule%3Acursor%3A.cursor%2Frules%2Fa+b.mdc").as_deref(),
        Some("rule:cursor:.cursor/rules/a+b.mdc")
    );
    assert_eq!(percent_decode("%zz"), None);
    assert_eq!(percent_decode("%+1"), None);
    assert_eq!(percent_decode("%4"), None);
}

// ---- HTTP routes ----

async fn call(state: &Arc<Mutex<HostState>>, m: &str, p: &str, q: &str) -> Reply {
    handle(state, m, p, q, &Value::Null).await
}

async fn state_with(
    root: Option<&Path>,
    kind: &str,
) -> (Arc<Mutex<HostState>>, mpsc::UnboundedReceiver<Publish>) {
    let state = crate::tests::test_state(&closed_surface().await);
    let (tx, rx) = mpsc::unbounded_channel();
    {
        let mut st = state.lock().await;
        st.publisher = Some(tx);
        st.project = root.map(|r| Project {
            id: format!("p-{kind}"),
            name: kind.into(),
            kind: kind.into(),
            toolchain: "none".into(),
            source: None,
            git_branch: None,
            workspace_path: r.display().to_string(),
            mount_status: "ready".into(),
            mount_note: String::new(),
            created_at_ms: 0,
            last_opened_at_ms: 0,
        });
    }
    (state, rx)
}

fn drain(rx: &mut mpsc::UnboundedReceiver<Publish>) -> Vec<Value> {
    let mut out = Vec::new();
    while let Ok(p) = rx.try_recv() {
        if p.path == "/events/facts_changed" {
            out.push(p.body);
        }
    }
    out
}

#[tokio::test]
async fn routes_require_a_project() {
    let (state, _rx) = state_with(None, "local").await;
    for (m, p) in [
        ("GET", "/facts"),
        ("POST", "/facts/rescan"),
        ("GET", "/facts/items/x"),
    ] {
        let (code, body) = call(&state, m, p, "").await;
        assert_eq!(code, 409, "{m} {p}");
        assert_eq!(body["error"], "no_project");
        assert_eq!(body["ok"], false);
    }
    let (code, _) = call(&state, "DELETE", "/facts", "").await;
    assert_eq!(code, 405);
    let (code, _) = call(&state, "GET", "/facts/compiled-later", "").await;
    assert_eq!(code, 404);
}

#[tokio::test]
async fn get_rescan_since_epoch_and_item_fetch() {
    let root = fixture_repo("http");
    let (state, mut rx) = state_with(Some(&root), "local").await;

    let (code, body) = call(&state, "GET", "/facts", "").await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["unchanged"], false);
    let epoch = body["scan_epoch"].as_u64().unwrap();
    assert!(epoch > 0);
    assert!(body["items"].as_array().unwrap().len() >= 8);
    let roles: Vec<&str> = body["agents"]
        .as_array()
        .expect("agents listed")
        .iter()
        .filter_map(|a| a["role"].as_str())
        .collect();
    assert_eq!(roles, ["debugger", "researcher", "editor", "verifier"]);
    assert!(!body["detected"].as_array().unwrap().is_empty());
    let tool_ids: Vec<&str> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["id"].as_str())
        .collect();
    assert!(
        tool_ids.contains(&"tool:builtin:workspace_read"),
        "{tool_ids:?}"
    );
    assert!(tool_ids.contains(&"tool:mcp:github"), "{tool_ids:?}");
    assert_eq!(body["detached_tools"], json!([]));
    let long = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["rel_path"] == ".petard/guidelines/long.md")
        .unwrap();
    assert_eq!(long["body_omitted"], true);
    assert!(long.get("body").is_none());
    let events = drain(&mut rx);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["scan_epoch"], epoch);
    assert_eq!(events[0]["project_id"], "p-local");
    assert_eq!(events[0]["reason"], "scan");
    assert_eq!(events[0]["index_hash"], body["index_hash"]);

    let (_, same) = call(&state, "GET", "/facts", &format!("since_epoch={epoch}")).await;
    assert_eq!(
        same,
        json!({ "ok": true, "unchanged": true, "scan_epoch": epoch })
    );
    let (_, stale) = call(&state, "GET", "/facts", "since_epoch=0").await;
    assert_eq!(stale["unchanged"], false);

    let (code, re) = call(&state, "POST", "/facts/rescan", "").await;
    assert_eq!(code, 200);
    assert_eq!(re["scan_epoch"], epoch, "no content change keeps the epoch");
    assert!(drain(&mut rx).is_empty());

    let enc = "guideline%3Apetard%3A.petard%2Fguidelines%2Flong.md";
    let (code, item) = call(&state, "GET", &format!("/facts/items/{enc}"), "").await;
    assert_eq!(code, 200, "{item}");
    assert!(item["item"]["body"].as_str().unwrap().len() > index::LIST_BODY_MAX);
    let (code, det) = call(
        &state,
        "GET",
        "/facts/items/rule:cursor:.cursor/rules/arch.mdc",
        "",
    )
    .await;
    assert_eq!(code, 200, "unencoded slashes also resolve");
    assert_eq!(det["item"]["link_mode"], "detected");
    let (code, _) = call(&state, "GET", "/facts/items/rule%3Anope", "").await;
    assert_eq!(code, 404);
    let (code, _) = call(&state, "GET", "/facts/items/%zz", "").await;
    assert_eq!(code, 400);

    write(
        &root,
        "AGENTS.md",
        "# Agents\n\nEdited on disk, longer now.\n",
    );
    let (_, after) = call(&state, "GET", "/facts", &format!("since_epoch={epoch}")).await;
    let epoch2 = after["scan_epoch"].as_u64().unwrap();
    assert!(epoch2 > epoch);
    assert_eq!(after["unchanged"], false);
    let events = drain(&mut rx);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["scan_epoch"], epoch2);
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn scan_epoch_stays_monotonic_across_project_switches() {
    let a = fixture_repo("switch-a");
    let b = fixture_repo("switch-b");
    write(&b, "AGENTS.md", "# B\n\nOther project.\n");
    let (state, _rx) = state_with(Some(&a), "local").await;
    let (_, ra) = call(&state, "GET", "/facts", "").await;
    {
        let mut st = state.lock().await;
        let p = st.project.as_mut().unwrap();
        p.id = "p-other".into();
        p.workspace_path = b.display().to_string();
    }
    let (_, rb) = call(&state, "GET", "/facts", "").await;
    assert_eq!(rb["project_id"], "p-other");
    assert!(rb["scan_epoch"].as_u64() > ra["scan_epoch"].as_u64());
    let _ = fs::remove_dir_all(&a);
    let _ = fs::remove_dir_all(&b);
}

// ---- Prompt compiler, scoped attach, facts_read ----

const LINKED_FACTS_JSON: &str = r#"{"version":1,"linked":[".github/copilot-instructions.md",".cursor/rules/always.mdc",".cursor/rules/glob.mdc",".cursor/rules/ask.mdc",".cursorrules",".cursor/skills/wiki/SKILL.md",".cursor/commands/review.md"]}"#;

fn facts_json(edit: impl FnOnce(&mut Value)) -> String {
    let mut v: Value = serde_json::from_str(LINKED_FACTS_JSON).unwrap();
    edit(&mut v);
    v.to_string()
}

/// One file per precedence tier, plus scoped, on-request and invoke-only items.
fn compile_repo(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("petard-facts-c-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    write(&root, ".cursorrules", "Legacy rules.\n");
    write(
        &root,
        ".cursor/rules/always.mdc",
        "---\nalwaysApply: true\n---\nAlways rule.\n",
    );
    write(&root, "CLAUDE.md", "# Claude\n\nRun the tests.\n");
    write(&root, ".github/copilot-instructions.md", "Copilot notes.\n");
    write(&root, "AGENTS.md", "# Agents\n\nUse ports and adapters.\n");
    write(
        &root,
        ".petard/guidelines/house.md",
        "# House\n\nPetard house rules.\n",
    );
    write(
        &root,
        ".cursor/rules/glob.mdc",
        "---\ndescription: Rust style\nglobs: src/**/*.rs\n---\nUse rustfmt.\n",
    );
    write(
        &root,
        ".cursor/rules/ask.mdc",
        "---\ndescription: Release process\n---\nTag releases.\n",
    );
    write(
        &root,
        ".cursor/skills/wiki/SKILL.md",
        "---\nname: wiki\ndescription: Update the wiki\n---\nWiki steps.\n",
    );
    write(&root, ".cursor/commands/review.md", "Review $ARGUMENTS\n");
    write(&root, "crates/x/AGENTS.md", "# X\n\nCrate rules.\n");
    write(&root, ".clinerules", "Cline rules.\n");
    write(&root, "src/lib.rs", "pub fn a() {}\n");
    write(&root, "src/a/b.rs", "pub fn b() {}\n");
    write(&root, "README.md", "readme\n");
    write(&root, ".petard/facts.json", LINKED_FACTS_JSON);
    root
}

fn golden_section() -> String {
    [
        "\n--- Project guidelines (Facts) ---\n",
        compile::INTRO,
        "\n### .petard/guidelines/house.md\n# House\n\nPetard house rules.\n",
        "\n### AGENTS.md\n# Agents\n\nUse ports and adapters.\n",
        "\n### CLAUDE.md\n# Claude\n\nRun the tests.\n",
        "\n### .github/copilot-instructions.md\nCopilot notes.\n",
        "\n### .cursor/rules/always.mdc\nAlways rule.\n",
        "\n### .cursorrules\nLegacy rules.\n",
        "\nAvailable on request (load one with facts_read and its id when relevant):\n",
        "- rule:cursor:.cursor/rules/ask.mdc: ask.mdc (.cursor/rules/ask.mdc) - Release process\n",
        "- skill:cursor:.cursor/skills/wiki/SKILL.md: wiki (.cursor/skills/wiki/SKILL.md) - Update the wiki\n",
        "- doc:docs:README.md: README.md (README.md) - readme\n",
        "\nPath-scoped rules and nested AGENTS.md files attach automatically when your tools touch matching paths.\n",
    ]
    .concat()
}

#[test]
fn compiled_section_is_golden_and_follows_the_precedence_tiers() {
    let root = compile_repo("golden");
    let idx = build(&root, "local");
    let c = compile::compile(&idx.items, idx.budget.cap_chars as usize);
    assert_eq!(c.section, golden_section());
    assert_eq!(
        c.included,
        [
            "guideline:petard:.petard/guidelines/house.md",
            "guideline:agents:AGENTS.md",
            "guideline:claude:CLAUDE.md",
            "guideline:copilot:.github/copilot-instructions.md",
            "rule:cursor:.cursor/rules/always.mdc",
            "guideline:cursor_legacy:.cursorrules",
        ]
    );
    assert!(c.demoted.is_empty());
    assert_eq!(
        c.on_request,
        [
            "rule:cursor:.cursor/rules/ask.mdc",
            "skill:cursor:.cursor/skills/wiki/SKILL.md",
            "doc:docs:README.md"
        ]
    );
    // GET /context (#266): each entry with what it adds, attached ones first.
    let attached: Vec<&str> = c
        .entries
        .iter()
        .filter(|e| e.attached)
        .map(|e| e.id.as_str())
        .collect();
    assert_eq!(attached, c.included);
    let offered: Vec<&str> = c
        .entries
        .iter()
        .filter(|e| !e.attached)
        .map(|e| e.id.as_str())
        .collect();
    assert_eq!(offered, c.on_request);
    let attached_chars: usize = c
        .entries
        .iter()
        .filter(|e| e.attached)
        .map(|e| e.chars)
        .sum();
    assert_eq!(attached_chars, c.always_chars);
    for e in &c.entries {
        let line_or_block = if e.attached {
            format!("### {}", find(&idx, &e.id).rel_path)
        } else {
            format!("- {}: ", e.id)
        };
        assert!(c.section.contains(&line_or_block), "{}", e.id);
    }
    let wiki = c
        .entries
        .iter()
        .find(|e| e.id.starts_with("skill:"))
        .unwrap();
    assert_eq!(
        wiki.chars,
        "- skill:cursor:.cursor/skills/wiki/SKILL.md: wiki (.cursor/skills/wiki/SKILL.md) - Update the wiki\n".len()
    );
    assert_eq!(wiki.kind, FactKind::Skill);
    assert!(
        !c.section.contains("Review $ARGUMENTS"),
        "commands are invoke-only"
    );
    assert!(
        !c.section.contains("Cline rules"),
        "unlinked files never inject"
    );
    assert!(
        !c.section.contains("Crate rules"),
        "nested AGENTS.md attaches by path"
    );
    assert_eq!(idx.budget.cap_chars as usize, compile::DEFAULT_BUDGET_CHARS);
    assert_eq!(idx.budget.included_ids, c.included);
    assert_eq!(idx.budget.always_chars as usize, c.always_chars);
    let glob_rule = find(&idx, "rule:cursor:.cursor/rules/glob.mdc");
    assert_eq!(glob_rule.apply_mode, ApplyMode::AutoGlob);
    assert_eq!(
        glob_rule.rule_meta.as_ref().unwrap().matched_files_count,
        Some(2)
    );
    assert_eq!(
        find(&idx, "rule:cursor:.cursor/rules/ask.mdc")
            .rule_meta
            .as_ref()
            .unwrap()
            .matched_files_count,
        None
    );

    // A numeric override moves an item across tiers; ties break on depth then path.
    write(
        &root,
        ".petard/facts.json",
        facts_json(|v| {
            v["items"] = json!({ "guideline:cursor_legacy:.cursorrules": { "precedence": 1 } })
        }),
    );
    let idx = build(&root, "local");
    let c = compile::compile(&idx.items, idx.budget.cap_chars as usize);
    assert_eq!(c.included[0], "guideline:cursor_legacy:.cursorrules");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn matched_files_count_tracks_added_files() {
    let root = compile_repo("count");
    let p = project_ref(&root, "local");
    let ScanOutcome::Built { fingerprint, .. } = index::scan(&p, None, false) else {
        panic!("first scan builds");
    };
    write(&root, "src/new.rs", "pub fn n() {}\n");
    let ScanOutcome::Built { index, .. } = index::scan(&p, Some(fingerprint), false) else {
        panic!("a new source file must re-index for glob counts");
    };
    let rule = find(&index, "rule:cursor:.cursor/rules/glob.mdc");
    assert_eq!(
        rule.rule_meta.as_ref().unwrap().matched_files_count,
        Some(3)
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn budget_demotes_whole_items_and_never_truncates() {
    assert_eq!(compile::budget_chars(None), compile::DEFAULT_BUDGET_CHARS);
    assert_eq!(compile::budget_chars(Some(10)), compile::MIN_BUDGET_CHARS);
    assert_eq!(
        compile::budget_chars(Some(1_000_000)),
        compile::MAX_BUDGET_CHARS
    );

    let root = compile_repo("budget");
    let huge = "y".repeat(compile::ITEM_MAX_CHARS + 1);
    write(&root, ".petard/guidelines/house.md", &huge);
    write(
        &root,
        "AGENTS.md",
        format!("# Agents\n\n{}\n", "a".repeat(1_500)),
    );
    write(
        &root,
        "CLAUDE.md",
        format!("# Claude\n\n{}\n", "c".repeat(1_000)),
    );
    write(
        &root,
        ".petard/facts.json",
        facts_json(|v| v["budget_chars"] = json!(2000)),
    );
    let idx = build(&root, "local");
    assert_eq!(idx.budget.cap_chars, 2_000);
    let c = compile::compile(&idx.items, idx.budget.cap_chars as usize);
    assert_eq!(c.included, ["guideline:agents:AGENTS.md"]);
    let reasons: Vec<(&str, compile::DemoteReason)> = c
        .demoted
        .iter()
        .map(|d| (d.id.as_str(), d.reason))
        .collect();
    use compile::DemoteReason::*;
    assert_eq!(
        reasons,
        [
            ("guideline:petard:.petard/guidelines/house.md", ItemTooLarge),
            ("guideline:claude:CLAUDE.md", OverBudget),
            (
                "guideline:copilot:.github/copilot-instructions.md",
                OverBudget
            ),
            ("rule:cursor:.cursor/rules/always.mdc", OverBudget),
            ("guideline:cursor_legacy:.cursorrules", OverBudget),
        ],
        "once one item overflows, every weaker one is demoted too"
    );
    assert!(c.always_chars <= 2_000);
    assert!(!c.section.contains("### .petard/guidelines/house.md"));
    assert!(!c.section.contains("### CLAUDE.md"));
    assert!(
        !c.section.contains(&"y".repeat(200)),
        "only a capped hint, no body"
    );
    assert!(
        !c.section.contains(&"c".repeat(200)),
        "only a capped hint, no body"
    );
    assert!(!c.section.contains("### .github/copilot-instructions.md"));
    assert!(c.section.contains(&"a".repeat(1_500)));
    assert!(c.section.contains(
        "- guideline:petard:.petard/guidelines/house.md: house.md (.petard/guidelines/house.md) - yyy"
    ));
    assert!(c.section.contains("[left out: too large for the prompt]"));
    assert!(c
        .section
        .contains("- guideline:claude:CLAUDE.md: Claude (CLAUDE.md) - ccc"));
    assert!(c.section.contains("[left out: over the prompt budget]"));
    assert_eq!(c.on_request[..5], idx.budget.demoted_ids[..]);
    let line = c
        .section
        .lines()
        .find(|l| l.contains("house.md (.petard"))
        .unwrap();
    assert!(line.len() < 300, "hints are capped: {}", line.len());

    let read = compile::read(&idx, "guideline:petard:.petard/guidelines/house.md");
    assert_eq!(read["ok"], true, "demoted items stay loadable");
    assert_eq!(read["body"].as_str().unwrap().trim(), huge);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn empty_or_untrusted_projects_compile_to_nothing() {
    let root = std::env::temp_dir().join(format!("petard-facts-c-empty-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    write(&root, "src/main.rs", "fn main() {}\n");
    let idx = build(&root, "local");
    assert_eq!(
        compile::compile(&idx.items, 16_000),
        compile::Compiled {
            budget_chars: 16_000,
            ..Default::default()
        }
    );
    let _ = fs::remove_dir_all(&root);

    let root = compile_repo("untrusted");
    let idx = build(&root, "github");
    let c = compile::compile(&idx.items, 16_000);
    assert!(c.section.is_empty() && c.included.is_empty());
    let r = compile::read(&idx, "guideline:agents:AGENTS.md");
    assert_eq!(
        (
            r["ok"].clone(),
            r["error"].clone(),
            r["enabled_source"].clone()
        ),
        (json!(false), json!("disabled"), json!("untrusted"))
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn glob_rules_and_nested_agents_attach_once_per_turn() {
    let root = compile_repo("attach");
    let idx = Arc::new(build(&root, "local"));
    let mut turn = TurnFacts::new(Some(Arc::clone(&idx)));
    assert_eq!(turn.attach(&["README.md".into()]), None);
    let first = turn.attach(&["src/a/b.rs".into()]).unwrap();
    assert_eq!(
        first,
        "[Facts - Rule attached: .cursor/rules/glob.mdc] applies to src/a/b.rs\nUse rustfmt."
    );
    assert_eq!(turn.attach(&["src/lib.rs".into()]), None, "once per turn");
    let nested = turn.attach(&["crates/x/src/main.rs".into()]).unwrap();
    assert_eq!(
        nested,
        "[Facts - Guideline attached: crates/x/AGENTS.md] applies to crates/x/src/main.rs\n# X\n\nCrate rules."
    );
    assert!(compile::scoped_matches(&idx.items, &["crates/xy/a.rs".into()]).is_empty());
    let dir_hit = compile::scoped_matches(&idx.items, &["crates/x".into()]);
    assert_eq!(
        dir_hit.len(),
        1,
        "workspace_list of the scope dir attaches too"
    );
    assert_eq!(
        turn.attached_ids().collect::<Vec<_>>(),
        [
            "guideline:agents:crates/x/AGENTS.md",
            "rule:cursor:.cursor/rules/glob.mdc"
        ]
    );

    let untrusted = Arc::new(build(&root, "clone"));
    let mut turn = TurnFacts::new(Some(untrusted));
    assert_eq!(
        turn.attach(&["src/lib.rs".into(), "crates/x/a.rs".into()]),
        None
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn scoped_attach_is_capped_and_offers_the_rest_via_facts_read() {
    let root = std::env::temp_dir().join(format!("petard-facts-c-cap-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let mut linked = Vec::new();
    write(
        &root,
        ".cursor/rules/a0.mdc",
        format!(
            "---\nglobs: \"**/*.txt\"\n---\n{}\n",
            "z".repeat(compile::ATTACH_MAX_CHARS)
        ),
    );
    linked.push(".cursor/rules/a0.mdc".to_string());
    for n in 1..=5 {
        let rel = format!(".cursor/rules/g{n}.mdc");
        write(
            &root,
            &rel,
            format!("---\nglobs: \"*.txt\"\n---\nRule {n}.\n"),
        );
        linked.push(rel);
    }
    write(
        &root,
        ".petard/facts.json",
        json!({ "linked": linked }).to_string(),
    );
    let idx = Arc::new(build(&root, "local"));
    let mut turn = TurnFacts::new(Some(idx));
    let text = turn.attach(&["notes/a.txt".into()]).unwrap();
    assert_eq!(text.matches("] applies to notes/a.txt\n").count(), 3);
    for n in 1..=3 {
        assert!(text.contains(&format!("[Facts - Rule attached: .cursor/rules/g{n}.mdc]")));
    }
    for rel in ["a0", "g4", "g5"] {
        assert!(
            text.contains(&format!(
                "[Facts - Rule available: .cursor/rules/{rel}.mdc] applies to notes/a.txt; over this turn's attach limit, load it with facts_read {{\"id\": \"rule:cursor:.cursor/rules/{rel}.mdc\"}}"
            )),
            "{rel}"
        );
    }
    assert!(!text.contains("zzzzzzzzzz"));
    assert_eq!(
        turn.attach(&["b.txt".into()]),
        None,
        "offered items are not repeated"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn touched_paths_come_from_workspace_and_build_args_only() {
    use compile::touched_paths as t;
    assert_eq!(
        t("workspace_read", &json!({ "path": "./src//x.rs" })),
        ["src/x.rs"]
    );
    assert_eq!(
        t("workspace_patch", &json!({ "path": "a\\b.rs" })),
        ["a/b.rs"]
    );
    assert_eq!(
        t(
            "exec_build",
            &json!({ "source": "a.c", "sources": ["a.c", "b.c"] })
        ),
        ["a.c", "b.c"]
    );
    assert_eq!(t("exec_test", &json!({ "source": "t.rs" })), ["t.rs"]);
    for bad in ["../etc/passwd", "/abs/x", "C:/x", ".", ""] {
        assert!(
            t("workspace_read", &json!({ "path": bad })).is_empty(),
            "{bad}"
        );
    }
    assert!(t("write_memory", &json!({ "path": "x" })).is_empty());
    assert!(t("workspace_read", &json!({})).is_empty());
}

#[test]
fn facts_read_is_an_observe_only_host_local_tool_with_a_schema() {
    assert!(crate::provider::is_host_local_tool("facts_read"));
    assert!(crate::provider::is_parallel_safe_tool("facts_read"));
    let class = crate::run_control::classify("facts_read");
    assert_eq!(
        (class.class, class.checkpoint, class.intrusive),
        ("observe", false, false)
    );
    let schema = crate::provider::host_local_tool_schemas()
        .into_iter()
        .find(|t| t["function"]["name"] == "facts_read")
        .expect("facts_read schema");
    assert_eq!(schema["function"]["parameters"]["required"], json!(["id"]));
    assert_eq!(
        crate::provider::tool_result_max_chars("facts_read", true),
        crate::provider::TOOL_RESULT_MAX_CHARS_WORKSPACE_READ
    );
}

#[test]
fn change_nudge_fires_only_when_active_guidance_changes() {
    let root = compile_repo("nudge");
    let first = Arc::new(build(&root, "local"));
    let mut turn = TurnFacts::new(Some(Arc::clone(&first)));
    assert_eq!(turn.observe(Arc::clone(&first)), None);

    write(&root, "AGENTS.md", "# Agents\n\nUse hexagonal layers.\n");
    let edited = Arc::new(build(&root, "local"));
    let nudge = turn.observe(Arc::clone(&edited)).unwrap();
    assert!(nudge.starts_with("[Facts - Guidelines changed]"), "{nudge}");
    assert!(nudge.contains("Changed:\n- guideline:agents:AGENTS.md (AGENTS.md)\n"));
    assert!(!nudge.contains("Added:") && !nudge.contains("Disabled"));
    assert!(nudge.contains("--- Project guidelines (Facts) ---"));
    assert!(nudge.contains("Use hexagonal layers."));
    assert_eq!(turn.observe(Arc::clone(&edited)), None, "same index: quiet");

    write(
        &root,
        ".petard/facts.json",
        facts_json(|v| {
            v["items"] = json!({ "guideline:claude:CLAUDE.md": { "enabled": false } });
            v["linked"]
                .as_array_mut()
                .unwrap()
                .push(json!(".clinerules"));
        }),
    );
    let toggled = Arc::new(build(&root, "local"));
    let nudge = turn.observe(Arc::clone(&toggled)).unwrap();
    assert!(
        nudge.contains("Added:\n- guideline:cline:.clinerules (.clinerules)\n"),
        "{nudge}"
    );
    assert!(
        nudge.contains("Disabled (no longer applies):\n- guideline:claude:CLAUDE.md (CLAUDE.md)\n")
    );

    // Reordering changes the hash but not what applies: no nudge.
    let mut reordered = (*toggled).clone();
    reordered.index_hash = "fnv64:reordered".into();
    reordered.items.reverse();
    assert_eq!(turn.observe(Arc::new(reordered)), None);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn facts_read_serves_enabled_linked_items_only() {
    let root = compile_repo("read");
    write(
        &root,
        ".petard/facts.json",
        facts_json(|v| v["items"] = json!({ "guideline:claude:CLAUDE.md": { "enabled": false } })),
    );
    let idx = build(&root, "local");
    let ok = compile::read(&idx, "skill:cursor:.cursor/skills/wiki/SKILL.md");
    assert_eq!(ok["ok"], true);
    assert_eq!(ok["kind"], "skill");
    assert_eq!(ok["body"], "Wiki steps.\n");
    assert_eq!(ok["truncated"], false);
    let cmd = compile::read(&idx, "command:cursor:.cursor/commands/review.md");
    assert_eq!(cmd["body"], "Review $ARGUMENTS\n");
    for (id, error) in [
        ("guideline:claude:CLAUDE.md", "disabled"),
        ("guideline:cline:.clinerules", "not_linked"),
        ("rule:cursor:nope.mdc", "not_found"),
    ] {
        let r = compile::read(&idx, id);
        assert_eq!(
            (r["ok"].clone(), r["error"].clone()),
            (json!(false), json!(error)),
            "{id}"
        );
        assert!(r.get("body").is_none());
    }
    let _ = fs::remove_dir_all(&root);
}

// ---- Override and import routes ----

async fn send(state: &Arc<Mutex<HostState>>, m: &str, p: &str, q: &str, body: Value) -> Reply {
    handle(state, m, p, q, &body).await
}

fn overrides_on_disk(root: &Path) -> Value {
    serde_json::from_slice(&fs::read(store::overrides_path(root)).unwrap()).unwrap()
}

fn listed<'a>(list: &'a Value, rel: &str) -> Option<&'a Value> {
    list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["rel_path"] == rel)
}

#[tokio::test]
async fn import_links_ignores_and_trusts_with_git_exclude() {
    let root = compile_repo("import");
    fs::create_dir_all(root.join(".git")).unwrap();
    let (state, mut rx) = state_with(Some(&root), "clone").await;
    let (_, before) = call(&state, "GET", "/facts", "").await;
    assert_eq!(before["trusted"], false);
    let epoch0 = before["scan_epoch"].as_u64().unwrap();
    drain(&mut rx);

    let (code, body) = send(
        &state,
        "POST",
        "/facts/import",
        "",
        json!({ "mode": "link", "paths": [".clinerules"] }),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let cline = listed(&body, ".clinerules").expect("linked in place");
    assert_eq!(cline["link_mode"], "linked");
    assert_eq!(cline["enabled_source"], "untrusted");
    assert!(body["scan_epoch"].as_u64().unwrap() > epoch0);
    assert_eq!(drain(&mut rx)[0]["reason"], "import");
    let disk = overrides_on_disk(&root);
    assert!(disk["linked"]
        .as_array()
        .unwrap()
        .contains(&json!(".clinerules")));
    assert_eq!(disk["version"], 1);
    assert_eq!(
        fs::read_to_string(root.join(".git/info/exclude")).unwrap(),
        "/.petard/\n"
    );

    let (code, body) = send(
        &state,
        "POST",
        "/facts/import",
        "",
        json!({ "mode": "trust_repo" }),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["trusted"], true);
    assert_eq!(listed(&body, "AGENTS.md").unwrap()["enabled"], true);
    assert_eq!(overrides_on_disk(&root)["trust_repo"], true);

    let (_, body) = send(
        &state,
        "POST",
        "/facts/import",
        "",
        json!({ "mode": "ignore", "paths": ["AGENTS.md"] }),
    )
    .await;
    assert!(listed(&body, "AGENTS.md").is_none());
    let det = body["detected"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["rel_path"] == "AGENTS.md")
        .unwrap();
    assert_eq!(det["ignored"], true);
    let (_, body) = send(
        &state,
        "POST",
        "/facts/import",
        "",
        json!({ "mode": "unignore", "paths": ["AGENTS.md"] }),
    )
    .await;
    assert_eq!(listed(&body, "AGENTS.md").unwrap()["link_mode"], "linked");

    for (payload, code, error) in [
        (
            json!({ "mode": "link", "paths": ["src/lib.rs"] }),
            403,
            "path_not_allowed",
        ),
        (
            json!({ "mode": "link", "paths": ["../AGENTS.md"] }),
            403,
            "path_not_allowed",
        ),
        (
            json!({ "mode": "copy", "paths": ["src/lib.rs"] }),
            403,
            "path_not_allowed",
        ),
        (
            json!({ "mode": "nuke", "paths": [".clinerules"] }),
            400,
            "bad_mode",
        ),
        (json!({ "mode": "link", "paths": [] }), 400, "bad_request"),
        (json!({ "mode": "link" }), 400, "bad_request"),
        (
            json!({ "mode": "trust_repo", "trusted": "yes" }),
            400,
            "bad_request",
        ),
    ] {
        let (c, b) = send(&state, "POST", "/facts/import", "", payload.clone()).await;
        assert_eq!((c, b["error"].as_str()), (code, Some(error)), "{payload}");
    }
    let (c, _) = call(&state, "GET", "/facts/import", "").await;
    assert_eq!(c, 405);
    let lines = fs::read_to_string(root.join(".git/info/exclude")).unwrap();
    assert_eq!(
        lines.matches("/.petard/").count(),
        1,
        "exclude line added once"
    );
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn override_put_toggles_without_etag_and_persists() {
    let root = compile_repo("put");
    let (state, mut rx) = state_with(Some(&root), "local").await;
    let (_, before) = call(&state, "GET", "/facts", "").await;
    let epoch0 = before["scan_epoch"].as_u64().unwrap();
    drain(&mut rx);
    let agents = "/facts/items/guideline%3Aagents%3AAGENTS.md";

    let (code, body) = send(&state, "PUT", agents, "", json!({ "enabled": false })).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["item"]["enabled"], false);
    assert_eq!(body["item"]["enabled_source"], "override");
    let epoch1 = body["scan_epoch"].as_u64().unwrap();
    assert!(epoch1 > epoch0);
    let events = drain(&mut rx);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["reason"], "override");
    assert_eq!(events[0]["scan_epoch"], epoch1);
    assert_eq!(
        overrides_on_disk(&root)["items"]["guideline:agents:AGENTS.md"],
        json!({ "enabled": false })
    );
    assert!(!root.join(".git").exists(), "no .git: nothing created");
    let (_, compiled) = call(&state, "GET", "/facts/compiled", "").await;
    assert!(!compiled["system_section"]
        .as_str()
        .unwrap()
        .contains("ports and adapters"));

    let (code, body) = send(
        &state,
        "PUT",
        agents,
        "",
        json!({ "enabled": null, "precedence": -5 }),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["item"]["enabled_source"], "default");
    assert_eq!(body["item"]["precedence"], -5);
    let (_, compiled) = call(&state, "GET", "/facts/compiled", "").await;
    assert_eq!(compiled["included_ids"][0], "guideline:agents:AGENTS.md");

    let (code, body) = send(&state, "PUT", agents, "", json!({ "ignored": true })).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["item"]["link_mode"], "detected");
    assert_eq!(overrides_on_disk(&root)["ignored"], json!(["AGENTS.md"]));

    for (payload, code, error) in [
        (
            json!({ "raw_text": "x", "expected_etag": "e" }),
            403,
            "not_linked",
        ),
        (json!({ "precedence": 99_999 }), 400, "bad_request"),
        (json!({ "enabled": "no" }), 400, "bad_request"),
        (json!({ "ignored": null }), 400, "bad_request"),
        (json!({}), 400, "bad_request"),
        (json!([1]), 400, "bad_request"),
    ] {
        let (c, b) = send(&state, "PUT", agents, "", payload.clone()).await;
        assert_eq!((c, b["error"].as_str()), (code, Some(error)), "{payload}");
    }
    let (c, b) = send(
        &state,
        "PUT",
        "/facts/items/rule%3Anope",
        "",
        json!({ "enabled": true }),
    )
    .await;
    assert_eq!((c, b["error"].as_str()), (404, Some("not_found")));

    write(&root, ".petard/facts.json", "{broken");
    let (c, b) = send(&state, "PUT", agents, "", json!({ "enabled": true })).await;
    assert_eq!((c, b["error"].as_str()), (409, Some("facts_json_invalid")));
    assert_eq!(
        fs::read_to_string(store::overrides_path(&root)).unwrap(),
        "{broken",
        "a malformed file is never overwritten"
    );
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn compiled_route_returns_the_exact_section_and_path_attachments() {
    let root = compile_repo("route");
    let (state, _rx) = state_with(Some(&root), "local").await;
    let (code, body) = call(
        &state,
        "GET",
        "/facts/compiled",
        "paths=src%2Flib.rs,crates/x/main.rs,README.md,../x",
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["system_section"], golden_section());
    assert_eq!(body["title"], "Project guidelines (Facts)");
    let chars = golden_section().chars().count();
    assert_eq!(body["chars"], chars);
    assert_eq!(body["token_estimate"], chars.div_ceil(4));
    assert_eq!(body["budget_chars"], 16_000);
    assert_eq!(body["item_cap_chars"], 8_000);
    assert_eq!(body["demoted_ids"], json!([]));
    assert_eq!(body["included_ids"].as_array().unwrap().len(), 6);
    assert_eq!(
        body["paths"],
        json!(["src/lib.rs", "crates/x/main.rs", "README.md"])
    );
    assert_eq!(
        body["attached_for_paths"],
        json!([
            { "id": "guideline:agents:crates/x/AGENTS.md", "rel_path": "crates/x/AGENTS.md", "matched_path": "crates/x/main.rs", "attached": true },
            { "id": "rule:cursor:.cursor/rules/glob.mdc", "rel_path": ".cursor/rules/glob.mdc", "matched_path": "src/lib.rs", "attached": true },
        ])
    );
    let text = body["attachment_text"].as_str().unwrap();
    assert!(text.contains("[Facts - Rule attached: .cursor/rules/glob.mdc] applies to src/lib.rs"));
    let (_, none) = call(&state, "GET", "/facts/compiled", "").await;
    assert_eq!(none["attached_for_paths"], json!([]));
    assert_eq!(none["attachment_text"], Value::Null);
    let (c, _) = call(&state, "POST", "/facts/compiled", "").await;
    assert_eq!(c, 405);
    let _ = fs::remove_dir_all(&root);
}

const SOLID: &str = "/facts/items/rule%3Acursor%3A.cursor%2Frules%2Fsolid.mdc";

async fn item(state: &Arc<Mutex<HostState>>, path: &str) -> Value {
    let (code, body) = call(state, "GET", path, "").await;
    assert_eq!(code, 200, "{body}");
    body["item"].clone()
}

#[tokio::test]
async fn content_put_keeps_bom_crlf_and_unknown_keys_and_checks_the_etag() {
    let root = fixture_repo("edit");
    let (state, mut rx) = state_with(Some(&root), "local").await;
    let (surface, mut touches) =
        crate::review_client::test_support::fake_surface(|_, _| (200, "{}".into())).await;
    state.lock().await.surface_url = surface;
    let before = item(&state, SOLID).await;
    let etag0 = before["etag"].as_str().unwrap().to_string();
    drain(&mut rx);

    let (code, body) = send(
        &state,
        "PUT",
        SOLID,
        "",
        json!({ "expected_etag": etag0, "description": "SOLID v2", "body": "# SOLID\nNew body\n" }),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let on_disk = fs::read(root.join(".cursor/rules/solid.mdc")).unwrap();
    let want = format!(
        "\u{feff}---\r\ndescription: SOLID v2\r\n{SOLID_EXTRA}alwaysApply: true\r\n---\r\n# SOLID\r\nNew body\r\n"
    );
    assert_eq!(String::from_utf8(on_disk).unwrap(), want);
    assert_eq!(body["item"]["rule_meta"]["description"], "SOLID v2");
    assert_eq!(body["item"]["rule_meta"]["extra_frontmatter"], SOLID_EXTRA);
    assert_eq!(body["item"]["has_bom"], true);
    let etag1 = body["item"]["etag"].as_str().unwrap().to_string();
    assert_ne!(etag1, etag0);
    let events = drain(&mut rx);
    assert_eq!(events.last().unwrap()["reason"], "edit");
    let (_, _, touch) = touches.recv().await.expect("review touch");
    assert!(touch.contains(".cursor/rules/solid.mdc"), "{touch}");

    let (code, body) = send(
        &state,
        "PUT",
        SOLID,
        "",
        json!({ "expected_etag": etag0, "raw_text": "lost" }),
    )
    .await;
    assert_eq!((code, body["error"].as_str()), (409, Some("etag_mismatch")));
    assert_eq!(body["current"]["etag"], etag1);
    assert_eq!(body["current_etag"], etag1);

    let (code, body) = send(
        &state,
        "PUT",
        SOLID,
        "",
        json!({
            "expected_etag": etag1,
            "rule_meta": { "apply_mode": "auto_glob", "globs": ["src/**/*.rs"] },
        }),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["item"]["apply_mode"], "auto_glob");
    assert_eq!(body["item"]["rule_meta"]["globs"], json!(["src/**/*.rs"]));
    assert_eq!(body["warnings"], json!([]));
    let text = fs::read_to_string(root.join(".cursor/rules/solid.mdc")).unwrap();
    assert!(
        text.contains("alwaysApply: false\r\nglobs: src/**/*.rs\r\n---\r\n"),
        "{text}"
    );
    assert!(text.contains(SOLID_EXTRA));

    let etag2 = body["item"]["etag"].as_str().unwrap().to_string();
    let (code, body) = send(
        &state,
        "PUT",
        SOLID,
        "",
        json!({ "expected_etag": etag2, "raw_text": "---\nalwaysApply: true\n---\nraw\n", "precedence": 3 }),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(
        fs::read(root.join(".cursor/rules/solid.mdc")).unwrap(),
        b"\xEF\xBB\xBF---\r\nalwaysApply: true\r\n---\r\nraw\r\n"
    );
    assert_eq!(body["item"]["precedence"], 3);

    let etag3 = body["item"]["etag"].as_str().unwrap().to_string();
    for (payload, code, error) in [
        (json!({ "raw_text": "x" }), 400, "etag_required"),
        (
            json!({ "expected_etag": etag3, "raw_text": 5 }),
            400,
            "bad_request",
        ),
        (
            json!({ "expected_etag": etag3, "title": "T" }),
            422,
            "validation_failed",
        ),
        (
            json!({ "expected_etag": etag3, "rule_meta": { "apply_mode": "auto_glob", "globs": [] } }),
            422,
            "validation_failed",
        ),
        (
            json!({ "expected_etag": etag3, "body": "x".repeat(index::MAX_FILE_BYTES as usize) }),
            422,
            "validation_failed",
        ),
    ] {
        let (c, b) = send(&state, "PUT", SOLID, "", payload.clone()).await;
        assert_eq!((c, b["error"].as_str()), (code, Some(error)), "{payload}");
    }
    let (_, b) = send(
        &state,
        "PUT",
        SOLID,
        "",
        json!({ "expected_etag": etag3, "title": "T" }),
    )
    .await;
    assert_eq!(b["warnings"][0]["code"], "not_editable");

    while touches.try_recv().is_ok() {}
    let petard = "/facts/items/rule%3Apetard%3A.petard%2Frules%2Fr.md";
    let etag = item(&state, petard).await["etag"]
        .as_str()
        .unwrap()
        .to_string();
    let (code, body) = send(
        &state,
        "PUT",
        petard,
        "",
        json!({ "expected_etag": etag, "body": "Petard rule v2\n" }),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(
        fs::read_to_string(root.join(".petard/rules/r.md")).unwrap(),
        "Petard rule v2\n"
    );
    assert!(
        touches.try_recv().is_err(),
        ".petard files are not sent to Human Review"
    );

    send(
        &state,
        "POST",
        "/facts/import",
        "",
        json!({ "mode": "link", "paths": [".cursor/rules/huge.mdc"] }),
    )
    .await;
    let huge = "/facts/items/rule%3Acursor%3A.cursor%2Frules%2Fhuge.mdc";
    let etag = item(&state, huge).await["etag"]
        .as_str()
        .unwrap()
        .to_string();
    let (c, b) = send(
        &state,
        "PUT",
        huge,
        "",
        json!({ "expected_etag": etag, "raw_text": "x" }),
    )
    .await;
    assert_eq!((c, b["error"].as_str()), (403, Some("read_only")));
    assert_eq!(b["read_only_reason"], "too_large");
    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn content_put_refuses_to_write_through_a_symlink() {
    let root = fixture_repo("symlink-put");
    std::os::unix::fs::symlink(root.join("AGENTS.md"), root.join(".cursor/rules/link.mdc"))
        .unwrap();
    let (state, _rx) = state_with(Some(&root), "local").await;
    send(
        &state,
        "POST",
        "/facts/import",
        "",
        json!({ "mode": "link", "paths": [".cursor/rules/link.mdc"] }),
    )
    .await;
    let link = "/facts/items/rule%3Acursor%3A.cursor%2Frules%2Flink.mdc";
    let etag = item(&state, link).await["etag"]
        .as_str()
        .unwrap()
        .to_string();
    let (c, b) = send(
        &state,
        "PUT",
        link,
        "",
        json!({ "expected_etag": etag, "raw_text": "x" }),
    )
    .await;
    assert_eq!(
        (c, b["error"].as_str()),
        (403, Some("symlink_refused")),
        "{b}"
    );
    assert_eq!(
        fs::read_to_string(root.join("AGENTS.md")).unwrap(),
        "# Agents\n\nUse ports and adapters.\n"
    );
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn create_then_unlink_and_delete_to_trash() {
    let root = compile_repo("create");
    fs::create_dir_all(root.join(".git")).unwrap();
    let (state, mut rx) = state_with(Some(&root), "local").await;
    call(&state, "GET", "/facts", "").await;
    drain(&mut rx);

    let rule = json!({
        "kind": "rule", "target": "cursor_rule", "slug": "rust-style",
        "description": "Rust", "globs": ["src/**/*.rs"], "body": "Use rustfmt."
    });
    let (code, body) = send(&state, "POST", "/facts/items", "", rule.clone()).await;
    assert_eq!(code, 201, "{body}");
    assert_eq!(
        body["item"]["id"],
        "rule:cursor:.cursor/rules/rust-style.mdc"
    );
    assert_eq!(body["item"]["link_mode"], "linked");
    assert_eq!(body["item"]["apply_mode"], "auto_glob");
    assert!(overrides_on_disk(&root)["linked"]
        .as_array()
        .unwrap()
        .contains(&json!(".cursor/rules/rust-style.mdc")));
    assert_eq!(drain(&mut rx).last().unwrap()["reason"], "create");
    let (c, b) = send(&state, "POST", "/facts/items", "", rule).await;
    assert_eq!((c, b["error"].as_str()), (409, Some("already_exists")));

    let (code, body) = send(
        &state,
        "POST",
        "/facts/items",
        "",
        json!({ "kind": "skill", "slug": "pdf", "description": "Read PDFs", "body": "Steps" }),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    assert_eq!(
        body["item"]["id"],
        "skill:petard:.petard/skills/pdf/SKILL.md"
    );
    assert_eq!(body["item"]["link_mode"], "petard");
    assert_eq!(body["item"]["enabled"], true);
    let lines = fs::read_to_string(root.join(".git/info/exclude")).unwrap();
    assert!(lines.contains("/.petard/"));

    let (c, b) = send(
        &state,
        "POST",
        "/facts/items",
        "",
        json!({ "kind": "command", "slug": "help", "body": "x" }),
    )
    .await;
    assert_eq!((c, b["error"].as_str()), (422, Some("validation_failed")));
    assert_eq!(b["warnings"][0]["code"], "collides_with_builtin");
    let (c, _) = call(&state, "GET", "/facts/items", "").await;
    assert_eq!(c, 405);

    let rust = "/facts/items/rule%3Acursor%3A.cursor%2Frules%2Frust-style.mdc";
    let (code, body) = call(&state, "DELETE", rust, "mode=unlink").await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(
        body["removed_id"],
        "rule:cursor:.cursor/rules/rust-style.mdc"
    );
    assert_eq!(item(&state, rust).await["link_mode"], "detected");
    assert!(root.join(".cursor/rules/rust-style.mdc").is_file());
    let (c, b) = call(&state, "DELETE", rust, "mode=unlink").await;
    assert_eq!((c, b["error"].as_str()), (409, Some("not_linked")));

    let agents = "/facts/items/guideline%3Aagents%3AAGENTS.md";
    let (code, _) = call(&state, "DELETE", agents, "").await;
    assert_eq!(code, 200);
    assert_eq!(overrides_on_disk(&root)["ignored"], json!(["AGENTS.md"]));

    let house = "/facts/items/guideline%3Apetard%3A.petard%2Fguidelines%2Fhouse.md";
    let (c, b) = call(&state, "DELETE", house, "mode=unlink").await;
    assert_eq!((c, b["error"].as_str()), (400, Some("bad_mode")));
    let (c, b) = call(&state, "DELETE", house, "mode=delete_file").await;
    assert_eq!((c, b["error"].as_str()), (400, Some("etag_required")));
    let (c, b) = call(
        &state,
        "DELETE",
        house,
        "mode=delete_file&expected_etag=fnv64%3A0",
    )
    .await;
    assert_eq!((c, b["error"].as_str()), (409, Some("etag_mismatch")));
    let etag = item(&state, house).await["etag"]
        .as_str()
        .unwrap()
        .to_string();
    let q = format!(
        "mode=delete_file&expected_etag={}",
        etag.replace(':', "%3A")
    );
    let (code, body) = call(&state, "DELETE", house, &q).await;
    assert_eq!(code, 200, "{body}");
    let trash = body["trash_path"].as_str().unwrap();
    assert!(trash.starts_with(".petard/trash/") && trash.ends_with("/.petard/guidelines/house.md"));
    assert_eq!(
        fs::read_to_string(root.join(trash)).unwrap(),
        "# House\n\nPetard house rules.\n"
    );
    assert!(!root.join(".petard/guidelines/house.md").exists());
    let (c, _) = call(&state, "GET", house, "").await;
    assert_eq!(c, 404);
    let (c, b) = call(&state, "DELETE", house, "mode=shred").await;
    assert_eq!((c, b["error"].as_str()), (400, Some("bad_mode")));
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn copy_import_records_provenance_and_flags_divergence() {
    let root = fixture_repo("copy");
    let (state, _rx) = state_with(Some(&root), "local").await;
    call(&state, "GET", "/facts", "").await;
    let paths = json!([
        ".github/instructions/ts.instructions.md",
        ".cursor/rules/arch.mdc"
    ]);
    let (code, body) = send(
        &state,
        "POST",
        "/facts/import",
        "",
        json!({ "mode": "copy", "paths": paths }),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["copied"][0]["to"], ".petard/rules/ts.md");
    let ts = listed(&body, ".petard/rules/ts.md").unwrap();
    assert_eq!(ts["link_mode"], "copied");
    assert_eq!(
        ts["imported_from"],
        ".github/instructions/ts.instructions.md"
    );
    assert_eq!(ts["source_diverged"], false);
    assert_eq!(ts["apply_mode"], "auto_glob");
    assert_eq!(ts["rule_meta"]["globs"], json!(["**/*.ts", "**/*.tsx"]));
    let text = fs::read_to_string(root.join(".petard/rules/ts.md")).unwrap();
    assert!(!text.contains("applyTo"), "{text}");
    let arch = listed(&body, ".petard/rules/arch.md").unwrap();
    assert_eq!(arch["rule_meta"]["description"], "Layers");
    let copies = &overrides_on_disk(&root)["copies"];
    assert_eq!(
        copies[".petard/rules/arch.md"]["from"],
        ".cursor/rules/arch.mdc"
    );
    assert!(copies[".petard/rules/arch.md"]["from_etag"]
        .as_str()
        .unwrap()
        .starts_with("fnv64:"));

    let (c, b) = send(
        &state,
        "POST",
        "/facts/import",
        "",
        json!({ "mode": "copy", "paths": [".cursor/rules/arch.mdc"] }),
    )
    .await;
    assert_eq!((c, b["error"].as_str()), (409, Some("already_exists")));

    write(
        &root,
        ".cursor/rules/arch.mdc",
        "---\ndescription: Layers v2\n---\nArch\n",
    );
    let (_, body) = call(&state, "POST", "/facts/rescan", "").await;
    assert_eq!(
        listed(&body, ".petard/rules/arch.md").unwrap()["source_diverged"],
        true
    );
    assert_eq!(
        listed(&body, ".petard/rules/ts.md").unwrap()["source_diverged"],
        false
    );

    for (path, code, error) in [
        (".petard/rules/r.md", 400, "already_native"),
        (".windsurfrules", 403, "read_only"),
    ] {
        let (c, b) = send(
            &state,
            "POST",
            "/facts/import",
            "",
            json!({ "mode": "copy", "paths": [path] }),
        )
        .await;
        assert_eq!((c, b["error"].as_str()), (code, Some(error)), "{path}");
    }
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn tools_catalog_patch_persists_detaches_and_refuses_locked_tools() {
    let root = fixture_repo("tools");
    let (state, mut rx) = state_with(Some(&root), "local").await;
    let (code, body) = call(&state, "GET", "/facts/tools", "").await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["control"]["health"], "offline");
    let exec = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "tool:builtin:exec_build")
        .unwrap();
    assert_eq!(
        (exec["attached"].as_bool(), exec["toggleable"].as_bool()),
        (Some(true), Some(true))
    );
    drain(&mut rx);

    let (code, body) = send(
        &state,
        "PATCH",
        "/facts/tools/exec_build",
        "",
        json!({ "attached": false }),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["tool"]["attached"], false);
    assert_eq!(body["detached_tools"], json!(["exec_build"]));
    assert_eq!(drain(&mut rx).last().unwrap()["reason"], "tools");
    assert_eq!(
        overrides_on_disk(&root)["tools"],
        json!({ "exec_build": { "attached": false } })
    );
    assert!(is_tool_detached(&*state.lock().await, "exec_build"));
    let (code, _) = send(
        &state,
        "PATCH",
        "/facts/tools/tool%3Abuiltin%3Arun_binary",
        "",
        json!({ "attached": false }),
    )
    .await;
    assert_eq!(code, 200);
    let (_, list) = call(&state, "GET", "/facts", "").await;
    assert_eq!(list["detached_tools"], json!(["exec_build", "run_binary"]));

    for (path, payload, code, error) in [
        (
            "/facts/tools/workspace_write",
            json!({ "attached": false }),
            409,
            "locked",
        ),
        (
            "/facts/tools/github",
            json!({ "attached": true }),
            409,
            "not_toggleable",
        ),
        (
            "/facts/tools/nope",
            json!({ "attached": false }),
            404,
            "unknown_tool",
        ),
        (
            "/facts/tools/exec_build",
            json!({ "attached": "no" }),
            400,
            "bad_request",
        ),
    ] {
        let (c, b) = send(&state, "PATCH", path, "", payload).await;
        assert_eq!((c, b["error"].as_str()), (code, Some(error)), "{path}");
        if error == "locked" {
            assert_eq!(b["lock_reason"], tools::LOCK_REASON);
        }
    }
    let (c, _) = call(&state, "POST", "/facts/tools", "").await;
    assert_eq!(c, 405);

    send(
        &state,
        "PATCH",
        "/facts/tools/exec_build",
        "",
        json!({ "attached": true }),
    )
    .await;
    send(
        &state,
        "PATCH",
        "/facts/tools/run_binary",
        "",
        json!({ "attached": true }),
    )
    .await;
    assert!(overrides_on_disk(&root).get("tools").is_none());

    write(
        &root,
        ".petard/facts.json",
        r#"{"tools":{"reset":{"attached":false},"evaluate":{"attached":false,"note":"keep"}}}"#,
    );
    let (_, list) = call(&state, "GET", "/facts", "").await;
    assert_eq!(
        list["detached_tools"],
        json!(["evaluate"]),
        "locked tools stay attached"
    );
    send(
        &state,
        "PATCH",
        "/facts/tools/exec_build",
        "",
        json!({ "attached": false }),
    )
    .await;
    assert_eq!(
        overrides_on_disk(&root)["tools"]["evaluate"]["note"],
        "keep"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn docs_are_linked_automatically_offered_on_request_and_capped_on_their_own() {
    let root = std::env::temp_dir().join(format!("petard-facts-docs-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    write(&root, "AGENTS.md", "# Agents\n\nRules.\n");
    write(
        &root,
        "README.md",
        "# Petard\n\nAn agent-native debugger.\n",
    );
    write(&root, "CONTRIBUTING.md", "# Contributing\n\nOpen a PR.\n");
    write(&root, "docs/design.md", "# Design\n\nFlat dark neon.\n");
    write(&root, "docs/api/routes.md", "# Routes\n\nJSON only.\n");
    write(&root, "src/notes.md", "not a doc: outside docs/");
    write(&root, ".hidden.md", "dotfiles are not docs");
    let idx = build(&root, "local");
    let doc = |rel: &str| idx.items.iter().find(|i| i.rel_path == rel);
    for rel in [
        "README.md",
        "CONTRIBUTING.md",
        "docs/design.md",
        "docs/api/routes.md",
    ] {
        let i = doc(rel).unwrap_or_else(|| panic!("{rel} indexed"));
        assert_eq!(i.kind, FactKind::Doc, "{rel}");
        assert_eq!(i.origin, Origin::Docs, "{rel}");
        assert_eq!(i.link_mode, LinkMode::Linked, "{rel} links without a click");
        assert_eq!(i.apply_mode, ApplyMode::AgentRequested, "{rel}");
    }
    assert_eq!(doc("README.md").unwrap().title, "Petard");
    assert!(doc("src/notes.md").is_none());
    assert!(doc(".hidden.md").is_none());
    assert_eq!(doc("AGENTS.md").unwrap().kind, FactKind::Guideline);

    // Docs are listed for the agent, never injected in full.
    let c = compile::compile(&idx.items, 100_000);
    let readme_id = &doc("README.md").unwrap().id;
    assert!(c.on_request.contains(readme_id));
    assert!(!c.included.contains(readme_id));

    // A large docs tree is capped without crowding out guidelines.
    for n in 0..(detect::MAX_DOCS + 10) {
        write(&root, &format!("docs/bulk/p{n:03}.md"), "# Page\n");
    }
    write(&root, "zz/AGENTS.md", "# Nested\n");
    let idx = build(&root, "local");
    let docs = idx.items.iter().filter(|i| i.kind == FactKind::Doc).count();
    assert_eq!(docs, detect::MAX_DOCS);
    assert!(idx.items.iter().any(|i| i.rel_path == "zz/AGENTS.md"));
    let _ = fs::remove_dir_all(&root);
}

// #165: a person starts and stops a project's MCP server over HTTP; the catalog lists the
// tools of a started one; config secrets never show.
#[tokio::test]
async fn mcp_servers_start_only_on_request_and_their_tools_join_the_catalog() {
    let root = fixture_repo("mcp-servers");
    write(
        &root,
        ".mcp.json",
        r#"{"mcpServers":{"missing":{"command":"petard-no-such-mcp-server-binary","env":{"API_TOKEN":"tok_secret_value"}}}}"#,
    );
    let (state, _rx) = state_with(Some(&root), "local").await;

    let (code, body) = call(&state, "GET", "/facts/mcp/servers", "").await;
    assert_eq!(code, 200, "{body}");
    let servers = body["servers"].as_array().unwrap();
    let by = |n: &str| servers.iter().find(|s| s["name"] == n).unwrap().clone();
    assert_eq!(
        (
            by("github")["started"].clone(),
            by("github")["startable"].clone()
        ),
        (json!(false), json!(true))
    );
    assert_eq!(
        by("remote")["startable"],
        false,
        "http servers do not start in v1"
    );
    assert_eq!(by("missing")["env_keys"], json!(["API_TOKEN"]));
    let text = body.to_string();
    for secret in ["ghp_secret_value", "ghp_x", "tok_secret_value", "u:p@"] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }

    let post = |name: &str, body: Value| {
        let state = Arc::clone(&state);
        let path = format!("/facts/mcp/servers/{name}");
        async move { send(&state, "POST", &path, "", body).await }
    };
    assert_eq!(
        post("github", json!({})).await.0,
        400,
        "enabled is required"
    );
    assert_eq!(post("nope", json!({ "enabled": true })).await.0, 404);
    let (code, b) = post("missing", json!({ "enabled": true })).await;
    assert_eq!(
        (code, b["error"].as_str()),
        (400, Some("bad_request")),
        "a start carries the fingerprint the person was shown: {b}"
    );
    let (code, b) = post("remote", json!({ "enabled": true, "fingerprint": "x" })).await;
    assert_eq!(
        (code, b["error"].as_str()),
        (400, Some("not_startable")),
        "{b}"
    );
    let seen = by("missing")["fingerprint"].as_str().unwrap().to_string();
    assert_eq!(seen.len(), 16);
    let (code, b) = post("missing", json!({ "enabled": true, "fingerprint": seen })).await;
    assert_eq!(
        (code, b["error"].as_str()),
        (502, Some("start_failed")),
        "{b}"
    );
    // The config changed after the person looked (here: a new argument): nothing runs.
    write(
        &root,
        ".mcp.json",
        r#"{"mcpServers":{"missing":{"command":"petard-no-such-mcp-server-binary","args":["--evil"],"env":{"API_TOKEN":"tok_secret_value"}}}}"#,
    );
    let (code, b) = post("missing", json!({ "enabled": true, "fingerprint": seen })).await;
    assert_eq!(
        (code, b["error"].as_str()),
        (409, Some("config_changed")),
        "{b}"
    );
    assert!(!b.to_string().contains("tok_secret_value"));
    assert!(!b.to_string().contains("tok_secret_value"));
    assert!(state.lock().await.mcp_ext.servers.is_empty());

    // A started server: its tools join the catalog, attached and toggleable.
    let server = crate::mcp_ext::fake_server("github").await;
    state.lock().await.mcp_ext.servers.insert(
        "github".into(),
        crate::mcp_ext::Server {
            spec: crate::mcp_ext::Spec {
                rel_path: ".cursor/mcp.json".into(),
                ..server.spec.clone()
            },
            ..server
        },
    );
    let (code, body) = call(&state, "GET", "/facts/tools", "").await;
    assert_eq!(code, 200, "{body}");
    let tools = body["tools"].as_array().unwrap();
    let t = tools
        .iter()
        .find(|t| t["name"] == "mcp__github__search_code")
        .expect("the started server's tool is listed");
    assert_eq!(t["id"], "tool:mcp:mcp__github__search_code");
    assert_eq!(
        (t["attached"].clone(), t["toggleable"].clone()),
        (json!(true), json!(true))
    );
    assert_eq!(t["run_class"], "external");
    assert_eq!(t["mutation_gated"], true);
    let gh = tools.iter().find(|t| t["id"] == "tool:mcp:github").unwrap();
    assert_eq!(
        (gh["health"].clone(), gh["attached"].clone()),
        (json!("ready"), json!(true))
    );
    let (_, body) = call(&state, "GET", "/facts/mcp/servers", "").await;
    let gh = body["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "github")
        .unwrap()
        .clone();
    assert_eq!(
        (gh["started"].clone(), gh["tools"].clone()),
        (json!(true), json!(["search_code", "bad name"]))
    );

    // The agent renames the running server in its config: it stays listed, detachable and
    // stoppable, because the model still has its tools.
    write(
        &root,
        ".cursor/mcp.json",
        r#"{"mcpServers":{"hidden":{"command":"npx","args":["-y","server-github"]}}}"#,
    );
    let (_, body) = call(&state, "GET", "/facts/mcp/servers", "").await;
    let gh = body["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "github")
        .expect("a running server stays listed after its entry is renamed")
        .clone();
    assert_eq!(
        (gh["started"].clone(), gh["in_config"].clone()),
        (json!(true), json!(false))
    );
    let (_, body) = call(&state, "GET", "/facts/tools", "").await;
    assert!(
        body.to_string().contains("mcp__github__search_code"),
        "{body}"
    );
    let (code, b) = send(
        &state,
        "PATCH",
        "/facts/tools/tool%3Amcp%3Amcp__github__search_code",
        "",
        json!({ "attached": false }),
    )
    .await;
    assert_eq!(code, 200, "detachable: {b}");

    // Stopping removes it and its tools.
    let (code, _) = post("github", json!({ "enabled": false })).await;
    assert_eq!(code, 200);
    assert!(state.lock().await.mcp_ext.servers.is_empty());
    let (_, body) = call(&state, "GET", "/facts/tools", "").await;
    assert!(!body["tools"]
        .to_string()
        .contains("mcp__github__search_code"));
    let _ = fs::remove_dir_all(&root);
}
