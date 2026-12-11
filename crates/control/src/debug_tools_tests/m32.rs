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

/// #902: 32-bit code entering 64-bit code by a far call (`lcall $0x33`), and coming back
/// by `lretl`. `fn64` adds 100 to ebx; the program exits with ebx (7 + 35 + 100).
const FAR_FIXTURE: &str = r#"    .bss
    .balign 16
stack32:
    .skip 8192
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
    lcall $0x33, $fn64
    pop %ebp
    ljmp $0x33, $back64
    .size in32, .-in32
    .globl f32
    .type f32, @function
f32:
    push %ebp
    mov %esp, %ebp
    addl $35, %ebx
    pop %ebp
    ret
    .size f32, .-f32
    .code64
    .globl fn64
    .type fn64, @function
fn64:
    push %rbp
    mov %rsp, %rbp
    nop
    addl $100, %ebx
    pop %rbp
    lretl
    .size fn64, .-fn64
    .globl back64
    .type back64, @function
back64:
    mov %ebx, %edi
    mov $60, %eax
    syscall
    .size back64, .-back64
"#;

/// #902, 2: a 64-bit function entered by a far call from 32-bit code. Its return slot
/// (EIP, then CS 0x23) is no 8-byte return address: `backtrace` crosses it into in32 as
/// 32-bit code (`far_call`) and never shows a pc outside executable memory; `step_out`
/// returns to in32 in 32-bit mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn far_call_from_32_bit_code_unwinds_into_the_caller() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = build(
        "debug-902-far",
        "far.S",
        FAR_FIXTURE,
        &["-static", "-nostdlib", "-no-pie", "-g", "-o", "far"],
    );
    let root = base.join("workspace").join("projects").join("p1");
    let state = registered_state(&base, &root).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "far", "breakpoints": "none" }),
    )
    .await;
    stop_at(&state, json!("fn64+4"), false).await;
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["cs"], 0x33, "stopped in 64-bit code: {regs}");
    let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
    let frames = bt["frames"].as_array().unwrap();
    assert!(frames.len() >= 2, "{bt}");
    assert!(label(&frames[0]).starts_with("fn64"), "{bt}");
    assert!(label(&frames[1]).starts_with("in32"), "{bt}");
    assert_eq!(frames[1]["unwound_by"], "far_call", "{bt}");
    assert!(
        frames.iter().all(|f| !f["label"].is_null()),
        "every frame is in mapped code: {bt}"
    );

    let out = tool(&state, "step_out", json!({})).await;
    assert_eq!(out["operation"]["completed"], true, "{out}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rip"], frames[1]["pc"], "{regs}");
    assert_eq!(regs["regs"]["cs"], 0x23, "back in 32-bit code: {regs}");
    let end = cont_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["exit_code"], 142, "{end}");

    // force_return pops near frames only.
    tool(
        &state,
        "launch",
        json!({ "binary": "far", "breakpoints": "none" }),
    )
    .await;
    stop_at(&state, json!("fn64+4"), false).await;
    let err = call_tool("force_return", json!({ "value": 1, "force": true }), &state)
        .await
        .expect_err("no force_return across a far call");
    assert!(format!("{err:#}").contains("far call"), "{err:#}");
    tool(&state, "reset", json!({})).await;
}

/// #902, 3: `leaf` and `mid` set up no frame pointer and have no CFI; `top` does. At
/// `leaf_bp` rbp is top's, so its chain skips mid. `backtrace` marks the frame
/// `frame_pointer (unverified)`; `step_out` and `force_return` refuse (before: step_out
/// ran mid and top to completion and said it returned from leaf). In 32-bit and 64-bit
/// code; the program exits 79 either way.
const NOFP_32: &str = r#"    .text
    .globl _start
_start:
    and $-16, %esp
    xor %ebp, %ebp
    call top
    mov %eax, %ebx
    mov $1, %eax
    int $0x80
    .globl top
    .type top, @function
top:
    push %ebp
    mov %esp, %ebp
    call mid
    add $1, %eax
    pop %ebp
    ret
    .size top, .-top
    .globl mid
    .type mid, @function
mid:
    push %esi
    push %edi
    mov $33, %esi
    mov $44, %edi
    call leaf
    add %esi, %eax
    add %edi, %eax
    pop %edi
    pop %esi
    ret
    .size mid, .-mid
    .globl leaf
    .type leaf, @function
leaf:
    push %esi
    mov $5, %esi
    .globl leaf_bp
leaf_bp:
    nop
    mov $1, %eax
    pop %esi
    ret
    .size leaf, .-leaf
