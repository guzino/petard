// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Binary identity on IR Module nodes and review evidence (#453).

use super::*;
use crate::ir::{EdgeKind, IrGraph, NodeKind};
use crate::review::{ProposeArgs, ViewQuery};

const IDENT_SRC: &str = r#"#include <stdio.h>
int g_counter = 1;
int main(void) {
    g_counter += VARIANT;
    printf("%d\n", g_counter);
    return 0;
}
"#;

fn gcc(dir: &Path, out: &str, extra: &[&str]) {
    let status = std::process::Command::new("gcc")
        .args(["-O0", "-g", "-o", out, "ident.c"])
        .args(extra)
        .current_dir(dir)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success(), "fixture build failed");
}

fn run(cmd: &str, args: &[&str]) -> String {
    let out = std::process::Command::new(cmd)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("{cmd}: {e}"));
    assert!(out.status.success(), "{cmd} {args:?} failed");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The build-id `readelf -n` prints, if any.
fn readelf_build_id(path: &str) -> Option<String> {
    run("readelf", &["-n", path])
        .lines()
        .find_map(|l| l.trim().strip_prefix("Build ID:"))
        .map(|id| id.trim().to_string())
}

fn sha256sum(path: &str) -> String {
    run("sha256sum", &[path])
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

/// The main Module node of `path`: its id and props.
async fn main_module(state: &Arc<Mutex<AppState>>, path: &str) -> (String, Value) {
    let app = state.lock().await;
    // The main Module of `path` synced last.
    let node = app
        .session
        .ir
        .nodes
        .values()
        .filter(|n| {
            n.kind == NodeKind::Module
                && n.props.get("main") == Some(&json!(true))
                && n.props.get("path") == Some(&json!(path))
        })
        .max_by_key(|n| n.provenance.updated_at_unix_ms)
        .unwrap_or_else(|| panic!("no main Module for {path}"));
    (node.id.clone(), json!(node.props))
}

fn view(app: &mut AppState, rev: Option<u32>) -> Value {
    let AppState {
        session, review, ..
    } = app;
    let q = ViewQuery {
        rev,
        ..ViewQuery::default()
    };
    serde_json::to_value(review.view(&session.ir, Vec::new(), q).expect("view")).unwrap()
}

/// A gcc fixture's Module node carries the build-id `readelf -n` prints, the sha256
/// `sha256sum` prints and a `GNU C ... -g` producer; libc has its own Module node; a
/// `write_memory` patch links to the module holding its address; `record_test` is stamped
/// with the binary. Rebuilt from changed source and launched again, the launch notes the
/// change, the earlier test is `binary_stale` and the frozen revision shows its binary
/// changed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_identity_on_modules_and_stale_evidence_after_rebuild() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("binary-identity");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("notes.txt"), "v1\n").unwrap();
    // Built outside the project: rebuilding does not move the project's tree.
    let build = base.join("build");
    std::fs::create_dir_all(&build).unwrap();
    std::fs::write(build.join("ident.c"), IDENT_SRC).unwrap();
    gcc(&build, "ident", &["-DVARIANT=1"]);
    let bin = std::fs::canonicalize(build.join("ident"))
        .unwrap()
        .display()
        .to_string();
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    {
        let mut app = state.lock().await;
        let AppState {
            session, review, ..
        } = &mut *app;
        review
            .register_session("p1", &root, None, &session.ir)
            .expect("review session");
    }

    let launched = tool(
        &state,
        "launch",
        json!({ "binary": bin, "stop_at_exit": "never" }),
    )
    .await;
    assert!(launched.get("binary_changed").is_none(), "{launched}");
    let pid = launched["pid"].as_i64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "main" })).await;
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");

    let build_a = readelf_build_id(&bin).expect("gcc links with a build-id");
    let (main_id, m) = main_module(&state, &bin).await;
    assert_eq!(main_id, format!("module:{build_a}"));
    assert_eq!(m["build_id"], build_a.as_str(), "{m}");
    assert_eq!(m["sha256"], sha256sum(&bin).as_str(), "{m}");
    assert_eq!(m["size"], std::fs::metadata(&bin).unwrap().len());
    assert_eq!(m["debug_source"], "inline");
    let producer = m["producers"][0].as_str().unwrap_or_default();
    assert!(
        producer.starts_with("GNU C") && producer.contains(" -g"),
        "{m}"
    );

    // libc has its own Module node, with the build-id readelf prints for it.
    {
        let app = state.lock().await;
        let process = IrGraph::stable_id(NodeKind::Process, &pid.to_string());
        let libc = app
            .session
            .ir
            .nodes
            .values()
            .find(|n| {
                n.kind == NodeKind::Module
                    && n.props["path"]
                        .as_str()
                        .unwrap_or_default()
                        .contains("/libc.so")
            })
            .expect("a libc Module node");
        let libc_path = libc.props["path"].as_str().unwrap();
        assert_eq!(
            libc.props["build_id"].as_str(),
            readelf_build_id(libc_path).as_deref(),
            "{libc:?}"
        );
        assert!(!libc.props.contains_key("main"));
        assert!(app.session.ir.edges.contains_key(&IrGraph::edge_id(
            EdgeKind::Contains,
            &process,
            &libc.id
        )));
    }
    let info = tool(&state, "runtime_info", json!({})).await;
    assert_eq!(info["modules"][0]["path"], bin.as_str(), "{info}");
    assert_eq!(info["modules"][0]["main"], true);
    assert_eq!(info["modules"][0]["build_id"], build_a.as_str());
    assert!(info["modules"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| text(&m["path"]).contains("/libc.so") && m["build_id"].is_string()));

    // A patch links to the module that holds its address.
    tool(
        &state,
        "write_memory",
        json!({ "addr": "g_counter", "data": "05000000" }),
    )
    .await;
    {
        let app = state.lock().await;
        let ir = &app.session.ir;
        let patch = ir
            .nodes
            .values()
            .find(|n| n.kind == NodeKind::Patch)
            .expect("a Patch node");
        assert!(
            ir.edges
                .contains_key(&IrGraph::edge_id(EdgeKind::MapsTo, &patch.id, &main_id)),
            "patch {} not linked to {main_id}",
            patch.id
        );
    }

    // The change under review, then the test that backs it.
    std::fs::write(root.join("notes.txt"), "v2\n").unwrap();
    state.lock().await.review.mark_dirty();
    let recorded = tool(
        &state,
        "record_test",
        json!({ "key": "ident-run", "name": "ident runs", "result": "pass" }),
    )
    .await;
    assert_eq!(
        recorded["binary"]["build_id"],
        build_a.as_str(),
        "{recorded}"
    );
    assert_eq!(recorded["binary"]["path"], bin.as_str());
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");

    // Freeze a revision on that evidence.
    {
        let mut app = state.lock().await;
        let AppState {
            session, review, ..
        } = &mut *app;
        let args = ProposeArgs {
            summary: Some("notes v2".into()),
            evidence_node_ids: vec![text(&recorded["node_id"]).to_string()],
            ..ProposeArgs::default()
        };
        review.propose(&session.ir, &[], &args).expect("propose");
        let v = view(&mut app, Some(1));
        assert_eq!(v["binaries"][0]["build_id"], build_a.as_str(), "{v}");
        assert!(v.get("binary_changed").is_none(), "{v}");
        assert!(v["tests"][0].get("binary_stale").is_none(), "{v}");
    }

    // Rebuild from changed source and launch again.
    std::fs::write(
        build.join("ident.c"),
        IDENT_SRC.replace("g_counter += VARIANT;", "g_counter += VARIANT * 2;"),
    )
    .unwrap();
    gcc(&build, "ident", &["-DVARIANT=1"]);
    let build_b = readelf_build_id(&bin).unwrap();
    assert_ne!(build_a, build_b);
    // A fresh breakpoint table: the specs kept by the run before (#438) are not this test's.
    let relaunched = tool(
        &state,
        "launch",
        json!({ "binary": bin, "stop_at_exit": "never", "breakpoints": "none" }),
    )
    .await;
    let change = &relaunched["binary_changed"];
    assert_eq!(change["old"]["build_id"], build_a.as_str(), "{relaunched}");
    assert_eq!(change["new"]["build_id"], build_b.as_str());
    assert_eq!(change["new"]["sha256"], sha256sum(&bin).as_str());
    assert_eq!(change["stale_evidence"], 1);
    assert!(
        text(&relaunched["note"]).starts_with("binary changed since 1 recorded test or trace"),
        "{relaunched}"
    );
    let (main_b, _) = main_module(&state, &bin).await;
    assert_eq!(main_b, format!("module:{build_b}"));
    {
        let mut app = state.lock().await;
        // Both builds keep their own node.
        assert!(app.session.ir.nodes.contains_key(&main_id));
        let live = view(&mut app, None);
        let test = &live["tests"][0];
        assert_eq!(test["binary"]["build_id"], build_a.as_str(), "{live}");
        assert_eq!(test["binary_stale"], true, "{live}");
        assert_eq!(test["stale"], false, "tree unchanged: {live}");
        assert_eq!(live["provenance"]["verification"], "stale", "{live}");
        assert_eq!(
            live["provenance"]["verification_basis"],
            "stale (rebuilt): 1 test ran on an older build of the binary; re-run on the \
             current build"
        );
        let frozen = view(&mut app, Some(1));
        assert_eq!(frozen["binary_changed"], true, "{frozen}");
        let b = &frozen["binaries"][0];
        assert_eq!(b["build_id"], build_a.as_str());
        assert_eq!(b["current"]["build_id"], build_b.as_str());
        assert_eq!(b["changed"], true);
    }
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");
}

