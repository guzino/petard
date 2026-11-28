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
        let (code, body) = handle(&state, m, p, "").await;
        assert_eq!(code, 409, "{m} {p}");
        assert_eq!(body["error"], "no_project");
        assert_eq!(body["ok"], false);
    }
    let (code, _) = handle(&state, "DELETE", "/facts", "").await;
    assert_eq!(code, 405);
    let (code, _) = handle(&state, "GET", "/facts/compiled-later", "").await;
    assert_eq!(code, 404);
}

#[tokio::test]
async fn get_rescan_since_epoch_and_item_fetch() {
    let root = fixture_repo("http");
    let (state, mut rx) = state_with(Some(&root), "local").await;

    let (code, body) = handle(&state, "GET", "/facts", "").await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["unchanged"], false);
    let epoch = body["scan_epoch"].as_u64().unwrap();
    assert!(epoch > 0);
    assert!(body["items"].as_array().unwrap().len() >= 8);
    assert!(!body["detected"].as_array().unwrap().is_empty());
    assert_eq!(body["tools"], json!([]));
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

    let (_, same) = handle(&state, "GET", "/facts", &format!("since_epoch={epoch}")).await;
    assert_eq!(
        same,
        json!({ "ok": true, "unchanged": true, "scan_epoch": epoch })
    );
    let (_, stale) = handle(&state, "GET", "/facts", "since_epoch=0").await;
    assert_eq!(stale["unchanged"], false);

    let (code, re) = handle(&state, "POST", "/facts/rescan", "").await;
    assert_eq!(code, 200);
    assert_eq!(re["scan_epoch"], epoch, "no content change keeps the epoch");
    assert!(drain(&mut rx).is_empty());

    let enc = "guideline%3Apetard%3A.petard%2Fguidelines%2Flong.md";
    let (code, item) = handle(&state, "GET", &format!("/facts/items/{enc}"), "").await;
    assert_eq!(code, 200, "{item}");
    assert!(item["item"]["body"].as_str().unwrap().len() > index::LIST_BODY_MAX);
    let (code, det) = handle(
        &state,
        "GET",
        "/facts/items/rule:cursor:.cursor/rules/arch.mdc",
        "",
    )
    .await;
    assert_eq!(code, 200, "unencoded slashes also resolve");
    assert_eq!(det["item"]["link_mode"], "detected");
    let (code, _) = handle(&state, "GET", "/facts/items/rule%3Anope", "").await;
    assert_eq!(code, 404);
    let (code, _) = handle(&state, "GET", "/facts/items/%zz", "").await;
    assert_eq!(code, 400);

    write(
        &root,
        "AGENTS.md",
        "# Agents\n\nEdited on disk, longer now.\n",
    );
    let (_, after) = handle(&state, "GET", "/facts", &format!("since_epoch={epoch}")).await;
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
    let (_, ra) = handle(&state, "GET", "/facts", "").await;
    {
        let mut st = state.lock().await;
        let p = st.project.as_mut().unwrap();
        p.id = "p-other".into();
        p.workspace_path = b.display().to_string();
    }
    let (_, rb) = handle(&state, "GET", "/facts", "").await;
    assert_eq!(rb["project_id"], "p-other");
    assert!(rb["scan_epoch"].as_u64() > ra["scan_epoch"].as_u64());
    let _ = fs::remove_dir_all(&a);
    let _ = fs::remove_dir_all(&b);
}
