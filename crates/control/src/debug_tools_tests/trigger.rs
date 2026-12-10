// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `continue {trigger}` (#655): a command started once the target runs again, its
//! output and exit, its timeout, and no process left behind.

use super::*;

/// A server blocked in `accept`; `handle_request` runs once a request was read.
/// `server <port>` serves; `server <port> exit` exits at once.
const SERVER_FIXTURE: &str = r#"
#include <arpa/inet.h>
#include <netinet/in.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

volatile int handled;

__attribute__((noinline)) void handle_request(int fd, const char *buf, long n) {
    handled += (int)n + buf[0];
    write(fd, "pong\n", 5);
}

int main(int argc, char **argv) {
    if (argc > 2 && strcmp(argv[2], "exit") == 0)
        return 0;
    int s = socket(AF_INET, SOCK_STREAM, 0);
    int one = 1;
    setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_in a;
    memset(&a, 0, sizeof a);
    a.sin_family = AF_INET;
    a.sin_port = htons(atoi(argv[1]));
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    if (bind(s, (struct sockaddr *)&a, sizeof a) || listen(s, 8))
        return 2;
    for (;;) {
        int c = accept(s, 0, 0);
        if (c < 0)
            continue;
        char buf[64];
        long n = read(c, buf, sizeof buf);
        if (n > 0)
            handle_request(c, buf, n);
        close(c);
    }
}
"#;

/// Connects, sends a request and prints the reply: `bash client.sh <port>`.
const CLIENT: &str = "echo connecting\n\
exec 3<>/dev/tcp/127.0.0.1/$1\n\
printf 'ping\\n' >&3\n\
echo sent\n\
cat <&3\n\
echo reply-done\n";

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

/// The server built and launched; with `serve`, run to its `accept` (an idle timeout).
async fn server(name: &str, serve: bool) -> (Arc<Mutex<AppState>>, u16, i32) {
    let (state, root) = pthread_state(name, "server", SERVER_FIXTURE).await;
    std::fs::write(root.join("client.sh"), CLIENT).unwrap();
    let port = free_port();
    let mut args = vec![port.to_string()];
    if !serve {
        args.push("exit".into());
    }
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": "server", "args": args }),
    )
    .await;
    let pid = launched["pid"].as_i64().expect("pid") as i32;
    if serve {
        let idle = tool(&state, "continue", json!({ "timeout_ms": 1500 })).await;
        assert_eq!(idle["stop_reason"]["kind"], "timeout", "{idle}");
        assert_eq!(idle["stop_reason"]["idle"], true, "in accept: {idle}");
    }
    (state, port, pid)
}

/// pids whose process group is `pgid`, zombies included.
fn group_members(pgid: i64) -> Vec<i64> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i64>().ok())
        .filter(|pid| {
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                return false;
            };
            let Some(close) = stat.rfind(')') else {
                return false;
            };
            // After the command name: state, ppid, pgrp.
            stat[close + 1..]
                .split_whitespace()
                .nth(2)
                .and_then(|g| g.parse::<i64>().ok())
                == Some(pgid)
        })
        .collect()
}