/// A binary linked without a build-id is keyed by its sha256 and says why; a stripped one
/// keeps its build-id and says it has no DWARF. Neither fails the launch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_identity_degrades_without_build_id_or_dwarf() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("binary-identity-bare");
    let workspace = base.join("workspace");
    std::fs::create_dir_all(workspace.join("projects")).unwrap();
    let build = base.join("build");
    std::fs::create_dir_all(&build).unwrap();
    std::fs::write(build.join("ident.c"), IDENT_SRC).unwrap();
    gcc(&build, "no-id", &["-DVARIANT=1", "-Wl,--build-id=none"]);
    gcc(&build, "stripped", &["-DVARIANT=1"]);
    run("strip", &[build.join("stripped").to_str().unwrap()]);
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));

    let no_id = std::fs::canonicalize(build.join("no-id"))
        .unwrap()
        .display()
        .to_string();
    assert_eq!(readelf_build_id(&no_id), None);
    tool(
        &state,
        "launch",
        json!({ "binary": no_id, "stop_at_exit": "never" }),
    )
    .await;
    let sha = sha256sum(&no_id);
    let (id, m) = main_module(&state, &no_id).await;
    assert_eq!(id, format!("module:sha256:{sha}"));
    assert!(m.get("build_id").is_none(), "{m}");
    assert_eq!(m["sha256"], sha.as_str());
    assert!(m["producers"][0]
        .as_str()
        .unwrap_or_default()
        .starts_with("GNU C"));
    let notes = m["identity_notes"].to_string();
    assert!(notes.contains("no build-id note"), "{m}");
    let recorded = tool(
        &state,
        "record_test",
        json!({ "key": "bare", "name": "bare", "result": "pass" }),
    )
    .await;
    assert!(recorded["binary"].get("build_id").is_none(), "{recorded}");
    assert_eq!(recorded["binary"]["sha256"], sha.as_str());
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");

    let stripped = std::fs::canonicalize(build.join("stripped"))
        .unwrap()
        .display()
        .to_string();
    tool(
        &state,
        "launch",
        json!({ "binary": stripped, "stop_at_exit": "never" }),
    )
    .await;
    let (_, m) = main_module(&state, &stripped).await;
    assert_eq!(
        m["build_id"].as_str(),
        readelf_build_id(&stripped).as_deref(),
        "{m}"
    );
    assert_eq!(m["sha256"], sha256sum(&stripped).as_str());
    assert_eq!(m["producers"], json!([]));
    assert_eq!(m["debug_source"], "none");
    assert!(m["identity_notes"].to_string().contains("no DWARF"), "{m}");
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");
}

