// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `dirty_pages`: the pages a run wrote, from soft-dirty bits (#502).

use super::*;

const DIRTY_FIXTURE: &str = r#"#include <stdlib.h>
#include <string.h>
struct obj { long a[8]; };
int g_state = 7;
char g_quiet[3 * 4096];
struct obj *g_obj;
__attribute__((noinline)) void checkpoint(int n) { __asm__ volatile("" ::: "memory"); }
__attribute__((noinline)) void touch(struct obj *o) { o->a[3] = 42; g_state = 99; }
int main(void) {
    g_obj = malloc(sizeof *g_obj);
    memset(g_obj, 0, sizeof *g_obj);
    checkpoint(1);
    touch(g_obj);
    checkpoint(2);
    return 0;
}
"#;

const PAGE: u64 = 4096;

const RO_FIXTURE: &str = r#"#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
volatile long g_sum;
char *g_m;
__attribute__((noinline)) void checkpoint(int n) { __asm__ volatile("" ::: "memory"); }
__attribute__((noinline)) void hot(long i) { g_sum += i; }
__attribute__((noinline, aligned(4096))) void victim(void) { g_sum += 1; }
__attribute__((noinline)) void pad_after_victim(void) { __asm__ volatile("" ::: "memory"); }
int main(void) {
    g_m = mmap(NULL, 3 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    memset(g_m, 1, 3 * 4096);
    mprotect(g_m + 4096, 4096, PROT_READ);
    checkpoint(1);
    for (long i = 0; i < 50; i++) hot(i);
    checkpoint(2);
    /* Make the read-only page and victim's code page writable, writing neither. */
    mprotect(g_m + 4096, 4096, PROT_READ | PROT_WRITE);
    mprotect((void *)((unsigned long)victim & ~4095UL), 4096, PROT_READ | PROT_WRITE | PROT_EXEC);
    checkpoint(3);
    return 0;
}
"#;

/// #869: Petard's writes into mappings without write permission (a `write_memory` into a
/// read-only page, the int3 of a breakpoint on a never-called function) still set those
/// pages' soft-dirty bits. When the program later makes both writable without writing
/// them, the report must not list them as the program's: they stay Petard-only. A
/// breakpoint hit 50 times in between (its int3 written back on each hit) does not make
/// its code page the program's either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dirty_pages_keeps_petard_writes_into_pages_made_writable_later() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("dirty-pages-ro");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("ro.c"), RO_FIXTURE).unwrap();
    let status = std::process::Command::new("gcc")
        .args(["-O0", "-g", "-o", "ro", "ro.c"])
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success());
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": root.join("ro"), "stop_at_exit": "never" }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap() as i32;
    tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let armed = tool(&state, "dirty_pages", json!({ "arm": true })).await;
    if armed["supported"] == false {
        eprintln!("soft-dirty unsupported on this kernel, skipped: {armed}");
        return;
    }
    let ptr = tool(&state, "read_memory", json!({ "addr": "g_m", "len": 8 })).await;
    let m = u64::from_le_bytes(
        hex::decode(text(&ptr["data_hex"])).unwrap()[..8]
            .try_into()
            .unwrap(),
    );
    let ro_page = m + PAGE;
    let addr_of = |v: &Value| v["addr"].as_u64().unwrap();
    let victim = addr_of(&tool(&state, "lookup_symbol", json!({ "query": "victim" })).await);
    let hot = addr_of(&tool(&state, "lookup_symbol", json!({ "query": "hot" })).await);
    let victim_page = victim / PAGE * PAGE;
    tool(
        &state,
        "write_memory",
        json!({ "addr": ro_page + 100, "data": "2222" }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "victim" })).await;
    tool(
        &state,
        "set_breakpoint",
        json!({ "addr": "hot", "condition": "0" }),
    )
    .await;
    let recorded: Vec<u64> = crate::memory::dirty::with_petard_pages(pid, |pages| {
        pages
            .map(|p| p.keys().copied().collect())
            .unwrap_or_default()
    });
    // checkpoint(2), past 50 auto-resumed hits on hot, then checkpoint(3).
    for _ in 0..2 {
        let stop = tool(&state, "continue", json!({})).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    }
    let report = tool(&state, "dirty_pages", json!({})).await;
    for (what, addr) in [("read-only page", ro_page + 100), ("victim's code", victim)] {
        assert!(
            range_at(&report, addr).is_none(),
            "{what} at 0x{addr:x} is Petard's, not the program's: {report}"
        );
    }
    assert!(
        report["petard_only_pages"].as_u64().unwrap() >= 2,
        "{report}"
    );
    for page in [ro_page, victim_page, hot / PAGE * PAGE] {
        assert!(
            recorded.contains(&page),
            "page 0x{page:x} recorded: {recorded:x?}"
        );
    }
}

fn ranges_of(report: &Value) -> Vec<(u64, u64)> {
    let parse = |v: &Value| u64::from_str_radix(text(v).trim_start_matches("0x"), 16).unwrap();
    report["regions"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|r| r["ranges"].as_array().unwrap().iter())
        .map(|r| (parse(&r["start_hex"]), parse(&r["end_hex"])))
        .collect()
}