"#;

const NOFP_64: &str = r#"    .text
    .globl _start
_start:
    and $-16, %rsp
    xor %ebp, %ebp
    call top
    mov %eax, %edi
    mov $60, %eax
    syscall
    .globl top
    .type top, @function
top:
    push %rbp
    mov %rsp, %rbp
    call mid
    add $1, %eax
    pop %rbp
    ret
    .size top, .-top
    .globl mid
    .type mid, @function
mid:
    push %rbx
    push %r12
    sub $8, %rsp
    mov $33, %ebx
    mov $44, %r12d
    call leaf
    add %ebx, %eax
    add %r12d, %eax
    add $8, %rsp
    pop %r12
    pop %rbx
    ret
    .size mid, .-mid
    .globl leaf
    .type leaf, @function
leaf:
    push %rbx
    mov $5, %ebx
    .globl leaf_bp
leaf_bp:
    nop
    mov $1, %eax
    pop %rbx
    ret
    .size leaf, .-leaf
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frames_without_cfi_or_frame_pointer_are_not_stepped_out_of() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    for (bits, src) in [(32, NOFP_32), (64, NOFP_64)] {
        let mut args = vec!["-static", "-nostdlib", "-no-pie", "-o", "nofp"];
        if bits == 32 {
            args.insert(0, "-m32");
        }
        let base = build(&format!("debug-902-nofp-{bits}"), "nofp.S", src, &args);
        let root = base.join("workspace").join("projects").join("p1");
        let state = registered_state(&base, &root).await;
        tool(
            &state,
            "launch",
            json!({ "binary": "nofp", "breakpoints": "none" }),
        )
        .await;
        stop_at(&state, json!("leaf+6"), false).await;
        let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
        let frames = bt["frames"].as_array().unwrap();
        assert_eq!(
            frames[1]["unwound_by"], "frame_pointer (unverified)",
            "{bits}: {bt}"
        );
        let err = call_tool("step_out", json!({}), &state)
            .await
            .expect_err("step_out refuses an unverified frame-pointer unwind");
        let err = format!("{err:#}");
        assert!(
            err.contains("does not set up a frame pointer") && err.contains("nothing was resumed"),
            "{bits}: {err}"
        );
        for force in [false, true] {
            let err = call_tool(
                "force_return",
                json!({ "value": 100, "force": force }),
                &state,
            )
            .await
            .expect_err("force_return refuses an unverified frame-pointer unwind");
            let err = format!("{err:#}");
            assert!(
                err.contains("does not set up a frame pointer"),
                "{bits} force {force}: {err}"
            );
        }
        // Nothing moved: the program still runs to its own end.
        let regs = tool(&state, "get_regs", json!({})).await;
        assert_eq!(
            regs["regs"]["rip"], frames[0]["pc"],
            "{bits}: nothing ran: {regs}"
        );
        let end = cont_to_exit(&state).await;
        assert_eq!(end["stop_reason"]["exit_code"], 79, "{bits}: {end}");
        tool(&state, "reset", json!({})).await;
    }
}

/// #902, 4: a 32-bit function whose return type is unknown (assembly: no DWARF type).
/// `force_return` says so and that `force: true` writes eax only, not that it returns
/// through a hidden pointer; forced, it pops leaf by its CFI, writes eax and says the
/// return is not exact. mid then adds its esi and edi (33 + 44), top 1: exit 178.
const CFI_32: &str = r#"    .text
    .globl _start
_start:
    and $-16, %esp
    xor %ebp, %ebp
    call top
    mov %eax, %ebx
    mov $1, %eax
    int $0x80
    .globl top
    .type top, @function
top: .cfi_startproc
    push %ebp
    .cfi_def_cfa_offset 8
    .cfi_offset %ebp, -8
    mov %esp, %ebp
    .cfi_def_cfa_register %ebp
    call mid
    add $1, %eax
    pop %ebp
    .cfi_def_cfa %esp, 4
    ret
    .cfi_endproc
    .size top, .-top
    .globl mid
    .type mid, @function
mid: .cfi_startproc
    push %esi
    .cfi_def_cfa_offset 8
    .cfi_offset %esi, -8
    push %edi
    .cfi_def_cfa_offset 12
    .cfi_offset %edi, -12
    mov $33, %esi
    mov $44, %edi
    call leaf
    add %esi, %eax
    add %edi, %eax
    pop %edi
    .cfi_def_cfa_offset 8
    pop %esi
    .cfi_def_cfa_offset 4
    ret
    .cfi_endproc
    .size mid, .-mid
    .globl leaf
    .type leaf, @function