/// Project `p1` at `root` over a fresh state, with `notes.txt` changed so there is
/// something to propose.
async fn project_state(base: &Path) -> (Arc<Mutex<AppState>>, std::path::PathBuf) {
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("notes.txt"), "v1\n").unwrap();
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    {
        let mut app = state.lock().await;
        let AppState {
            session, review, ..
        } = &mut *app;
        review
            .register_session("p1", &root, None, &session.ir)
            .expect("review session");
    }
    std::fs::write(root.join("notes.txt"), "v2\n").unwrap();
    state.lock().await.review.mark_dirty();
    (state, root)
}

/// `project` on `evidence`: `Ok(revision)` or the refusal's `reason`.
async fn propose(state: &Arc<Mutex<AppState>>, evidence: &[&str]) -> Result<u64, String> {
    let mut app = state.lock().await;
    let AppState {
        session, review, ..
    } = &mut *app;
    let args = ProposeArgs {
        summary: Some("notes v2".into()),
        evidence_node_ids: evidence.iter().map(|s| s.to_string()).collect(),
        ..ProposeArgs::default()
    };
    match review.propose(&session.ir, &[], &args) {
        Ok(v) => Ok(v["revision"].as_u64().unwrap_or(0)),
        Err(e) => Err(text(&e.body["reason"]).to_string()),
    }
}

