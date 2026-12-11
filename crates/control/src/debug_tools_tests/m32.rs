// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! 32-bit code (#899): unwinding with 4-byte stack words (backtrace, step_out,
//! force_return) in an ELF32 process, with and without CFI, and in a 64-bit process's
//! `.code32` code (CS 0x23); x87/SSE registers of a 32-bit process.

use super::*;

/// `-m32 -nostdlib`, as in `sandbox_denials_of_a_32_bit_process`: c_start -> mid ->
/// leaf, exiting with mid's result plus xmm0's low 32 bits (0 unless written: -m32 code
/// uses no SSE).
const M32_FIXTURE: &str = r#"typedef unsigned int u32;
__asm__(".globl _start\n_start:\n\tmov %esp, %eax\n\tand $-16, %esp\n\tsub $12, %esp\n"
        "\tpush %eax\n\tcall c_start\n\thlt\n");
volatile int g_val = 5;
__attribute__((noinline, used)) int leaf(int x) { return x * 3; }
__attribute__((noinline, used)) int mid(int x) { int r = leaf(x + 1); return r + 1; }
__attribute__((noinline, used)) int xmm0_low(void) {
    int r;
    __asm__ volatile("movd %%xmm0, %0" : "=r"(r));
    return r;
}
static void sys_exit(int code) { __asm__ volatile("int $0x80" : : "a"(1), "b"(code)); }
__attribute__((used)) void c_start(u32 *sp) {
    (void)sp;
    int r = mid(g_val);
    sys_exit(r + xmm0_low());
}
"#;

/// A 64-bit static ELF that far-returns into `.code32` code on a stack below 4 GiB:
/// `in32` calls `f32` (frame pointers, no CFI), which adds 35 to ebx; back in 64-bit
/// code it exits with ebx (7 + 35).
const MIXED_FIXTURE: &str = r#"    .bss
    .balign 16
stack32:
    .skip 4096
stack32_top:
    .text
    .globl _start
    .type _start, @function
_start:
    lea stack32_top(%rip), %rsp
    xor %ebp, %ebp
    mov $7, %ebx
    lea in32(%rip), %rax
    push $0x23
    push %rax
    lretq
    .size _start, .-_start
    .code32
    .globl in32
    .type in32, @function
in32:
    push %ebp
    mov %esp, %ebp
    call f32
    pop %ebp
    ljmp $0x33, $back64
    .size in32, .-in32
    .globl f32
    .type f32, @function
f32:
    push %ebp
    mov %esp, %ebp
    nop
    addl $35, %ebx
    pop %ebp
    ret
    .size f32, .-f32
    .code64
    .globl back64
    .type back64, @function
back64:
    mov %ebx, %edi
    mov $60, %eax
    syscall
    .size back64, .-back64
"#;

fn build(name: &str, file: &str, src: &str, args: &[&str]) -> std::path::PathBuf {
    let base = scratch(name);
    let root = base.join("workspace").join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(file), src).unwrap();
    let status = std::process::Command::new("gcc")
        .args(args)
        .arg(file)
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success(), "{name} fixture build failed");
    base
}

async fn m32_state(name: &str, cfi: bool) -> Arc<Mutex<AppState>> {
    let mut args = vec![
        "-m32",
        "-static",
        "-nostdlib",
        "-ffreestanding",
        "-fno-pic",
        "-fno-stack-protector",
        "-O0",
        "-g",
        "-o",
        "m32",
    ];
    if !cfi {
        args.extend(["-fno-asynchronous-unwind-tables", "-fno-unwind-tables"]);
    }
    let base = build(name, "m32.c", M32_FIXTURE, &args);
    let root = base.join("workspace").join("projects").join("p1");
    registered_state(&base, &root).await
}

async fn launch_to_leaf(state: &Arc<Mutex<AppState>>) {
    tool(
        state,
        "launch",
        json!({ "binary": "m32", "breakpoints": "none" }),
    )
    .await;
    stop_at(state, json!("leaf"), false).await;
}

fn label(frame: &Value) -> &str {
    text(&frame["label"])
}