/// Nothing of the trigger's process group is left, the reaped shell included.
async fn assert_no_leftovers(trigger: &Value) {
    let pgid = trigger["pgid"].as_i64().expect("pgid");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let left = group_members(pgid);
        let shell = Path::new(&format!("/proc/{pgid}")).exists();
        if left.is_empty() && !shell {
            return;
        }
        assert!(
            std::time::Instant::now() < until,
            "trigger processes left: {left:?} (shell pid {pgid} present: {shell}): {trigger}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// The status file a background trigger's reaper writes when it ends.
async fn ended_status(trigger: &Value) -> Value {
    let path = text(&trigger["status_path"]).to_string();
    assert!(!path.is_empty(), "{trigger}");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Ok(s) = std::fs::read_to_string(&path) {
            if let Ok(v) = serde_json::from_str::<Value>(&s) {
                return v;
            }
        }
        assert!(std::time::Instant::now() < until, "no status: {trigger}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_trigger_drives_an_idle_server_to_its_breakpoint() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, port, _pid) = server("debug-continue-trigger-bp", true).await;
    tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "handle_request" }),
    )
    .await;

    let (stop, elapsed) = timed(
        &state,
        "continue",
        json!({
            "timeout_ms": 10000,
            "trigger": { "command": format!("bash client.sh {port}"), "timeout_secs": 30 },
        }),
    )
    .await;
    let reason = &stop["stop_reason"];
    assert_eq!(reason["kind"], "breakpoint", "{stop}");
    assert!(
        text(&reason["location"]).starts_with("handle_request"),
        "{stop}"
    );
    assert!(elapsed < 5000, "{elapsed} ms: {stop}");
    // The client waits for the reply the stopped server has not sent: it runs on.
    let trigger = &stop["trigger"];
    assert_eq!(trigger["started"], true, "{stop}");
    assert_eq!(trigger["running"], true, "{stop}");
    assert!(text(&trigger["output"]).contains("connecting"), "{stop}");
    assert!(!text(&trigger["output"]).contains("pong"), "{stop}");
    assert!(text(&trigger["note"]).contains("kill -KILL --"), "{stop}");
    // Resumed, the server replies: the client gets it and exits in the background.
    let next = tool(&state, "continue", json!({ "timeout_ms": 1500 })).await;
    assert_eq!(next["stop_reason"]["kind"], "timeout", "{next}");
    assert!(next.get("trigger").is_none(), "{next}");
    let status = ended_status(trigger).await;
    assert_eq!(status["exit_code"], 0, "{status}");
    assert_eq!(status["timed_out"], false, "{status}");
    let log = std::fs::read_to_string(text(&trigger["log_path"])).unwrap();
    assert!(log.contains("pong\nreply-done"), "{log}");
    assert_no_leftovers(trigger).await;
    tool(&state, "reset", json!({})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_trigger_that_exits_before_the_target_stops() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _port, _pid) = server("debug-continue-trigger-exits", true).await;

    for bad in [
        json!("echo hi"),
        json!({ "command": "" }),
        json!({ "command": "true", "timeout_secs": 0 }),
    ] {
        let err = call_tool("continue", json!({ "trigger": bad }), &state).await;
        assert!(err.is_err(), "{bad} is refused");
    }

    // It exits at once, leaving a background job, which goes with its process group.
    let stop = tool(
        &state,
        "continue",
        json!({
            "timeout_ms": 1500,
            "trigger": { "command": "echo early; echo err >&2; sleep 60 & exit 3" },
        }),
    )
    .await;
    assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");
    let trigger = &stop["trigger"];
    assert_eq!(trigger["started"], true, "{stop}");
    assert_eq!(trigger["running"], false, "{stop}");
    assert_eq!(trigger["exit_code"], 3, "{stop}");
    assert_eq!(trigger["timed_out"], false, "{stop}");
    assert_eq!(trigger["output"], "early\nerr\n", "{stop}");
    assert_eq!(trigger["output_truncated"], false, "{stop}");
    assert_no_leftovers(trigger).await;
    tool(&state, "reset", json!({})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_trigger_timeout_kills_its_process_group() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _port, _pid) = server("debug-continue-trigger-timeout", true).await;

    let (stop, elapsed) = timed(
        &state,
        "continue",
        json!({
            "timeout_ms": 3000,
            "trigger": { "command": "echo start; sleep 60 & sleep 60", "timeout_secs": 1 },
        }),
    )
    .await;
    assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");
    assert!(elapsed < 6000, "{elapsed} ms: {stop}");
    let trigger = &stop["trigger"];
    assert_eq!(trigger["running"], false, "{stop}");
    assert_eq!(trigger["timed_out"], true, "{stop}");
    assert_eq!(trigger["signal"], "SIGKILL", "{stop}");
    assert!(trigger["exit_code"].is_null(), "{stop}");
    assert_eq!(trigger["output"], "start\n", "{stop}");
    let ms = trigger["duration_ms"].as_u64().unwrap();
    assert!((1000..2900).contains(&ms), "{stop}");
    assert_no_leftovers(trigger).await;
    tool(&state, "reset", json!({})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_trigger_keeps_running_when_the_target_exits() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _port, _pid) = server("debug-continue-trigger-target-exits", false).await;

    let (stop, elapsed) = timed(
        &state,
        "continue",
        json!({
            "timeout_ms": 10000,
            "trigger": { "command": "echo begin; sleep 60" },
        }),
    )
    .await;
    assert_eq!(stop["stop_reason"]["kind"], "exiting", "{stop}");
    // The trigger never holds continue back.
    assert!(elapsed < 5000, "{elapsed} ms: {stop}");
    let trigger = &stop["trigger"];
    assert_eq!(trigger["running"], true, "{stop}");
    assert_eq!(trigger["timeout_secs"], 120, "{stop}");
    let pgid = trigger["pgid"].as_i64().unwrap();
    assert!(!group_members(pgid).is_empty(), "{stop}");
    let end = tool(&state, "continue", json!({})).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
    assert!(end.get("trigger").is_none(), "{end}");

    // Stopped early as the description says, from outside (the agent's terminal).
    unsafe { libc::kill(-(pgid as i32), libc::SIGKILL) };
    let status = ended_status(trigger).await;
    assert_eq!(status["signal"], "SIGKILL", "{status}");
    assert_eq!(status["timed_out"], false, "{status}");
    let log = std::fs::read_to_string(text(&trigger["log_path"])).unwrap();
    assert_eq!(log, "begin\n");
    assert_no_leftovers(trigger).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_trigger_output_is_capped_with_a_marker() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _port, _pid) = server("debug-continue-trigger-output", true).await;

    let stop = tool(
        &state,
        "continue",
        json!({ "timeout_ms": 2000, "trigger": { "command": "seq 1 40000" } }),
    )
    .await;
    assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");
    let trigger = &stop["trigger"];
    assert_eq!(trigger["exit_code"], 0, "{stop}");
    assert_eq!(trigger["output_truncated"], true, "{stop}");
    let whole: String = (1..=40000).map(|n| format!("{n}\n")).collect();
    assert_eq!(trigger["output_bytes"].as_u64(), Some(whole.len() as u64));
    let out = text(&trigger["output"]);
    assert!(out.starts_with("1\n2\n3\n"), "{}", &out[..40]);
    assert!(
        out.ends_with("39999\n40000\n"),
        "{}",
        &out[out.len() - 40..]
    );
    let marker = format!(
        "[... {} bytes truncated: the whole output is in log_path ...]",
        whole.len() - crate::trigger::MAX_OUTPUT_BYTES
    );
    assert!(out.contains(&marker), "no marker");
    assert!(out.len() <= crate::trigger::MAX_OUTPUT_BYTES + marker.len() + 2);
    assert_eq!(
        std::fs::read_to_string(text(&trigger["log_path"])).unwrap(),
        whole
    );
    assert_no_leftovers(trigger).await;
    tool(&state, "reset", json!({})).await;
}