async fn badge(state: &Arc<Mutex<AppState>>) -> (String, String) {
    let mut app = state.lock().await;
    let v = view(&mut app, None);
    (
        text(&v["provenance"]["verification"]).to_string(),
        text(&v["provenance"]["verification_basis"]).to_string(),
    )
}

/// The tree never changes. A failing test blocks `project`; rebuilding the same source
/// with `-O1` (a new build-id), relaunching and making live proof do not clear it, and
/// the badge stays `failing`. Re-run on the new build under the same name, failing, it
/// still blocks; recorded passing on the new build, it unblocks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_never_clears_a_failing_test() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("binary-identity-gate");
    let (state, _root) = project_state(&base).await;
    let build = base.join("build");
    std::fs::create_dir_all(&build).unwrap();
    std::fs::write(build.join("ident.c"), IDENT_SRC).unwrap();
    gcc(&build, "ident", &["-DVARIANT=1"]);
    let bin = std::fs::canonicalize(build.join("ident"))
        .unwrap()
        .display()
        .to_string();

    tool(
        &state,
        "launch",
        json!({ "binary": bin, "stop_at_exit": "never" }),
    )
    .await;
    let failed = tool(
        &state,
        "record_test",
        json!({ "key": "regression", "name": "regression", "result": "fail" }),
    )
    .await;
    let failed_id = text(&failed["node_id"]).to_string();
    assert_eq!(
        propose(&state, &[&failed_id]).await,
        Err("failing_tests".into())
    );
    assert_eq!(badge(&state).await.0, "failing");
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");

    // Same source, -O1: another build-id. The tree is unchanged.
    let build_a = readelf_build_id(&bin).unwrap();
    gcc(&build, "ident", &["-DVARIANT=1", "-O1"]);
    assert_ne!(readelf_build_id(&bin).unwrap(), build_a);
    // A fresh breakpoint table: the specs kept by the run before (#438) are not this test's.
    let relaunched = tool(
        &state,
        "launch",
        json!({ "binary": bin, "stop_at_exit": "never", "breakpoints": "none" }),
    )
    .await;
    assert_eq!(relaunched["binary_changed"]["stale_evidence"], 1);
    assert_eq!(
        propose(&state, &[&failed_id]).await,
        Err("failing_tests".into()),
        "a rebuild alone"
    );
    assert_eq!(badge(&state).await.0, "failing");
    tool(&state, "set_breakpoint", json!({ "addr": "main" })).await;
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    tool(
        &state,
        "write_memory",
        json!({ "addr": "g_counter", "data": "05000000" }),
    )
    .await;
    let (b, basis) = badge(&state).await;
    assert_eq!(b, "failing", "live proof on a rebuild: {basis}");
    assert_eq!(
        propose(&state, &[&failed_id]).await,
        Err("failing_tests".into()),
        "a rebuild and live proof"
    );

    // Re-run on the new build under the same name: failing, it still blocks.
    let rerun = tool(
        &state,
        "record_test",
        json!({ "key": "regression-again", "name": "regression", "result": "fail" }),
    )
    .await;
    assert_eq!(
        propose(&state, &[&failed_id]).await,
        Err("failing_tests".into())
    );
    assert_eq!(badge(&state).await.0, "failing");
    // Recorded passing on the new build: the old failure is superseded.
    let passed = tool(
        &state,
        "record_test",
        json!({ "key": "regression-again", "name": "regression", "result": "pass" }),
    )
    .await;
    assert_eq!(passed["node_id"], rerun["node_id"]);
    let (b, basis) = badge(&state).await;
    assert_eq!(b, "verified", "{basis}");
    assert!(propose(&state, &[text(&passed["node_id"])]).await.is_ok());
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");
}

