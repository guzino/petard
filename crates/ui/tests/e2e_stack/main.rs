// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Layer 2 UI scenarios (#983): the real `PetardApp`, headless, against a real Petard stack
//! in a sandbox container the test starts (`stack::Stack`), with the scripted provider
//! standing in for the model. Each scenario starts its own stack and kills it at the end.
//!
//! Ignored by default: they need docker and a stack image. On a Linux host with Docker:
//!
//! ```text
//! PETARD_E2E_STACK_IMAGE=petard-control:<tag> PETARD_E2E_STACK_BIN=<target>/debug \
//!   cargo test -p petard-ui --test e2e_stack -- --ignored --test-threads=1
//! ```
//!
//! See docs/ci.md (Layer 2).

mod stack;
mod ui;

use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use petard_ui::e2e_support::E2eApp;
use serde_json::{json, Value};
use stack::Stack;
use std::time::Duration;

/// The e2e medium window, in points (1440x900 at scale 1).
const SIZE: egui::Vec2 = egui::vec2(1440.0, 900.0);
const UI_WAIT: Duration = Duration::from_secs(60);
const FILE: &str = "scripted_fix.c";
const CONTENT: &str = "int bound(int n) { return n < 8 ? n : 8; }\n";

/// The real app at [`SIZE`], talking to `stack`, its first status poll answered.
fn app_for(stack: &Stack) -> Harness<'static, E2eApp> {
    ui::park_pollers();
    let url = stack.url();
    let mut h = Harness::builder()
        .with_size(SIZE)
        .with_pixels_per_point(1.0)
        .with_step_dt(1.0 / 30.0)
        .build_eframe(move |cc| E2eApp::for_stack(cc, &url));
    ui::step_until(&mut h, UI_WAIT, "the sandbox online", |h| {
        let r = h.state().readiness();
        r != "Connecting to sandbox" && !r.to_lowercase().contains("offline")
    });
    h
}

/// The enabled button whose name contains `text`, clicked.
fn click(h: &mut Harness<'_, E2eApp>, text: &str, what: &str) {
    let wanted = text.to_string();
    ui::step_until(h, UI_WAIT, what, |h| {
        h.query_all_by(|n| ui::name(n).contains(&wanted))
            .any(|n| format!("{:?}", n.role()) == "Button" && !n.is_disabled())
    });
    h.query_all_by(|n| ui::name(n).contains(&wanted))
        .find(|n| format!("{:?}", n.role()) == "Button" && !n.is_disabled())
        .unwrap_or_else(|| panic!("no {text:?} button; tree: {:?}", ui::labels(h)))
        .click();
    ui::settle(h, 6);
}

/// The host's active project, once there is one.
fn active_project(stack: &Stack) -> Option<Value> {
    let st = stack.get("/api/host/status").ok()?;
    st.get("project").filter(|p| p.get("id").is_some()).cloned()
}

/// From the start screen, New Project > Create, as a person would: the app opens the new
/// chat project in its workspace.
fn create_project(stack: &Stack, h: &mut Harness<'_, E2eApp>) -> Value {
    ui::step_until(h, UI_WAIT, "the start screen", |h| {
        h.state().on_entry_screen()
    });
    click(h, "New Project", "New Project enabled");
    // The sheet opens with a default name and toolchain: Create as offered.
    click(h, "Create", "the Create button");
    ui::step_until(h, UI_WAIT, "the new project's workspace", |h| {
        h.state().in_workspace()
    });
    stack.wait(UI_WAIT, "the project on the host", active_project)
}

/// Types `text` into the chat composer and sends it with Enter.
fn send_chat(h: &mut Harness<'_, E2eApp>, text: &str) {
    ui::step_until(h, UI_WAIT, "the chat composer", |h| {
        h.query_all_by(|n| format!("{:?}", n.role()) == "MultilineTextInput")
            .any(|n| !n.is_disabled())
    });
    // The composer is the lowest text box on screen.
    let composer = h
        .query_all_by(|n| format!("{:?}", n.role()) == "MultilineTextInput")
        .filter(|n| !n.is_disabled())
        .max_by(|a, b| {
            let y = |n: &egui_kittest::kittest::Node<'_>| n.raw_bounds().map_or(0.0, |r| r.y1);
            y(a).total_cmp(&y(b))
        })
        .expect("composer");
    composer.focus();
    ui::settle(h, 2);
    h.input_mut()
        .events
        .push(egui::Event::Text(text.to_string()));
    ui::settle(h, 2);
    h.press_key(egui::Key::Enter);
    ui::settle(h, 4);
}