/// A `continue {trigger}` on an idle server whose trigger is still running when the call
/// returns.
async fn running_trigger(state: &Arc<Mutex<AppState>>) -> Value {
    let stop = tool(
        state,
        "continue",
        json!({ "timeout_ms": 1500, "trigger": { "command": "echo begin; sleep 60 & sleep 60" } }),
    )
    .await;
    assert_eq!(stop["stop_reason"]["kind"], "timeout", "{stop}");
    let trigger = stop["trigger"].clone();
    assert_eq!(trigger["running"], true, "{stop}");
    trigger
}

/// #771: `reset` and `detach` kill the process group of a trigger still running, and
/// say so; the status file records why.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_trigger_is_killed_by_reset_and_detach() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _port, _pid) = server("debug-continue-trigger-reset", true).await;
    let trigger = running_trigger(&state).await;
    let reset = tool(&state, "reset", json!({})).await;
    assert_eq!(reset["triggers_killed"], json!([trigger["id"]]), "{reset}");
    let status = ended_status(&trigger).await;
    assert_eq!(status["signal"], "SIGKILL", "{status}");
    assert_eq!(status["stopped_by"], "reset", "{status}");
    assert_eq!(status["timed_out"], false, "{status}");
    assert_no_leftovers(&trigger).await;

    let (state, _port, pid) = server("debug-continue-trigger-detach", true).await;
    let trigger = running_trigger(&state).await;
    let detach = tool(&state, "detach", json!({})).await;
    // The detached server serves on: it is this test's child, so end and reap it here.
    unsafe {
        libc::kill(pid, libc::SIGKILL);
        libc::waitpid(pid, std::ptr::null_mut(), 0);
    }
    assert_eq!(
        detach["triggers_killed"],
        json!([trigger["id"]]),
        "{detach}"
    );
    let status = ended_status(&trigger).await;
    assert_eq!(status["stopped_by"], "detach", "{status}");
    assert_no_leftovers(&trigger).await;
}

/// #807: a `detach` that fails still kills the target's running triggers, and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_trigger_is_killed_by_a_failed_detach() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _port, pid) = server("debug-continue-trigger-detach-fails", true).await;
    let trigger = running_trigger(&state).await;
    *crate::debug::DETACH_FAILS_FOR_TEST.lock().unwrap() = Some(pid);
    let err = call_tool("detach", json!({}), &state)
        .await
        .expect_err("the forced detach failure");
    let err = format!("{err:#}");
    assert!(
        crate::debug::DETACH_FAILS_FOR_TEST
            .lock()
            .unwrap()
            .is_none(),
        "hook unused: {err}"
    );
    let status = ended_status(&trigger).await;
    assert_eq!(status["stopped_by"], "detach", "{status}");
    assert_no_leftovers(&trigger).await;
    assert!(err.contains(&format!("[{}]", trigger["id"])), "{err}");
    // Still attached: reset ends it.
    tool(&state, "reset", json!({})).await;
}

/// #771: `continue {trigger}` that fails before resuming (the target has exited) says
/// the trigger did not run, as a held stop does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_trigger_on_an_exited_target_reports_it_did_not_start() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _port, _pid) = server("debug-continue-trigger-exited", false).await;
    let exiting = tool(&state, "continue", json!({})).await;
    assert_eq!(exiting["stop_reason"]["kind"], "exiting", "{exiting}");
    let exited = tool(&state, "continue", json!({})).await;
    assert_eq!(exited["stop_reason"]["kind"], "exited", "{exited}");

    let marker = std::env::temp_dir().join(format!("petard-771-{}", std::process::id()));
    let _ = std::fs::remove_file(&marker);
    let err = call_tool(
        "continue",
        json!({ "trigger": { "command": format!("touch {}", marker.display()) } }),
        &state,
    )
    .await
    .expect_err("continue on an exited target fails");
    let err = format!("{err:#}");
    assert!(err.contains(r#""started":false"#), "{err}");
    assert!(err.contains(r#""reason":"continue_failed""#), "{err}");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!marker.exists(), "the trigger ran: {err}");
}