/// A binary that passed a test on build A and is then rebuilt is `stale (rebuilt)`, live
/// proof or not, until the test is re-run on the current build.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pass_on_an_older_build_never_counts_toward_verified() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("binary-identity-stale-pass");
    let (state, _root) = project_state(&base).await;
    let build = base.join("build");
    std::fs::create_dir_all(&build).unwrap();
    std::fs::write(build.join("ident.c"), IDENT_SRC).unwrap();
    gcc(&build, "ident", &["-DVARIANT=1"]);
    let bin = std::fs::canonicalize(build.join("ident"))
        .unwrap()
        .display()
        .to_string();
    tool(
        &state,
        "launch",
        json!({ "binary": bin, "stop_at_exit": "never" }),
    )
    .await;
    tool(
        &state,
        "record_test",
        json!({ "key": "smoke", "name": "smoke", "result": "pass" }),
    )
    .await;
    assert_eq!(badge(&state).await.0, "verified");
    tool(&state, "continue", json!({})).await;
    gcc(&build, "ident", &["-DVARIANT=1", "-O1"]);
    tool(
        &state,
        "launch",
        json!({ "binary": bin, "stop_at_exit": "never" }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "main" })).await;
    tool(&state, "continue", json!({})).await;
    tool(
        &state,
        "write_memory",
        json!({ "addr": "g_counter", "data": "05000000" }),
    )
    .await;
    let (b, basis) = badge(&state).await;
    assert_eq!(b, "stale", "{basis}");
    assert!(basis.starts_with("stale (rebuilt)"), "{basis}");
    tool(
        &state,
        "record_test",
        json!({ "key": "smoke-2", "name": "smoke", "result": "pass" }),
    )
    .await;
    assert_eq!(badge(&state).await.0, "verified");
    tool(&state, "continue", json!({})).await;
}

/// Runs `argv[1]` through `fexecve` after unlinking it.
const FEXECVE_SRC: &str = r#"#define _GNU_SOURCE
#include <fcntl.h>
#include <unistd.h>
extern char **environ;
int main(int argc, char **argv) {
    if (argc < 2) return 2;
    int fd = open(argv[1], O_RDONLY);
    if (fd < 0) return 3;
    unlink(argv[1]);
    char *args[] = {argv[1], 0};
    fexecve(fd, args, environ);
    return 4;
}
"#;

/// Stops itself with SIGUSR1 (handled), then exits.
const PAYLOAD_SRC: &str = r#"#include <signal.h>
static void on_usr1(int sig) { (void)sig; }
int main(void) {
    signal(SIGUSR1, on_usr1);
    raise(SIGUSR1);
    return 0;
}
"#;

