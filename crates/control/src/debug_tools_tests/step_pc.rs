// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The stop pc on every stop, and the instruction a `step` lands on (#668).

use super::*;

/// `jumpy(2)`: a taken `jne` at `jumpy+3` to `jumpy+11` (`mov eax,9`). Then a
/// nop-nop-ret blob in an anonymous page, which no symbol covers, called after
/// `page_ready(page)` names its address.
const STEP_PC_FIXTURE: &str = r#"
#include <string.h>
#include <sys/mman.h>

__asm__(
    ".text\n"
    ".globl jumpy\n"
    ".type jumpy,@function\n"
    "jumpy:\n"
    "  cmp $1, %edi\n"         /* +0: 83 ff 01 */
    "  jne 1f\n"               /* +3: 75 06 */
    "  mov $7, %eax\n"         /* +5: b8 07 00 00 00 */
    "  ret\n"                  /* +10 */
    "1:\n"
    "  mov $9, %eax\n"         /* +11: b8 09 00 00 00 */
    "  ret\n"
    ".size jumpy, .-jumpy\n");

int jumpy(int);

__attribute__((noinline)) void page_ready(void *page) { __asm__ volatile("" ::"r"(page)); }

int main(int argc, char **argv) {
    (void)argv;
    int r = jumpy(argc + 1);
    unsigned char *page = mmap(0, 4096, PROT_READ | PROT_WRITE | PROT_EXEC,
                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (page == MAP_FAILED) return 2;
    static const unsigned char blob[] = {0x90, 0x90, 0xc3};
    memcpy(page, blob, sizeof blob);
    page_ready(page);
    ((void (*)(void))page)();
    return r == 9 ? 0 : 1;
}
"#;

fn hex_of(v: &Value) -> u64 {
    u64::from_str_radix(text(v).trim_start_matches("0x"), 16)
        .unwrap_or_else(|_| panic!("hex address: {v}"))
}

/// The stop's `pc` is `want`, `pc_hex` names it too, and it is the thread's rip.
async fn assert_pc(state: &Arc<Mutex<AppState>>, stop: &Value, want: u64) {
    let reason = &stop["stop_reason"];
    assert_eq!(reason["pc"].as_u64(), Some(want), "{stop}");
    assert_eq!(text(&reason["pc_hex"]), format!("0x{want:x}"), "{stop}");
    let regs = tool(state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rip"].as_u64(), Some(want), "{regs}");
}

/// A step's `instruction` is at its pc and reads as `disassemble` shows it there.
async fn assert_instruction(state: &Arc<Mutex<AppState>>, stop: &Value, bytes: &str, starts: &str) {
    let insn = &stop["instruction"];
    assert_eq!(
        hex_of(&insn["addr_hex"]),
        stop["stop_reason"]["pc"].as_u64().unwrap(),
        "{stop}"
    );
    assert_eq!(insn["bytes"], bytes, "{stop}");
    assert!(text(&insn["text"]).starts_with(starts), "{stop}");
    let dis = tool(
        state,
        "disassemble",
        json!({ "addr": insn["addr_hex"], "count": 1 }),
    )
    .await;
    let row = &dis["instructions"][0];
    assert_eq!(row["bytes"], insn["bytes"], "{dis}");
    assert_eq!(row["text"], insn["text"], "{dis}");
}

// A breakpoint stop reports the breakpoint's own address (rip rewound past int3), and a
// step over a taken `jne` reports the jump target and the instruction there, with an
// int3 planted inside that instruction read as its original byte.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_reports_the_pc_and_instruction_after_a_taken_jne() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-pc-jne", "steppc", STEP_PC_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "steppc" })).await;
    let jumpy = symbol_addr(&state, "jumpy").await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "jumpy" })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    assert_pc(&state, &hit, jumpy).await;
    let first = tool(&state, "step", json!({})).await;
    assert_eq!(first["stop_reason"]["kind"], "step", "{first}");
    assert_pc(&state, &first, jumpy + 3).await;
    assert_instruction(&state, &first, "75 06", &format!("jne 0x{:x}", jumpy + 11)).await;

    // An int3 inside `mov eax,9` (its immediate byte): the reported bytes are the
    // program's, not 0xCC.
    let inside = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": jumpy + 12, "force": true }),
    )
    .await;
    assert_eq!(inside["addr"].as_u64(), Some(jumpy + 12), "{inside}");
    let pid = launched_pid(&state).await;
    assert_eq!(raw_target_bytes(pid, jumpy + 12, 1), Some(vec![0xcc]));
    let taken = tool(&state, "step", json!({})).await;
    assert_eq!(taken["stop_reason"]["kind"], "step", "{taken}");
    assert_pc(&state, &taken, jumpy + 11).await;
    assert_instruction(&state, &taken, "b8 09 00 00 00", "mov eax,").await;
    tool(&state, "remove_breakpoint", json!({ "id": inside["id"] })).await;
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let (_, gone) = breakpoints_to_exit(&state).await;
    assert_eq!(gone["stop_reason"]["exit_code"], 0, "{gone}");
    assert!(gone["stop_reason"].get("pc").is_none(), "{gone}");
}

