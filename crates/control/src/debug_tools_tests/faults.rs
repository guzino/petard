// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `stop_reason.fault` (#504): SIGSEGV, SIGBUS, SIGILL and SIGFPE stops decoded into the
//! faulting access and what lives at the address.

use super::*;

/// One fault per `argv[1]`: `null` (a store to NULL+0x18), `unmapped` (a read from a
/// page `munmap` freed), `rodata` (a store into `.rodata`), `overflow` (unbounded
/// recursion under a 1 MiB stack limit), `fpe` (integer division by zero), `bus` (a
/// read past the end of a mapped file), `ill` (`ud2`) and `planted` (the `wide`
/// instruction whose SIB byte a forced breakpoint replaces, B-36).
const FAULTS_FIXTURE: &str = r#"#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <unistd.h>
struct rec { long a, b, c; int d; };
__attribute__((noinline)) void null_write(struct rec *r) { r->d = 5; }
__attribute__((noinline)) int read_int(volatile int *p) { return *p; }
const char ro_text[] = "read-only fixture text";
__attribute__((noinline)) void rodata_write(char *p) { p[4] = 'X'; }
__attribute__((noinline)) int recurse(int n) {
    volatile char frame[512];
    frame[0] = (char)n;
    return recurse(n + 1) + frame[0];
}
__attribute__((noinline)) int divide(int a, int b) { return a / b; }
__attribute__((noinline)) long wide(void) {
    long r;
    __asm__ volatile(
        "movabs $0x0100000000000000, %%rcx\n\t"
        "mov -8(%%rsp), %%rax\n\t"
        "mov %%rax, %0"
        : "=r"(r) : : "rax", "rcx");
    return r;
}
__attribute__((noinline)) int misaligned_read(char *p) {
    int r;
    __asm__ volatile(
        "pushf\n\torl $0x40000,(%%rsp)\n\tpopf\n\t"
        "movl 1(%1),%0"
        : "=r"(r) : "r"(p) : "memory", "cc");
    return r;
}
/* `mov eax,dword ptr [rdi]` with a disp32 (8b 87 00 00 00 00) whose last 3 bytes, and
   the `ret` after it, sit in the page after an executable one: unmapped, or mapped
   read-write without exec. */