/// #899, 1: frames of 32-bit code are 4-byte words. With CFI (`.eh_frame` in i386
/// register numbering) and without it (the frame-pointer chain), `backtrace` names the
/// callers, `step_out` returns into mid, and `force_return` pops leaf exactly.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m32_frames_unwind_with_4_byte_words() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for cfi in [true, false] {
        let mode = if cfi { "cfi" } else { "no cfi" };
        let state = m32_state(&format!("debug-899-m32-{}", u8::from(cfi)), cfi).await;

        launch_to_leaf(&state).await;
        let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
        let frames = bt["frames"].as_array().unwrap();
        assert!(frames.len() >= 3, "{mode}: {bt}");
        assert!(label(&frames[0]).starts_with("leaf"), "{mode}: {bt}");
        assert!(label(&frames[1]).starts_with("mid"), "{mode}: {bt}");
        assert!(label(&frames[2]).starts_with("c_start"), "{mode}: {bt}");
        if cfi {
            assert_eq!(frames[1]["unwound_by"], "cfi", "{mode}: {bt}");
        }
        assert!(
            frames.iter().all(|f| f["pc"].as_u64().unwrap() < 1 << 32),
            "{mode}: a 32-bit process's pcs are below 4 GiB: {bt}"
        );

        // step_out: back in mid with leaf's result (6 * 3), then mid returns 19.
        let out = tool(&state, "step_out", json!({})).await;
        assert_eq!(out["operation"]["completed"], true, "{mode}: {out}");
        let regs = tool(&state, "get_regs", json!({})).await;
        assert_eq!(regs["regs"]["rip"], frames[1]["pc"], "{mode}: {regs}");
        assert_eq!(
            regs["regs"]["rax"].as_u64().unwrap() & 0xffff_ffff,
            18,
            "{mode}: {regs}"
        );
        let end = cont_to_exit(&state).await;
        assert_eq!(end["stop_reason"]["exit_code"], 19, "{mode}: {end}");

        // force_return from leaf: mid returns 100 + 1.
        launch_to_leaf(&state).await;
        let ret = tool(
            &state,
            "force_return",
            json!({ "value": 100, "force": !cfi }),
        )
        .await;
        assert_eq!(ret["returned_from"], "leaf", "{mode}: {ret}");
        if cfi {
            assert_eq!(ret["exact"], true, "{mode}: {ret}");
            assert_eq!(ret["popped"][0]["unwound_by"], "cfi", "{mode}: {ret}");
        }
        assert_eq!(ret["new"]["pc_hex"], frames[1]["pc_hex"], "{mode}: {ret}");
        let end = cont_to_exit(&state).await;
        assert_eq!(end["stop_reason"]["exit_code"], 101, "{mode}: {end}");

        // A float return is x87 st(0) in 32-bit code: refused (unsafe_pop), not written to xmm0.
        launch_to_leaf(&state).await;
        let err = call_tool("force_return", json!({ "float": 2.5 }), &state)
            .await
            .expect_err("a float force_return in 32-bit code is refused");
        let err = format!("{err:#}");
        assert!(
            err.contains("unsafe_pop") && err.contains("x87 st(0)"),
            "{mode}: {err}"
        );
        tool(&state, "reset", json!({})).await;
    }
}

/// #899, 1: `.code32` code of a 64-bit ELF (CS 0x23, no CFI) unwinds by its frame
/// pointers with 4-byte words: `backtrace` names in32, and `step_out` returns there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_mode_32_bit_code_unwinds_with_4_byte_words() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = build(
        "debug-899-mixed",
        "mixed.S",
        MIXED_FIXTURE,
        &["-static", "-nostdlib", "-no-pie", "-g", "-o", "mixed"],
    );
    let root = base.join("workspace").join("projects").join("p1");
    let state = registered_state(&base, &root).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "mixed", "breakpoints": "none" }),
    )
    .await;
    // Past f32's prologue (push %ebp; mov %esp, %ebp): its frame is set up.
    stop_at(&state, json!("f32+3"), false).await;
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["cs"], 0x23, "stopped in 32-bit code: {regs}");
    let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
    let frames = bt["frames"].as_array().unwrap();
    assert!(frames.len() >= 2, "{bt}");
    assert!(label(&frames[0]).starts_with("f32"), "{bt}");
    assert!(label(&frames[1]).starts_with("in32"), "{bt}");
    assert_eq!(frames[1]["unwound_by"], "frame_pointer", "{bt}");

    let out = tool(&state, "step_out", json!({})).await;
    assert_eq!(out["operation"]["completed"], true, "{out}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rip"], frames[1]["pc"], "{regs}");
    assert_eq!(
        regs["regs"]["rbx"].as_u64().unwrap() & 0xffff_ffff,
        42,
        "{regs}"
    );
    let end = cont_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["exit_code"], 42, "{end}");
    tool(&state, "reset", json!({})).await;
}

/// #899, 2: a 32-bit process's `NT_PRFPREG` is the 108-byte i387 area; its x87/SSE
/// registers are read and written as the FXSAVE area, xmm0-7 only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m32_fp_and_xmm_registers_read_and_write() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = m32_state("debug-899-m32-fp", true).await;
    launch_to_leaf(&state).await;
    let fp = tool(&state, "get_regs", json!({ "set": "fp" })).await;
    assert!(fp["x87"].is_object(), "{fp}");

    let before = tool(&state, "get_regs", json!({ "set": "sse", "view": "u32" })).await;
    for (reg, kind) in [("xmm8", "xmm"), ("ymm9", "ymm")] {
        let err = call_tool("set_regs", json!({ "regs": { reg: "0x1" } }), &state)
            .await
            .expect_err(&format!("{reg} refused for a 32-bit process"));
        let err = format!("{err:#}");
        assert!(
            err.contains(&format!("a 32-bit process has {kind}0-{kind}7 only")),
            "{reg}: {err}"
        );
    }
    let now = tool(&state, "get_regs", json!({ "set": "sse", "view": "u32" })).await;
    assert_eq!(now["xmm"], before["xmm"], "a refused write changes nothing");

    let ok = tool(&state, "set_regs", json!({ "regs": { "xmm0": "0x2a" } })).await;
    assert_eq!(ok["ok"], true, "{ok}");
    let sse = tool(&state, "get_regs", json!({ "set": "sse", "view": "u32" })).await;
    assert_eq!(sse["xmm"]["xmm0"]["u32"][0], 42, "{sse}");
    // mid returns 19, and the program adds xmm0's low 32 bits.
    let end = cont_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["exit_code"], 61, "{end}");
}