// A breakpoint hit's pc is the breakpoint address, the rip it resumes at.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breakpoint_stop_reports_the_breakpoint_address() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-pc-bp", "steppc", STEP_PC_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "steppc" })).await;
    let page_ready = symbol_addr(&state, "page_ready").await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "page_ready" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert_pc(&state, &stop, page_ready).await;
    // A `continue` stop has no `instruction`; that is `step`'s.
    assert!(stop.get("instruction").is_none(), "{stop}");
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let (_, gone) = breakpoints_to_exit(&state).await;
    assert_eq!(gone["stop_reason"]["exit_code"], 0, "{gone}");
}

// In code no symbol covers (an anonymous executable page), stops and steps still report
// the pc and the instruction, while `location` stays absent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_without_a_symbol_still_reports_the_pc() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-pc-anon", "steppc", STEP_PC_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "steppc" })).await;
    stop_at(&state, json!("page_ready"), false).await;
    let regs = tool(&state, "get_regs", json!({})).await;
    let page = regs["regs"]["rdi"]
        .as_u64()
        .unwrap_or_else(|| panic!("{regs}"));
    let bp = tool(&state, "set_breakpoint", json!({ "addr": page })).await;
    let hit = cont(&state).await;
    assert_eq!(hit["stop_reason"]["kind"], "breakpoint", "{hit}");
    assert_eq!(hit["stop_reason"]["breakpoint_id"], bp["id"], "{hit}");
    assert_pc(&state, &hit, page).await;
    assert!(hit["stop_reason"].get("location").is_none(), "{hit}");
    for (at, bytes, insn) in [(1, "90", "nop"), (2, "c3", "ret")] {
        let step = tool(&state, "step", json!({})).await;
        assert_eq!(step["stop_reason"]["kind"], "step", "{step}");
        assert!(step["stop_reason"].get("location").is_none(), "{step}");
        assert_pc(&state, &step, page + at).await;
        assert_instruction(&state, &step, bytes, insn).await;
    }
    let over = tool(&state, "step_over", json!({})).await;
    assert_eq!(over["stop_reason"]["kind"], "step", "{over}");
    let back = over["stop_reason"]["pc"]
        .as_u64()
        .unwrap_or_else(|| panic!("{over}"));
    assert!(
        back < page || back >= page + 4096,
        "returned to main: {over}"
    );
    assert_eq!(hex_of(&over["instruction"]["addr_hex"]), back, "{over}");
    assert!(
        over["stop_reason"]["location"]
            .as_str()
            .is_some_and(|l| l.starts_with("main")),
        "{over}"
    );
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let (_, gone) = breakpoints_to_exit(&state).await;
    assert_eq!(gone["stop_reason"]["exit_code"], 0, "{gone}");
}

// A stop's `location` is the label of its own `pc` (#685), as `lookup_symbol` gives it
// for that address, on a breakpoint hit and on each step after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_location_is_the_label_of_its_pc() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-step-pc-loc", "steppc", STEP_PC_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "steppc" })).await;
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "jumpy" })).await;
    let mut stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    // jumpy, jumpy+3, jumpy+11, its `ret`, then back in main.
    for _ in 0..5 {
        let reason = &stop["stop_reason"];
        let found = tool(
            &state,
            "lookup_symbol",
            json!({ "query": reason["pc_hex"] }),
        )
        .await;
        let label = text(&found["location"]["label"]);
        assert!(
            label.starts_with("jumpy") || label.starts_with("main"),
            "{found}"
        );
        assert_eq!(text(&reason["location"]), label, "{stop}");
        stop = tool(&state, "step", json!({})).await;
        assert_eq!(stop["stop_reason"]["kind"], "step", "{stop}");
    }
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    let (_, gone) = breakpoints_to_exit(&state).await;
    assert_eq!(gone["stop_reason"]["exit_code"], 0, "{gone}");
}

async fn launched_pid(state: &Arc<Mutex<AppState>>) -> i64 {
    i64::from(
        state
            .lock()
            .await
            .session
            .active_pid()
            .expect("live target"),
    )
}