__attribute__((noinline)) int straddle(int mapped) {
    static const unsigned char code[] = { 0x8b, 0x87, 0, 0, 0, 0, 0xc3 };
    unsigned char *p = mmap(0, 8192, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    unsigned char *at = p + 4096 - 3;
    memcpy(at, code, sizeof code);
    mprotect(p, 4096, PROT_READ | PROT_EXEC);
    if (!mapped) munmap(p + 4096, 4096);
    int v = 7;
    return ((int (*)(int *))at)(&v);
}
/* `mov al,[rip+4]` (how 0, 1) or `mov [rip+4],al` (how 2), then `ret`, at page_end-8 of
   an executable page: the instruction is whole there, its operand 2 bytes into the next
   page, which is unmapped (0), PROT_NONE (1) or read-only (2). */
__attribute__((noinline)) int near_page(int how) {
    static const unsigned char load[] = { 0x8a, 0x05, 4, 0, 0, 0, 0xc3 };
    static const unsigned char store[] = { 0x88, 0x05, 4, 0, 0, 0, 0xc3 };
    unsigned char *p = mmap(0, 8192, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    unsigned char *at = p + 4096 - 8;
    memcpy(at, how == 2 ? store : load, sizeof load);
    mprotect(p, 4096, PROT_READ | PROT_EXEC);
    if (how == 0) munmap(p + 4096, 4096);
    else mprotect(p + 4096, 4096, how == 1 ? PROT_NONE : PROT_READ);
    return ((int (*)(void))at)();
}
__attribute__((noinline)) int noncanonical_read(void) {
    int r;
    __asm__ volatile("movabs $0x8000000000000001, %%rcx\n\tmovl (%%rcx), %0"
                     : "=r"(r) : : "rcx", "memory");
    return r;
}
__attribute__((noinline)) void misaligned_movaps(char *p) {
    __asm__ volatile("movaps 1(%0), %%xmm0" : : "r"(p) : "xmm0", "memory");
}
int main(int argc, char **argv) {
    const char *k = argc > 1 ? argv[1] : "";
    if (!strcmp(k, "near_unmapped")) return near_page(0);
    if (!strcmp(k, "near_none")) return near_page(1);
    if (!strcmp(k, "near_readonly")) return near_page(2);
    if (!strcmp(k, "noncanon")) return noncanonical_read();
    if (!strcmp(k, "movaps")) { char *p = aligned_alloc(64, 64); misaligned_movaps(p); }
    if (!strcmp(k, "adraln")) return misaligned_read(malloc(64));
    if (!strcmp(k, "straddle_unmapped")) return straddle(0);
    if (!strcmp(k, "straddle_noexec")) return straddle(1);
    if (!strcmp(k, "null")) null_write((struct rec *)0);
    if (!strcmp(k, "unmapped")) {
        int *p = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        p[0] = 1;
        munmap(p, 4096);
        return read_int(p + 4);
    }
    if (!strcmp(k, "rodata")) rodata_write((char *)ro_text);
    if (!strcmp(k, "overflow")) {
        struct rlimit rl = { 1 << 20, 1 << 20 };
        setrlimit(RLIMIT_STACK, &rl);
        return recurse(0);
    }
    if (!strcmp(k, "fpe")) return divide(1, argc - 2);
    if (!strcmp(k, "bus")) {
        char path[] = "/tmp/petard-bus-XXXXXX";
        int fd = mkstemp(path);
        if (fd < 0 || ftruncate(fd, 4096)) return 2;
        int *p = mmap(0, 8192, PROT_READ, MAP_SHARED, fd, 0);
        unlink(path);
        if (p == MAP_FAILED) return 3;
        return read_int(p + 1024 + 2);
    }
    if (!strcmp(k, "ill")) __builtin_trap();
    if (!strcmp(k, "planted")) return (int)(wide() & 1);
    return 0;
}
"#;

/// Launch `faults <kind>` and continue to its fault: the stop's `stop_reason`.
async fn fault_stop(state: &Arc<Mutex<AppState>>, kind: &str, signal: &str) -> Value {
    tool(
        state,
        "launch",
        json!({ "binary": "faults", "args": [kind] }),
    )
    .await;
    let stop = cont(state).await;
    let reason = stop["stop_reason"].clone();
    assert_eq!(reason["kind"], "signal", "{kind}: {stop}");
    assert_eq!(reason["signal"], signal, "{kind}: {stop}");
    assert!(reason["fault"].is_object(), "{kind}: {stop}");
    reason
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fault_decoding_classifies_null_unmapped_readonly_and_stack_overflow() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = cc_state(
        "gcc",
        "c",
        "debug-faults",
        "faults",
        FAULTS_FIXTURE,
        &["-O0"],
    )
    .await;

    // NULL+0x18 write: `r->d = 5`, a 4-byte store.
    let r = fault_stop(&state, "null", "SIGSEGV").await;
    let f = &r["fault"];
    assert_eq!(f["code_name"], "SEGV_MAPERR", "{r}");
    assert_eq!(f["addr"], 0x18, "{r}");
    assert_eq!(f["class"], "null_page", "{r}");
    assert_eq!(f["where"], "NULL+0x18", "{r}");
    assert_eq!(f["access"], "write", "{r}");
    assert_eq!(f["size"], 4, "{r}");
    assert_eq!(f["base_value"], "0x0", "{r}");
    assert_eq!(f["effective_addr"], "0x18", "{r}");
    assert!(text(&f["operand"]).starts_with("dword ptr ["), "{r}");
    assert!(text(&f["operand"]).ends_with("+0x18]"), "{r}");
    assert!(text(&f["insn"]).starts_with("mov dword ptr ["), "{r}");
    assert!(f.get("effective_addr_note").is_none(), "{r}");
    assert!(f.get("planted_breakpoint").is_none(), "{r}");
    // Kept as evidence on the IR process node.
    {
        let app = state.lock().await;
        let faults: Vec<&Value> = app
            .session
            .ir
            .nodes
            .values()
            .filter_map(|n| n.props.get("faults").and_then(Value::as_array))
            .flatten()
            .collect();
        assert_eq!(faults.len(), 1, "{faults:?}");
        assert_eq!(faults[0]["class"], "null_page", "{faults:?}");
        assert_eq!(faults[0]["pc"], r["pc"], "{faults:?}");
    }
    tool(&state, "reset", json!({})).await;

    // A read from a page munmap freed.
    let r = fault_stop(&state, "unmapped", "SIGSEGV").await;
    let f = &r["fault"];
    assert_eq!(f["code_name"], "SEGV_MAPERR", "{r}");
    assert_eq!(f["class"], "unmapped", "{r}");
    assert_eq!(f["access"], "read", "{r}");
    assert_eq!(f["size"], 4, "{r}");
    assert_eq!(f["effective_addr"], f["addr_hex"], "{r}");
    assert!(text(&f["where"]).starts_with("unmapped"), "{r}");
    tool(&state, "reset", json!({})).await;

    // A store into .rodata: an access error on read-only image data.
    let r = fault_stop(&state, "rodata", "SIGSEGV").await;
    let f = &r["fault"];
    assert_eq!(f["code_name"], "SEGV_ACCERR", "{r}");
    assert_eq!(f["class"], "read_only", "{r}");
    assert_eq!(f["access"], "write", "{r}");
    assert_eq!(f["size"], 1, "{r}");
    let place = text(&f["where"]);
    assert!(place.starts_with("faults .rodata ro_text+0x4"), "{r}");
    tool(&state, "reset", json!({})).await;

    // Unbounded recursion runs off the bottom of the main stack.
    let r = fault_stop(&state, "overflow", "SIGSEGV").await;
    let f = &r["fault"];
    assert_eq!(f["class"], "stack_overflow", "{r}");
    assert!(text(&f["where"]).contains("below [stack]"), "{r}");
    assert!(text(&r["location"]).starts_with("recurse"), "{r}");
    tool(&state, "reset", json!({})).await;

    // Integer division by zero: the instruction, no memory class.
    let r = fault_stop(&state, "fpe", "SIGFPE").await;
    let f = &r["fault"];
    assert_eq!(f["code_name"], "FPE_INTDIV", "{r}");
    assert_eq!(f["addr"], r["pc"], "{r}");
    assert!(text(&f["insn"]).starts_with("idiv"), "{r}");
    assert!(text(&f["where"]).starts_with("divide"), "{r}");
    assert!(f.get("class").is_none(), "{r}");
    tool(&state, "reset", json!({})).await;

    // A read of the mapped file's second page, past its end.
    let r = fault_stop(&state, "bus", "SIGBUS").await;
    let f = &r["fault"];
    assert_eq!(f["code_name"], "BUS_ADRERR", "{r}");
    assert_eq!(f["class"], "file", "{r}");
    assert_eq!(f["access"], "read", "{r}");
    assert!(text(&f["where"]).contains("petard-bus-"), "{r}");
    tool(&state, "reset", json!({})).await;

    // ud2.
    let r = fault_stop(&state, "ill", "SIGILL").await;
    let f = &r["fault"];
    assert_eq!(f["code_name"], "ILL_ILLOPN", "{r}");
    assert_eq!(f["insn"], "ud2", "{r}");
    tool(&state, "reset", json!({})).await;
}

/// B-36: a breakpoint forced into the middle of an instruction changes what runs; the
/// fault names it, with the instruction as written and as run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fault_names_a_breakpoint_planted_inside_the_faulting_instruction() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = cc_state(
        "gcc",
        "c",
        "debug-faults-planted",
        "faults",
        FAULTS_FIXTURE,
        &["-O0"],
    )
    .await;
    tool(
        &state,
        "launch",
        json!({ "binary": "faults", "args": ["planted"] }),
    )
    .await;
    let dis = tool(
        &state,
        "disassemble",
        json!({ "addr": "wide", "count": 16 }),
    )
    .await;
    let mov = dis["instructions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["bytes"] == "48 8b 44 24 f8")
        .unwrap_or_else(|| panic!("mov rax,[rsp-0x8] in wide: {dis}"));
    let mov_addr =
        u64::from_str_radix(text(&mov["addr_hex"]).trim_start_matches("0x"), 16).unwrap();
    let bp = tool(
        &state,
        "set_breakpoint",
        json!({ "addr": mov_addr + 3, "force": true }),
    )
    .await;
    let stop = cont(&state).await;
    let r = &stop["stop_reason"];
    assert_eq!(r["kind"], "signal", "{stop}");
    // A non-canonical stack-segment access: #SS (SIGBUS) or #GP (SIGSEGV), SI_KERNEL.
    assert!(matches!(text(&r["signal"]), "SIGSEGV" | "SIGBUS"), "{stop}");
    assert_eq!(r["pc"], mov_addr, "{stop}");
    let f = &r["fault"];
    assert_eq!(f["planted_breakpoint"]["id"], bp["id"], "{stop}");
    assert_eq!(f["planted_breakpoint"]["offset"], 3, "{stop}");
    assert_eq!(f["insn"], "mov rax,qword ptr [rsp-0x8]", "{stop}");
    assert_eq!(
        f["executed_insn"], "mov rax,qword ptr [rsp+rcx*8-0x8]",
        "{stop}"
    );
    assert_eq!(f["index_reg"], "rcx", "{stop}");
    assert_eq!(f["index_value"], "0x100000000000000", "{stop}");
    assert_eq!(f["class"], "non_canonical", "{stop}");
    assert!(f.get("addr").is_none(), "{stop}");
    tool(&state, "reset", json!({})).await;
}

/// BUS_ADRALN (#AC with EFLAGS.AC set) carries si_addr 0: the class and where come from
/// the operand's effective address, not the null page.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn alignment_fault_is_classified_by_the_effective_address() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = cc_state(
        "gcc",
        "c",
        "debug-faults-adraln",
        "faults",
        FAULTS_FIXTURE,
        &["-O0"],
    )
    .await;
    let r = fault_stop(&state, "adraln", "SIGBUS").await;
    let f = &r["fault"];
    assert_eq!(f["code_name"], "BUS_ADRALN", "{r}");
    assert!(f.get("addr").is_none(), "{r}");
    assert_eq!(f["access"], "read", "{r}");
    assert_eq!(f["size"], 4, "{r}");
    assert_eq!(f["class"], "heap", "{r}");
    assert!(text(&f["where"]).starts_with("[heap] +0x"), "{r}");
    let ea = u64::from_str_radix(text(&f["effective_addr"]).trim_start_matches("0x"), 16).unwrap();
    assert_eq!(ea % 4, 1, "{r}");
    assert!(text(&f["alignment_note"]).contains("not aligned"), "{r}");
    tool(&state, "reset", json!({})).await;
}