/// #878: with `dirty_pages` armed, a plant pass into a guarded page folds the soft-dirty
/// bits into the arm's record and clears them. The report after it reads as one made
/// without the clear: the mappings new since the arm stay new (the clear unflagged them),
/// and the program's writes before the clear stay written, also after the agent writes
/// on those pages (their bits were clear when Petard wrote).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dirty_pages_report_survives_a_plant_clear_while_armed() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("dirty-pages-fold", "fresh", NEW_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": root.join("fresh"), "stop_at_exit": "never" }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let armed = tool(&state, "dirty_pages", json!({ "arm": true })).await;
    if armed["supported"] == false {
        eprintln!("SKIP: soft-dirty unsupported here: {}", armed["reason"]);
        return;
    }
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");

    // A breakpoint in a person's no_agent_write range: the plant pass of the resume to
    // checkpoint 3 copies its page and clears the bits.
    let main = tool(&state, "lookup_symbol", json!({ "query": "main" })).await["addr"]
        .as_u64()
        .unwrap();
    super::guards::human_guard(&state, "main", pid, main, 16, "no_agent_write", None).await;
    tool(&state, "set_breakpoint", json!({ "addr": main })).await;
    let clears = crate::debug::int3_soft_dirty_clears();
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let regs = tool(&state, "get_regs", json!({})).await;
    assert_eq!(regs["regs"]["rdi"].as_i64(), Some(3), "{stop}");
    assert_eq!(
        crate::debug::int3_soft_dirty_clears() - clears,
        1,
        "the plant pass cleared the bits once"
    );

    let m1 = ptr_at(&state, json!("g_m1")).await;
    let m2 = ptr_at(&state, json!("g_m2")).await;
    let report = tool(&state, "dirty_pages", json!({})).await;
    for (name, base) in [("m1", m1), ("m2", m2)] {
        for p in 0..8 {
            assert!(
                range_at(&report, base + p * PAGE).is_none(),
                "{name} page {p} reported written: {report}"
            );
        }
    }
    let new_rows = report["new_or_grown_since_arm"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let in_new = new_rows.iter().find(|r| {
        r["ranges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| hex_of(&g["start_hex"]) <= m2 && m2 < hex_of(&g["end_hex"]))
    });
    let row = in_new.unwrap_or_else(|| panic!("m2 page 0 not listed as new: {report}"));
    assert_eq!(row["change"], "new", "{report}");
    let written = report["total_pages"].as_u64().unwrap();
    assert!(written < 64, "{written} pages written: {report}");
    let g_x = tool(&state, "lookup_symbol", json!({ "query": "g_x" })).await["addr"]
        .as_u64()
        .unwrap();
    assert!(range_at(&report, g_x).is_some(), "g_x: {report}");
    let g_old = tool(&state, "lookup_symbol", json!({ "query": "g_old" })).await["addr"]
        .as_u64()
        .unwrap();
    let mut old = Vec::new();
    for i in 0..3u64 {
        let page7 = ptr_at(&state, json!(g_old + 8 * i)).await + 7 * PAGE;
        let row = range_at(&report, page7).unwrap_or_else(|| panic!("old {i}: {report}"));
        assert!(row.get("also_petard").is_none(), "{report}");
        old.push(page7);
    }
    // The agent writes on each: the program's write before the clear still counts.
    for &page7 in &old {
        tool(
            &state,
            "write_memory",
            json!({ "addr": page7 + 200, "data": "09" }),
        )
        .await;
    }
    let after = tool(&state, "dirty_pages", json!({})).await;
    for &page7 in &old {
        let row = range_at(&after, page7)
            .unwrap_or_else(|| panic!("0x{page7:x} vanished after Petard's write: {after}"));
        assert_eq!(row["also_petard"], true, "{after}");
    }
    assert!(after.get("petard_only_pages").is_none(), "{after}");
    let _ = call_tool("reset", json!({}), &state).await;
}

/// `big` (300 MiB, over the arm's scan cap), `huge` (17 GiB, `MAP_NORESERVE`, over the
/// pagemap method's 16 GiB cap) and `small` (8 pages between `PROT_NONE` pages, so a
/// mapping made there never merges with a neighbour), each written once before
/// checkpoint 1; after it, `big` page 1, `huge` 16 pages before its end and `small` page
/// 2. At checkpoint 2 the test plants a guarded breakpoint on `f0`, called next. Then
/// `big` shrinks to 100 MiB, `huge` to its last 64 MiB, and `small` is unmapped and
/// mapped anew (untouched); checkpoint 3.
const SHRINK_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <sys/mman.h>
#define PG 4096UL
#define MB (1024UL * 1024)
#define GB (1024UL * MB)
#define RW (PROT_READ | PROT_WRITE)
char *g_big, *g_huge, *g_small;
__attribute__((noinline)) void checkpoint(int n) { __asm__ volatile("" : : "r"(n) : "memory"); }
__attribute__((noinline, aligned(4096))) int f0(int n) { return n + 1; }
int main(void) {
    g_big = mmap(0, 300 * MB, RW, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    g_huge = mmap(0, 17 * GB, RW, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    char *m = mmap(0, 10 * PG, RW, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (g_big == MAP_FAILED || g_huge == MAP_FAILED || m == MAP_FAILED) return 2;
    mprotect(m, PG, PROT_NONE);
    mprotect(m + 9 * PG, PG, PROT_NONE);
    g_small = m + PG;
    g_big[0] = 9;
    g_huge[0] = 9;
    g_small[0] = 9;
    checkpoint(1);
    g_big[PG] = 1;
    g_huge[17 * GB - 16 * PG] = 1;
    g_small[2 * PG] = 1;
    checkpoint(2);
    f0(1);
    munmap(g_big + 100 * MB, 200 * MB);
    munmap(g_huge, 17 * GB - 64 * MB);
    munmap(g_small, 8 * PG);
    mmap(g_small, 8 * PG, RW, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    checkpoint(3);
    return 0;
}
"#;

/// #878 (from #912's testing): the plant pass's clear wipes the bits of every mapping,
/// so the fold before it reads every mapping. `big`, over the arm's 256 MiB scan cap,
/// then shrinks under it: its write since the arm is still reported (before: folded
/// only with `include_large`, so lost). `huge`'s part past the pagemap method's 16 GiB
/// cap is cleared unread: what is left of it after a shrink lists its present page as
/// written (`fold_unread_pages`). The new `small` mapping at the old one's addresses
/// takes nothing of the old one's fold (before: listed as new or grown). Both methods.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dirty_pages_fold_covers_every_mapping_and_follows_it() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("dirty-pages-shrink", "shrink", SHRINK_FIXTURE).await;
    for method in ["auto", "pagemap"] {
        let launched = tool(
            &state,
            "launch",
            json!({ "binary": root.join("shrink"), "stop_at_exit": "never" }),
        )
        .await;
        let pid = launched["pid"].as_i64().unwrap();
        tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
        let stop = tool(&state, "continue", json!({})).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
        let armed = tool(
            &state,
            "dirty_pages",
            json!({ "arm": true, "method": method }),
        )
        .await;
        if armed["supported"] == false {
            eprintln!("SKIP: soft-dirty unsupported here: {}", armed["reason"]);
            return;
        }
        let stop = tool(&state, "continue", json!({})).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
        let (big, huge, small) = (
            ptr_at(&state, json!("g_big")).await,
            ptr_at(&state, json!("g_huge")).await,
            ptr_at(&state, json!("g_small")).await,
        );
        let f0 = tool(&state, "lookup_symbol", json!({ "query": "f0" })).await["addr"]
            .as_u64()
            .unwrap();
        let key = format!("f0-{method}");
        super::guards::human_guard(&state, &key, pid, f0, 16, "no_agent_write", None).await;
        tool(&state, "set_breakpoint", json!({ "addr": f0 })).await;
        let clears = crate::debug::int3_soft_dirty_clears();
        let stop = tool(&state, "continue", json!({})).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "breakpoint",
            "{method}: {stop}"
        );
        assert_eq!(
            crate::debug::int3_soft_dirty_clears() - clears,
            1,
            "{method}: the plant pass folded and cleared the bits"
        );
        let stop = tool(&state, "continue", json!({})).await;
        let regs = tool(&state, "get_regs", json!({})).await;
        assert_eq!(regs["regs"]["rdi"].as_i64(), Some(3), "{method}: {stop}");

        let report = tool(&state, "dirty_pages", json!({})).await;
        let gb = 1u64 << 30;
        let written = |addr: u64| range_at(&report, addr).is_some();
        assert!(written(big + PAGE), "{method}: big page 1 lost: {report}");
        assert!(
            !written(big),
            "{method}: big page 0 (before the arm): {report}"
        );
        assert!(!written(big + 2 * PAGE), "{method}: big page 2: {report}");
        let tail = huge + 17 * gb - 16 * PAGE;
        assert!(written(tail), "{method}: huge's late page lost: {report}");
        assert!(
            !written(tail + PAGE),
            "{method}: huge's next page: {report}"
        );
        if armed["method"] == "pagemap" {
            assert!(
                report["fold_unread_pages"].as_u64() >= Some(1),
                "{method}: {report}"
            );
        } else {
            assert!(report.get("fold_unread_pages").is_none(), "{report}");
        }
        let listed_new = report["new_or_grown_since_arm"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|r| r["ranges"].as_array().into_iter().flatten())
            .any(|g| {
                hex_of(&g["start_hex"]) <= small + 2 * PAGE
                    && small + 2 * PAGE < hex_of(&g["end_hex"])
            });
        assert!(
            !written(small + 2 * PAGE) && !listed_new,
            "{method}: the new small mapping took the old one's fold: {report}"
        );
        let _ = call_tool("reset", json!({}), &state).await;
    }
}

/// `res`, a 20 GiB `PROT_NONE` reservation (as ASan, Go and V8 make) that holds no
/// page, and `w`, 8 pages written once before checkpoint 1 and on page 1 after it, then
/// made `PROT_NONE`; both at fixed addresses far from any other mapping, so neither
/// merges with a neighbour. At checkpoint 2 the test plants a guarded breakpoint on
/// `f0`, called next. Then both are made writable again, and `res` is read (not
/// written) at 1 GiB and 18 GiB; checkpoint 3.
const RESERVE_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <sys/mman.h>
#define PG 4096UL
#define GB (1024UL * 1024 * 1024)
#define RW (PROT_READ | PROT_WRITE)
#define FLAGS (MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE | MAP_FIXED_NOREPLACE)
char *g_res, *g_w;
volatile char g_sink;
__attribute__((noinline)) void checkpoint(int n) { __asm__ volatile("" : : "r"(n) : "memory"); }
__attribute__((noinline, aligned(4096))) int f0(int n) { return n + 1; }
int main(void) {
    g_res = mmap((void *)0x300000000000UL, 20 * GB, PROT_NONE, FLAGS, -1, 0);
    g_w = mmap((void *)0x340000000000UL, 8 * PG, RW, FLAGS, -1, 0);
    if (g_res == MAP_FAILED || g_w == MAP_FAILED) return 2;
    g_w[0] = 9;
    checkpoint(1);
    g_w[PG] = 1;
    mprotect(g_w, 8 * PG, PROT_NONE);
    checkpoint(2);
    f0(1);
    mprotect(g_w, 8 * PG, RW);
    mprotect(g_res, 20 * GB, RW);
    g_sink = ((volatile char *)g_res)[GB];
    g_sink = ((volatile char *)g_res)[18 * GB];
    checkpoint(3);
    return 0;
}
"#;

/// #878: the fold before a plant pass's clear reads no bit of an anonymous mapping that
/// holds no page, so a large `PROT_NONE` reservation costs nothing with the pagemap
/// method (before: its first 16 GiB read page by page, the rest marked unread). Its
/// pages read after the clear are not written (before: the present one past 16 GiB was
/// counted as written, `fold_unread_pages`). A page written before it was made
/// `PROT_NONE` is still held, so still read and still reported: the skip is by held
/// pages, not by protection. Both fold methods.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dirty_pages_fold_skips_reservations_that_hold_no_page() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("dirty-pages-reserve", "reserve", RESERVE_FIXTURE).await;
    for method in ["pagemap", "auto"] {
        let launched = tool(
            &state,
            "launch",
            json!({ "binary": root.join("reserve"), "stop_at_exit": "never" }),
        )
        .await;
        let pid = launched["pid"].as_i64().unwrap();
        tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
        let stop = tool(&state, "continue", json!({})).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
        let armed = tool(
            &state,
            "dirty_pages",
            json!({ "arm": true, "method": method, "include_large": true }),
        )
        .await;
        if armed["supported"] == false {
            eprintln!("SKIP: soft-dirty unsupported here: {}", armed["reason"]);
            return;
        }
        let stop = tool(&state, "continue", json!({})).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
        let (res, w) = (
            ptr_at(&state, json!("g_res")).await,
            ptr_at(&state, json!("g_w")).await,
        );
        let f0 = tool(&state, "lookup_symbol", json!({ "query": "f0" })).await["addr"]
            .as_u64()
            .unwrap();
        let key = format!("f0-{method}");
        super::guards::human_guard(&state, &key, pid, f0, 16, "no_agent_write", None).await;
        tool(&state, "set_breakpoint", json!({ "addr": f0 })).await;
        let clears = crate::debug::int3_soft_dirty_clears();
        let stop = tool(&state, "continue", json!({})).await;
        assert_eq!(
            stop["stop_reason"]["kind"], "breakpoint",
            "{method}: {stop}"
        );
        assert_eq!(
            crate::debug::int3_soft_dirty_clears() - clears,
            1,
            "{method}: the plant pass folded and cleared the bits"
        );
        let stop = tool(&state, "continue", json!({})).await;
        let regs = tool(&state, "get_regs", json!({})).await;
        assert_eq!(regs["regs"]["rdi"].as_i64(), Some(3), "{method}: {stop}");

        let gb = 1u64 << 30;
        // Read with PAGEMAP_SCAN where the kernel has it: the pagemap method's report
        // stops at 16 GiB, short of `res`'s page at 18 GiB.
        let report =
            match call_tool("dirty_pages", json!({ "method": "pagemap_scan" }), &state).await {
                Ok(r) => r,
                Err(_) => tool(&state, "dirty_pages", json!({})).await,
            };
        let written = |addr: u64| range_at(&report, addr).is_some();
        assert!(written(w + PAGE), "{method}: w page 1 lost: {report}");
        assert!(!written(w), "{method}: w page 0 (before the arm): {report}");
        assert!(!written(w + 2 * PAGE), "{method}: w page 2: {report}");
        for at in [gb, 18 * gb] {
            assert!(
                !written(res + at),
                "{method}: res page at {} GiB only read: {report}",
                at / gb
            );
        }
        assert!(
            report.get("fold_unread_pages").is_none(),
            "{method}: nothing of res was unread: {report}"
        );
        let _ = call_tool("reset", json!({}), &state).await;
    }
}

/// The range row holding `addr`.
fn range_at(report: &Value, addr: u64) -> Option<Value> {
    let parse = |v: &Value| u64::from_str_radix(text(v).trim_start_matches("0x"), 16).unwrap();
    report["regions"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|r| r["ranges"].as_array().unwrap().iter())
        .find(|r| parse(&r["start_hex"]) <= addr && addr < parse(&r["end_hex"]))
        .cloned()
}

/// Arm at one stop, continue over a call that writes one heap object and one global:
/// the report lists the heap page and the `.data` page naming `g_state`, with byte diffs;
/// a page only Petard wrote is left out and a page both wrote is `also_petard`; the
/// pagemap fallback finds the same pages as the method `auto` picked; a re-arm starts
/// clean; after the exit the report says the target is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dirty_pages_finds_heap_and_global_writes_of_one_call() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("dirty-pages");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("dirty.c"), DIRTY_FIXTURE).unwrap();
    let status = std::process::Command::new("gcc")
        .args(["-O0", "-g", "-o", "dirty", "dirty.c"])
        .current_dir(&root)
        .status()
        .expect("gcc available (run in the Docker test container)");
    assert!(status.success());
    let state = Arc::new(Mutex::new(AppState::new(workspace, base.join("review"))));
    tool(
        &state,
        "launch",
        json!({ "binary": root.join("dirty"), "stop_at_exit": "never" }),
    )
    .await;
    tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");

    // Not armed yet.
    let err = call_tool("dirty_pages", json!({}), &state)
        .await
        .expect_err("not armed");
    assert!(err.to_string().contains("not armed"), "{err:#}");

    let armed = tool(&state, "dirty_pages", json!({ "arm": true, "diff": true })).await;
    if armed["supported"] == false {
        eprintln!("soft-dirty unsupported on this kernel, skipped: {armed}");
        return;
    }
    assert_eq!(armed["armed"], true, "{armed}");
    let method = text(&armed["method"]).to_string();
    assert!(method == "pagemap" || method == "pagemap_scan", "{armed}");
    assert!(armed["diff_copy"]["bytes"].as_u64().unwrap() > 0, "{armed}");

    let addr_of = |v: &Value| v["addr"].as_u64().unwrap();
    let g_state = addr_of(&tool(&state, "lookup_symbol", json!({ "query": "g_state" })).await);
    let g_quiet = addr_of(&tool(&state, "lookup_symbol", json!({ "query": "g_quiet" })).await);
    let ptr = tool(&state, "read_memory", json!({ "addr": "g_obj", "len": 8 })).await;
    let obj = u64::from_le_bytes(
        hex::decode(text(&ptr["data_hex"])).unwrap()[..8]
            .try_into()
            .unwrap(),
    );
    // Petard alone writes a .bss page the program never touches, and the heap object's
    // first field, on the page the program writes too.
    let quiet_page = (g_quiet + PAGE) / PAGE * PAGE;
    tool(
        &state,
        "write_memory",
        json!({ "addr": quiet_page + 16, "data": "ff" }),
    )
    .await;
    tool(&state, "write_memory", json!({ "addr": obj, "data": "01" })).await;

    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let report = tool(&state, "dirty_pages", json!({})).await;
    assert_eq!(report["method"], method.as_str(), "{report}");

    let heap = range_at(&report, obj).unwrap_or_else(|| panic!("heap page missing: {report}"));
    assert_eq!(heap["class"], "heap", "{report}");
    assert_eq!(heap["also_petard"], true, "{report}");
    let data =
        range_at(&report, g_state).unwrap_or_else(|| panic!("g_state page missing: {report}"));
    assert_eq!(data["class"], "module", "{report}");
    assert!(
        data["sections"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s == ".data"),
        "{report}"
    );
    assert!(
        data["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s == "g_state"),
        "{report}"
    );
    assert!(data.get("also_petard").is_none(), "{report}");
    assert!(
        range_at(&report, quiet_page).is_none(),
        "the page only Petard wrote is left out: {report}"
    );
    assert!(
        report["petard_only_pages"].as_u64().unwrap() >= 1,
        "{report}"
    );
    assert!(report["total_pages"].as_u64().unwrap() >= 2, "{report}");

    // Byte diffs against the arm-time copy.
    let diff = report["diff"].as_array().expect("diff rows");
    let row_at = |addr: u64| {
        diff.iter()
            .find(|r| r["addr_hex"] == format!("0x{addr:x}"))
            .unwrap_or_else(|| panic!("no diff row at 0x{addr:x}: {report}"))
    };
    let state_row = row_at(g_state);
    assert_eq!(state_row["old_hex"], "07", "{state_row}");
    assert_eq!(state_row["new_hex"], "63", "{state_row}");
    let field = row_at(obj + 24);
    assert_eq!(field["new_hex"], "2a", "{field}");
    // Petard's own byte shows too: it is written memory.
    assert_eq!(row_at(obj)["new_hex"], "01");

    // The pagemap fallback reads the same pages.
    let fallback = tool(
        &state,
        "dirty_pages",
        json!({ "method": "pagemap", "diff": false }),
    )
    .await;
    assert_eq!(fallback["method"], "pagemap");
    assert_eq!(ranges_of(&fallback), ranges_of(&report), "{fallback}");
    assert!(fallback.get("diff").is_none());

    // A re-arm starts a clean interval: nothing ran since.
    let rearmed = tool(&state, "dirty_pages", json!({ "rearm": true })).await;
    assert!(rearmed["rearmed"].as_u64().unwrap() > report["since_epoch"].as_u64().unwrap());
    let empty = tool(&state, "dirty_pages", json!({})).await;
    assert_eq!(empty["total_pages"], 0, "{empty}");

    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "exited", "{stop}");
    let err = call_tool("dirty_pages", json!({}), &state)
        .await
        .expect_err("target exited");
    assert!(err.to_string().contains("exited"), "{err:#}");
}

/// After the arm: one mmap left untouched, one written on page 0 only, two threads run
/// and joined, `sbrk` growth, and one write to a `.data` global. Before the arm: three
/// 8-page mappings between guard pages, whose page 7 the program writes after it. Then
/// checkpoints 2 and 3, with nothing written in between.
const NEW_FIXTURE: &str = r#"#include <pthread.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
int g_x = 1;
char *g_m1, *g_m2, *g_old[3];
__attribute__((noinline)) void checkpoint(int n) { __asm__ volatile("" ::: "memory"); }
static void *work(void *a) {
    volatile char buf[256];
    memset((char *)buf, 1, sizeof buf);
    return a;
}
int main(void) {
    for (int i = 0; i < 3; i++) {
        /* Guard pages on both sides: a later mmap never merges into it. */
        char *m = mmap(0, 10 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        mprotect(m, 4096, PROT_NONE);
        mprotect(m + 9 * 4096, 4096, PROT_NONE);
        g_old[i] = m + 4096;
        memset(g_old[i], 0, 8 * 4096);
    }
    checkpoint(1);
    g_m1 = mmap(0, 8 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    g_m2 = mmap(0, 8 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    g_m2[0] = 7;
    pthread_t t[2];
    for (int i = 0; i < 2; i++) pthread_create(&t[i], 0, work, 0);
    for (int i = 0; i < 2; i++) pthread_join(t[i], 0);
    sbrk(64 * 4096);
    for (int i = 0; i < 3; i++) g_old[i][7 * 4096] = 5;
    g_x = 2;
    checkpoint(2);
    checkpoint(3);
    return 0;
}
"#;

async fn ptr_at(state: &Arc<Mutex<AppState>>, addr: Value) -> u64 {
    let read = tool(state, "read_memory", json!({ "addr": addr, "len": 8 })).await;
    let bytes = hex::decode(text(&read["data_hex"])).unwrap();
    u64::from_le_bytes(bytes.try_into().unwrap())
}

fn hex_of(v: &Value) -> u64 {
    u64::from_str_radix(text(v).trim_start_matches("0x"), 16).unwrap()
}

/// #841: a mapping created or grown since the arm is flagged soft-dirty whole by the
/// kernel. Its missing pages are never reported, its present ones are listed apart as
/// `new_or_grown_since_arm` (not written), and thread stacks and `sbrk` growth do not
/// swamp the report; real writes (`g_x`, page 7 of each older mapping) still are. Then
/// the agent writes one byte on each page 7 the program wrote: the pages stay, as
/// `also_petard`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dirty_pages_new_mappings_are_not_written_and_petard_cannot_hide_a_write() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("dirty-pages-new", "fresh", NEW_FIXTURE).await;
    let launched = tool(
        &state,
        "launch",
        json!({ "binary": root.join("fresh"), "stop_at_exit": "never" }),
    )
    .await;
    let pid = launched["pid"].as_i64().unwrap() as i32;
    tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let armed = tool(&state, "dirty_pages", json!({ "arm": true })).await;
    if armed["supported"] == false {
        eprintln!("SKIP: soft-dirty unsupported here: {}", armed["reason"]);
        return;
    }
    let stop = tool(&state, "continue", json!({})).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");

    let m1 = ptr_at(&state, json!("g_m1")).await;
    let m2 = ptr_at(&state, json!("g_m2")).await;
    let report = tool(&state, "dirty_pages", json!({})).await;
    // Nothing of either new mapping counts as written.
    for (name, base) in [("m1", m1), ("m2", m2)] {
        for p in 0..8 {
            assert!(
                range_at(&report, base + p * PAGE).is_none(),
                "{name} page {p} reported written: {report}"
            );
        }
    }
    // m1 was never touched: nothing of it at all; m2 is new with its one present page.
    let new_rows = report["new_or_grown_since_arm"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let in_new = |addr: u64| {
        new_rows.iter().find(|r| {
            r["ranges"]
                .as_array()
                .unwrap()
                .iter()
                .any(|g| hex_of(&g["start_hex"]) <= addr && addr < hex_of(&g["end_hex"]))
        })
    };
    for p in 0..8 {
        assert!(in_new(m1 + p * PAGE).is_none(), "m1 page {p}: {report}");
    }
    let row = in_new(m2).unwrap_or_else(|| panic!("m2 page 0 not listed as new: {report}"));
    assert_eq!(row["change"], "new", "{report}");
    for p in 1..8 {
        assert!(in_new(m2 + p * PAGE).is_none(), "m2 page {p}: {report}");
    }
    // Thread stacks and the heap growth stay small: nowhere near 2 x 2048 pages.
    let written = report["total_pages"].as_u64().unwrap();
    let fresh = report["new_or_grown_pages"].as_u64().unwrap_or(0);
    assert!(written < 64, "{written} pages written: {report}");
    assert!(fresh < 256, "{fresh} new or grown pages: {report}");
    // The program's real writes are there.
    let g_x = tool(&state, "lookup_symbol", json!({ "query": "g_x" })).await["addr"]
        .as_u64()
        .unwrap();
    assert!(range_at(&report, g_x).is_some(), "g_x: {report}");
    let mut old = Vec::new();
    for i in 0..3u64 {
        let g_old = tool(&state, "lookup_symbol", json!({ "query": "g_old" })).await["addr"]
            .as_u64()
            .unwrap();
        let base = ptr_at(&state, json!(g_old + 8 * i)).await;
        let page7 = base + 7 * PAGE;
        let row = range_at(&report, page7).unwrap_or_else(|| panic!("old {i}: {report}"));
        assert!(row.get("also_petard").is_none(), "{report}");
        old.push(page7);
    }

    // The agent writes one byte on each: still written, by both.
    for &page7 in &old {
        tool(
            &state,
            "write_memory",
            json!({ "addr": page7 + 200, "data": "09" }),
        )
        .await;
    }
    let after = tool(&state, "dirty_pages", json!({})).await;
    for &page7 in &old {
        let row = range_at(&after, page7)
            .unwrap_or_else(|| panic!("0x{page7:x} vanished after Petard's write: {after}"));
        assert_eq!(row["also_petard"], true, "{after}");
    }
    assert!(after.get("petard_only_pages").is_none(), "{after}");

    // Detach: the arm goes, and the call says detached, not exited.
    tool(&state, "detach", json!({})).await;
    let err = call_tool("dirty_pages", json!({}), &state)
        .await
        .expect_err("no live target");
    assert!(format!("{err:#}").contains("detached"), "{err:#}");
    // The detached program is still this test's child: kill and reap it, so no zombie
    // is left for the reap tests in `surface`.
    unsafe {
        libc::kill(pid, libc::SIGKILL);
        libc::waitpid(pid, std::ptr::null_mut(), 0);
    }
}

/// Six page-aligned arrays set to 7 before the arm. After the arm the program writes
/// `g_p4`; Petard then writes `[0]` of each; the program then rewrites Petard's bytes in
/// `g_p1` (`+= 1`) and `g_p6` (a new value), and other bytes of `g_p2`.
const ONTO_FIXTURE: &str = r#"__attribute__((aligned(4096))) volatile int g_p1[1024];
__attribute__((aligned(4096))) volatile int g_p2[1024];
__attribute__((aligned(4096))) volatile int g_p3[1024];
__attribute__((aligned(4096))) volatile int g_p4[1024];
__attribute__((aligned(4096))) volatile int g_p5[1024];
__attribute__((aligned(4096))) volatile int g_p6[1024];

__attribute__((noinline)) void checkpoint(int n) { __asm__ volatile("" ::: "memory"); }

int main(void) {
    for (int i = 0; i < 1024; i++) {
        g_p1[i] = g_p2[i] = g_p3[i] = g_p4[i] = g_p5[i] = g_p6[i] = 7;
    }
    checkpoint(1);
    g_p4[100] = 8;
    checkpoint(2);
    g_p1[0] += 1;
    g_p2[100] = 9;
    g_p6[0] = 1234;
    checkpoint(3);
    return 0;
}
"#;

/// The tester's repro for e41ca61 (#841): a program write onto the very bytes Petard
/// wrote (`g_p1[0] += 1` over Petard's 42, `g_p6[0] = 1234`) was dropped as Petard-only.
/// Those pages are listed `also_petard`, as are `g_p2` (the program wrote other bytes)
/// and `g_p4` (written before Petard's); only `g_p3` and `g_p5` are Petard's alone. The
/// same with `diff: true`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dirty_pages_keeps_a_program_write_onto_petards_bytes() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("dirty-pages-onto", "onto", ONTO_FIXTURE).await;
    for diff in [false, true] {
        let launched = tool(
            &state,
            "launch",
            json!({ "binary": root.join("onto"), "stop_at_exit": "never" }),
        )
        .await;
        assert!(launched["pid"].as_i64().is_some(), "{launched}");
        let bp = tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
        let stop = tool(&state, "continue", json!({})).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
        let armed = tool(&state, "dirty_pages", json!({ "arm": true, "diff": diff })).await;
        if armed["supported"] == false {
            eprintln!("SKIP: soft-dirty unsupported here: {}", armed["reason"]);
            return;
        }
        let mut at = std::collections::BTreeMap::new();
        for name in ["g_p1", "g_p2", "g_p3", "g_p4", "g_p5", "g_p6"] {
            let found = tool(&state, "lookup_symbol", json!({ "query": name })).await;
            at.insert(name, found["addr"].as_u64().unwrap());
        }
        let stop = tool(&state, "continue", json!({})).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
        for addr in at.values() {
            tool(
                &state,
                "write_memory",
                json!({ "addr": addr, "data": "2a000000" }),
            )
            .await;
        }
        let stop = tool(&state, "continue", json!({})).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
        let report = tool(&state, "dirty_pages", json!({})).await;
        for name in ["g_p1", "g_p2", "g_p4", "g_p6"] {
            let row = range_at(&report, at[name])
                .unwrap_or_else(|| panic!("diff {diff}: {name} dropped: {report}"));
            assert_eq!(row["also_petard"], true, "diff {diff}: {name}: {report}");
        }
        for name in ["g_p3", "g_p5"] {
            assert!(
                range_at(&report, at[name]).is_none(),
                "diff {diff}: {name} is Petard's alone: {report}"
            );
        }
        assert_eq!(report["petard_only_pages"], 2, "diff {diff}: {report}");
        assert!(report.get("petard_unknown_pages").is_none(), "{report}");
        tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
        let exit = tool(&state, "continue", json!({})).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    }
}

/// Three page-aligned arrays set to 7 before the arm. Between two Petard writes to the
/// same page, the program overwrites Petard's byte in `g_a` and other bytes of `g_b`.
const COVER_FIXTURE: &str = r#"__attribute__((aligned(4096))) volatile int g_a[1024];
__attribute__((aligned(4096))) volatile int g_b[1024];
__attribute__((aligned(4096))) volatile int g_c[1024];

__attribute__((noinline)) void checkpoint(int n) { __asm__ volatile("" ::: "memory"); }

int main(void) {
    for (int i = 0; i < 1024; i++) {
        g_a[i] = g_b[i] = g_c[i] = 7;
    }
    checkpoint(1);
    g_a[0] = 100;
    g_b[100] = 9;
    checkpoint(2);
    return 0;
}
"#;

/// The tester's repros for be1cc1dd (#841): a program write that a later Petard write to
/// the same page covers was dropped, and the page counted as Petard's alone.
/// - A: Petard writes `g_a[0]`, the program writes `g_a[0]`, Petard writes it again.
/// - B: Petard writes `g_b[0]`, the program writes `g_b[100]`, Petard restores it to 7.
///
/// Both pages are listed `also_petard`; `g_c`, written twice by Petard alone, is not.
/// The same with `diff: true`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dirty_pages_keeps_a_program_write_a_later_petard_write_covers() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, root) = pthread_state("dirty-pages-cover", "cover", COVER_FIXTURE).await;
    for diff in [false, true] {
        let launched = tool(
            &state,
            "launch",
            json!({ "binary": root.join("cover"), "stop_at_exit": "never" }),
        )
        .await;
        assert!(launched["pid"].as_i64().is_some(), "{launched}");
        let bp = tool(&state, "set_breakpoint", json!({ "addr": "checkpoint" })).await;
        let stop = tool(&state, "continue", json!({})).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
        let armed = tool(&state, "dirty_pages", json!({ "arm": true, "diff": diff })).await;
        if armed["supported"] == false {
            eprintln!("SKIP: soft-dirty unsupported here: {}", armed["reason"]);
            return;
        }
        let mut at = std::collections::BTreeMap::new();
        for name in ["g_a", "g_b", "g_c"] {
            let found = tool(&state, "lookup_symbol", json!({ "query": name })).await;
            let addr = found["addr"].as_u64().unwrap();
            at.insert(name, addr);
            tool(
                &state,
                "write_memory",
                json!({ "addr": addr, "data": "2a000000" }),
            )
            .await;
        }
        let stop = tool(&state, "continue", json!({})).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
        for (addr, data) in [
            (at["g_a"], "2a000000"),
            (at["g_b"] + 400, "07000000"),
            (at["g_c"], "2b000000"),
        ] {
            tool(
                &state,
                "write_memory",
                json!({ "addr": addr, "data": data }),
            )
            .await;
        }
        let report = tool(&state, "dirty_pages", json!({})).await;
        for name in ["g_a", "g_b"] {
            let row = range_at(&report, at[name])
                .unwrap_or_else(|| panic!("diff {diff}: {name} dropped: {report}"));
            assert_eq!(row["also_petard"], true, "diff {diff}: {name}: {report}");
        }
        assert!(
            range_at(&report, at["g_c"]).is_none(),
            "diff {diff}: g_c is Petard's alone: {report}"
        );
        assert_eq!(report["petard_only_pages"], 1, "diff {diff}: {report}");
        tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
        let exit = tool(&state, "continue", json!({})).await;
        assert_eq!(exit["stop_reason"]["kind"], "exited", "{exit}");
    }
}