/// The model's recorded inputs for the main agent.
fn primary_rounds(stack: &Stack) -> Vec<Value> {
    let inputs = stack
        .script_get("/test/script/inputs?agent=primary")
        .unwrap_or_else(|e| panic!("inputs: {e}"));
    inputs["rounds"].as_array().cloned().unwrap_or_default()
}

fn turn_over(stack: &Stack) -> Option<Value> {
    let s = stack.get("/api/host/status").ok()?;
    matches!(s["status"].as_str(), Some("idle" | "error")).then_some(s)
}

/// Steps the app while waiting on the stack, so its pollers and UI keep running.
fn wait_stepping<T>(
    stack: &Stack,
    h: &mut Harness<'_, E2eApp>,
    what: &str,
    check: impl Fn(&Stack) -> Option<T>,
) -> T {
    let start = std::time::Instant::now();
    loop {
        h.step();
        if let Some(v) = check(stack) {
            return v;
        }
        assert!(
            start.elapsed() < UI_WAIT,
            "timed out waiting for {what}\n{}",
            stack.logs()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// S1: a new project made from the start screen is created on the stack and opened.
#[test]
#[ignore = "Layer 2: starts a sandbox container; see docs/ci.md"]
fn l2_01_new_project_from_the_start_screen() {
    let _serial = ui::serial();
    let stack = Stack::start();
    let mut h = app_for(&stack);
    let project = create_project(&stack, &mut h);
    assert_eq!(project["kind"], "chat", "{project}");
    let name = project["name"].as_str().unwrap_or_default().to_string();
    assert!(!name.is_empty(), "{project}");
    ui::step_until(&mut h, UI_WAIT, "the project name in the workspace", |h| {
        h.query_all_by(|n| ui::name(n).contains(&name))
            .next()
            .is_some()
    });
}

/// S2: a chat message typed in the composer starts a scripted turn whose tool call runs in
/// the sandbox; the reply shows in the chat, and the model saw the message and the result.
#[test]
#[ignore = "Layer 2: starts a sandbox container; see docs/ci.md"]
fn l2_02_a_scripted_chat_turn_with_a_tool_call() {
    let _serial = ui::serial();
    let stack = Stack::start();
    let mut h = app_for(&stack);
    create_project(&stack, &mut h);
    stack.load_script(json!([
        { "tool_calls": [{ "id": "w1", "name": "workspace_write",
                           "arguments": { "path": FILE, "content": CONTENT } }] },
        { "text": "Wrote scripted_fix.c." },
    ]));
    send_chat(&mut h, "Write the clamp.");
    let end = wait_stepping(&stack, &mut h, "the turn to end", |s| {
        turn_over(s).filter(|_| primary_rounds(s).len() == 2)
    });
    assert_eq!(end["status"], "idle", "{end}");
    ui::step_until(&mut h, UI_WAIT, "the reply in the chat", |h| {
        h.query_all_by(|n| ui::name(n).contains("Wrote scripted_fix.c."))
            .next()
            .is_some()
    });
    let rounds = primary_rounds(&stack);
    assert!(
        rounds[0]["messages"]
            .to_string()
            .contains("Write the clamp."),
        "the typed message reached the model"
    );
    let result = rounds[1]["messages"].to_string();
    assert!(
        result.contains("w1"),
        "the tool result reached the model: {result}"
    );
    let status = stack
        .script_get("/test/script")
        .unwrap_or_else(|e| panic!("status: {e}"));
    assert_eq!(status["pending_steps"], 0, "{status}");
    assert_eq!(status["exhausted"], json!([]), "{status}");
}

/// S3: the agent proposes a revision; it shows in Review, the person approves it there
/// (signed with the app's key), and the approval releases the agent, which ends its turn.
#[test]
#[ignore = "Layer 2: starts a sandbox container; see docs/ci.md"]
fn l2_03_a_proposal_approved_in_review_reaches_the_agent() {
    let _serial = ui::serial();
    let stack = Stack::start();
    let mut h = app_for(&stack);
    let project = create_project(&stack, &mut h);
    stack.load_script(json!([
        { "tool_calls": [{ "id": "w1", "name": "workspace_write",
                           "arguments": { "path": FILE, "content": CONTENT } }] },
        { "tool_calls": [{ "id": "p1", "name": "project", "arguments": {
            "summary": "Clamp the bound in scripted_fix.c",
            "evidence_node_ids": ["e2e-stack-evidence"],
            "resolution": { "cause": "unbounded index", "ground_truth": "clamped to 8" },
        } }] },
        { "wait_for": { "event": "review_decision", "timeout_ms": 120000 },
          "text": "Approved; done." },
    ]));
    send_chat(&mut h, "Clamp the bound and propose it.");
    ui::step_until(&mut h, UI_WAIT, "revision 1 in Review", |h| {
        h.state().review_loaded().is_some_and(|(rev, _)| rev == 1)
    });
    // The turn waits at the barrier for the decision.
    let held = stack.get("/api/host/status").expect("status");
    assert!(
        matches!(held["status"].as_str(), Some("running" | "starting")),
        "{held}"
    );
    // A screen that does not show the whole change set asks to show it first.
    if h.query_all_by(|n| ui::name(n).contains("Show full change set to approve"))
        .next()
        .is_some()
    {
        click(
            &mut h,
            "Show full change set to approve",
            "show the full change set",
        );
    }
    click(&mut h, "Approve rev 1", "Approve rev 1");
    // The approval first, on its own short wait: a refused or unsigned approve fails here,
    // with the review and the screen, not as a turn that never ends.
    let start = std::time::Instant::now();
    loop {
        h.step();
        let view = stack
            .get("/api/review")
            .unwrap_or_else(|e| json!({ "error": e }));
        if view["status"] == "approved" {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "Approve rev 1 did not approve the revision: {view}\nscreen: {:?}",
            ui::labels(&h)
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let end = wait_stepping(&stack, &mut h, "the turn to end", turn_over);
    assert!(
        end["status"] == "idle" && end["last_error"].is_null(),
        "{end}"
    );

    let view = stack.get("/api/review").expect("review");
    assert_eq!(view["status"], "approved", "{view}");
    assert_eq!(view["project_id"], project["id"], "{view}");
    let signed: Vec<&Value> = view["history"]
        .as_array()
        .map(|h| {
            h.iter()
                .filter(|e| e["rev"] == 1)
                .map(|e| &e["signed"])
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(signed, vec![&json!(true)], "{view}");

    // The agent was waiting on the decision: the approval released it, and the script
    // was used up exactly.
    let status = stack
        .script_get("/test/script")
        .unwrap_or_else(|e| panic!("status: {e}"));
    assert_eq!(status["pending_steps"], 0, "{status}");
    assert_eq!(status["exhausted"], json!([]), "{status}");
    assert_eq!(
        status["events"]["review_decision"]["consumed"], 1,
        "{status}"
    );
    let rounds = primary_rounds(&stack);
    assert_eq!(rounds.len(), 3, "{rounds:?}");
    assert!(rounds[0]["messages"]
        .to_string()
        .contains("Clamp the bound and propose it."));
    assert!(
        rounds[2]["messages"].to_string().contains("p1"),
        "the project result reached the model"
    );
}

/// The sweep's owner check: a container is removed only when the test process its label
/// names is gone, by pid and start time, so a reused pid does not keep it.
#[test]
fn a_stack_container_is_swept_only_when_its_test_process_is_gone() {
    let started = |pid: u32| (pid == 4242).then(|| "777".to_string());
    assert!(!stack::owner_gone("4242:777", started));
    // The pid was reused by a process started later.
    assert!(stack::owner_gone("4242:776", started));
    // No such process.
    assert!(stack::owner_gone("4343:777", started));
    // Malformed or empty labels name no live process.
    for label in ["", "4242", "x:777", "4242:", ":777"] {
        assert!(stack::owner_gone(label, started), "{label:?}");
    }
    #[cfg(target_os = "linux")]
    {
        let me = stack::owner();
        assert!(!stack::owner_gone(&me, stack::start_time), "{me}");
    }
}