/// An instruction that straddles into the next page faults on that page's boundary, not
/// on rip: still an instruction fetch, whether the page is unmapped or not executable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn straddling_instruction_fetch_is_an_exec_access() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = cc_state(
        "gcc",
        "c",
        "debug-faults-straddle",
        "faults",
        FAULTS_FIXTURE,
        &["-O0"],
    )
    .await;
    let mut wrong = Vec::new();
    for (kind, class) in [
        ("straddle_unmapped", "unmapped"),
        ("straddle_noexec", "no_exec"),
    ] {
        let r = fault_stop(&state, kind, "SIGSEGV").await;
        tool(&state, "reset", json!({})).await;
        let f = &r["fault"];
        let pc = r["pc"].as_u64().unwrap();
        assert_eq!(pc & 0xfff, 0xffd, "{kind}: {r}");
        assert_eq!(f["addr"], pc + 3, "{kind}: {r}");
        // Both kinds checked before any assertion on the fetch fails.
        let fetch = f["access"] == "exec" && f["class"] == class && f.get("operand").is_none();
        if !fetch {
            wrong.push(format!("{kind}: {r}"));
        }
    }
    assert!(wrong.is_empty(), "not reported as a fetch: {wrong:#?}");
}

/// A whole instruction near a page end whose data operand reaches into the next page:
/// a data fault within 15 bytes of rip but past the instruction is no fetch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn data_fault_just_past_the_instruction_is_no_fetch() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = cc_state(
        "gcc",
        "c",
        "debug-faults-near-page",
        "faults",
        FAULTS_FIXTURE,
        &["-O0"],
    )
    .await;
    let mut wrong = Vec::new();
    for (kind, access, operand, class) in [
        ("near_unmapped", "read", "byte ptr [rip+0x4]", "unmapped"),
        ("near_none", "read", "byte ptr [rip+0x4]", "no_access"),
        ("near_readonly", "write", "byte ptr [rip+0x4]", "read_only"),
    ] {
        let r = fault_stop(&state, kind, "SIGSEGV").await;
        tool(&state, "reset", json!({})).await;
        let f = &r["fault"];
        let pc = r["pc"].as_u64().unwrap();
        assert_eq!(pc & 0xfff, 0xff8, "{kind}: {r}");
        assert_eq!(f["addr"], pc + 10, "{kind}: {r}");
        let ok = f["access"] == access
            && f["size"] == 1
            && f["operand"] == operand
            && f["effective_addr"] == f["addr_hex"]
            && f["class"] == class;
        if !ok {
            wrong.push(format!("{kind}: {r}"));
        }
    }
    assert!(wrong.is_empty(), "misread data faults: {wrong:#?}");
}

/// alignment_note only where misalignment is the cause: not on a #GP of a non-canonical
/// pointer, but on a movaps of a canonical, misaligned address.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn alignment_note_only_where_alignment_faulted() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let state = cc_state(
        "gcc",
        "c",
        "debug-faults-align-note",
        "faults",
        FAULTS_FIXTURE,
        &["-O0"],
    )
    .await;
    let r = fault_stop(&state, "noncanon", "SIGSEGV").await;
    tool(&state, "reset", json!({})).await;
    let f = &r["fault"];
    assert_eq!(f["code_name"], "SI_KERNEL", "{r}");
    assert_eq!(f["class"], "non_canonical", "{r}");
    assert_eq!(f["effective_addr"], "0x8000000000000001", "{r}");
    assert!(f.get("alignment_note").is_none(), "{r}");

    let r = fault_stop(&state, "movaps", "SIGSEGV").await;
    tool(&state, "reset", json!({})).await;
    let f = &r["fault"];
    assert_eq!(f["code_name"], "SI_KERNEL", "{r}");
    assert_eq!(f["size"], 16, "{r}");
    assert_eq!(f["class"], "heap", "{r}");
    assert!(text(&f["alignment_note"]).contains("16 bytes"), "{r}");
}