/// The main row `runtime_info` lists, and the binary `record_test` stamps now.
async fn main_now(state: &Arc<Mutex<AppState>>, key: &str) -> (Value, Value) {
    let info = tool(state, "runtime_info", json!({})).await;
    let main = info["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["main"] == true)
        .cloned()
        .unwrap_or_else(|| panic!("no main module: {info}"));
    let rec = tool(
        state,
        "record_test",
        json!({ "key": key, "name": key, "result": "pass" }),
    )
    .await;
    (main, rec["binary"].clone())
}

/// The main binary is identified through `/proc/<pid>/exe` whatever happened to its
/// path: an unlinked copy run with `fexecve`, a binary deleted while it runs, and one
/// rebuilt in place while it runs. Each time `main` is present with the running build's
/// identity, and evidence is stamped with it, never the wrapper's or the new file's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_or_replaced_main_binary_keeps_its_identity() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("binary-identity-deleted");
    let (state, _root) = project_state(&base).await;
    let build = base.join("build");
    std::fs::create_dir_all(&build).unwrap();
    std::fs::write(build.join("ident.c"), IDENT_SRC).unwrap();
    std::fs::write(build.join("fx.c"), FEXECVE_SRC).unwrap();
    std::fs::write(build.join("payload.c"), PAYLOAD_SRC).unwrap();
    gcc(&build, "ident", &["-DVARIANT=1"]);
    for (out, src) in [("fx", "fx.c"), ("payload", "payload.c")] {
        let status = std::process::Command::new("gcc")
            .args(["-O0", "-g", "-o", out, src])
            .current_dir(&build)
            .status()
            .unwrap();
        assert!(status.success());
    }
    let canon = |name: &str| {
        std::fs::canonicalize(build.join(name))
            .unwrap()
            .display()
            .to_string()
    };
    let ident = canon("ident");
    let wrapper = canon("fx");
    let build_ident = readelf_build_id(&ident).unwrap();
    let build_wrapper = readelf_build_id(&wrapper).unwrap();

    // fexecve of an unlinked copy: it stops itself with SIGUSR1 in the new image.
    let payload = canon("payload");
    let build_payload = readelf_build_id(&payload).unwrap();
    std::fs::copy(&payload, build.join("copy")).unwrap();
    let copy = canon("copy");
    tool(
        &state,
        "launch",
        json!({ "binary": wrapper, "args": [copy], "stop_at_exit": "never" }),
    )
    .await;
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(
        stop["stop_reason"]["signal"], "SIGUSR1",
        "after exec: {stop}"
    );
    assert!(!build.join("copy").exists(), "the copy was unlinked");
    let (main, stamp) = main_now(&state, "fexecve").await;
    assert_eq!(main["path"], copy.as_str(), "{main}");
    assert_eq!(main["build_id"], build_payload.as_str(), "{main}");
    assert_eq!(stamp["build_id"], build_payload.as_str(), "{stamp}");
    assert_ne!(stamp["build_id"], build_wrapper.as_str());
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");

    // Deleted while running, then rebuilt in place while running.
    std::fs::copy(&ident, build.join("running")).unwrap();
    let running = canon("running");
    let sha_running = sha256sum(&running);
    tool(
        &state,
        "launch",
        json!({ "binary": running, "stop_at_exit": "never" }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "main" })).await;
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    std::fs::remove_file(&running).unwrap();
    let (main, stamp) = main_now(&state, "deleted").await;
    assert_eq!(main["path"], running.as_str(), "{main}");
    assert_eq!(main["build_id"], build_ident.as_str(), "{main}");
    assert_eq!(main["sha256"], sha_running.as_str(), "{main}");
    assert_eq!(stamp["build_id"], build_ident.as_str(), "{stamp}");
    gcc(&build, "running", &["-DVARIANT=7"]);
    let on_disk = readelf_build_id(&running).unwrap();
    assert_ne!(on_disk, build_ident);
    let (main, stamp) = main_now(&state, "rebuilt").await;
    assert_eq!(main["build_id"], build_ident.as_str(), "{main}");
    assert_eq!(stamp["build_id"], build_ident.as_str(), "{stamp}");
    assert_eq!(stamp["sha256"], sha_running.as_str(), "{stamp}");
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");
}