leaf: .cfi_startproc
    push %esi
    .cfi_def_cfa_offset 8
    .cfi_offset %esi, -8
    mov $5, %esi
    .globl leaf_bp
leaf_bp:
    nop
    mov $1, %eax
    pop %esi
    .cfi_def_cfa_offset 4
    ret
    .cfi_endproc
    .size leaf, .-leaf
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m32_force_return_of_an_unknown_return_type_says_so() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = build(
        "debug-902-unknown-ret",
        "cfi.S",
        CFI_32,
        &["-m32", "-static", "-nostdlib", "-g", "-o", "cfi32"],
    );
    let root = base.join("workspace").join("projects").join("p1");
    let state = registered_state(&base, &root).await;
    tool(
        &state,
        "launch",
        json!({ "binary": "cfi32", "breakpoints": "none" }),
    )
    .await;
    stop_at(&state, json!("leaf+6"), false).await;
    let err = call_tool("force_return", json!({ "value": 100 }), &state)
        .await
        .expect_err("an unknown return type is refused without force");
    let err = format!("{err:#}");
    assert!(
        err.contains("return type of leaf unknown") && err.contains("writes eax only"),
        "{err}"
    );
    assert!(!err.contains("hidden pointer"), "{err}");
    let ret = tool(
        &state,
        "force_return",
        json!({ "value": 100, "force": true }),
    )
    .await;
    assert_eq!(ret["exact"], false, "{ret}");
    assert_eq!(ret["popped"][0]["unwound_by"], "cfi", "{ret}");
    assert!(
        ret["warnings"].to_string().contains("writes eax only"),
        "{ret}"
    );
    let end = cont_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["exit_code"], 178, "{end}");
}

/// #902: a JIT page mapped at 0x23_0040_1000 near-calls `target_fn`. Its return
/// address 0x23_0040_1006 has 0x23 as its high dword, but it is executable: a near return,
/// not a far call to EIP 0x401006 (which is `.text` in this `-no-pie` binary).
const JIT_23_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <sys/mman.h>
#include <string.h>
__attribute__((noinline)) int target_fn(int x) { __asm__ volatile("" ::: "memory"); return x + 1; }
typedef int (*tramp_t)(int, int (*)(int));
int main(void) {
    /* push rbp; mov rbp,rsp; call *rsi; pop rbp; ret */
    static const unsigned char code[] = {0x55, 0x48, 0x89, 0xe5, 0xff, 0xd6, 0x5d, 0xc3};
    unsigned char *p = mmap((void *)0x2300401000UL, 4096, PROT_READ | PROT_WRITE | PROT_EXEC,
                            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    if (p == MAP_FAILED) return 99;
    memcpy(p, code, sizeof code);
    return ((tramp_t)p)(41, target_fn) == 42 ? 7 : 1;
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn near_return_into_code_mapped_at_0x23_is_no_far_call() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = build(
        "debug-902-jit23",
        "jit.c",
        JIT_23_FIXTURE,
        &["-O2", "-g", "-no-pie", "-o", "jit"],
    );
    let root = base.join("workspace").join("projects").join("p1");
    let state = registered_state(&base, &root).await;
    let ret = 0x23_0040_1006_u64;
    for op in ["step_out", "force_return"] {
        tool(
            &state,
            "launch",
            json!({ "binary": "jit", "breakpoints": "none" }),
        )
        .await;
        stop_at(&state, json!("target_fn"), false).await;
        let bt = tool(&state, "backtrace", json!({ "detail": true })).await;
        let frames = bt["frames"].as_array().unwrap();
        assert!(frames.len() >= 2, "{op}: {bt}");
        assert_eq!(frames[1]["pc"], ret, "{op}: a near return: {bt}");
        assert_eq!(frames[1]["unwound_by"], "cfi", "{op}: {bt}");
        if op == "step_out" {
            let out = tool(&state, "step_out", json!({})).await;
            assert_eq!(out["operation"]["completed"], true, "{out}");
        } else {
            let out = tool(&state, "force_return", json!({ "value": 42 })).await;
            assert_eq!(out["exact"], true, "{out}");
        }
        let regs = tool(&state, "get_regs", json!({})).await;
        assert_eq!(regs["regs"]["rip"], ret, "{op}: {regs}");
        let end = cont_to_exit(&state).await;
        assert_eq!(end["stop_reason"]["exit_code"], 7, "{op}: {end}");
    }
    tool(&state, "reset", json!({})).await;
}
