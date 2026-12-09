// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `maps` filters and paging (#670) on a live target with 2000 small mappings.

use super::*;

/// 2000 one-page anonymous regions, one page apart, from `g_base`: every fourth is
/// `r-xp`, the rest `rw-p`.
const MANY_MAPS_FIXTURE: &str = r#"#include <sys/mman.h>
#include <unistd.h>
unsigned long g_base;
__attribute__((noinline)) void park(void) {
    __asm__ volatile("" ::: "memory");
}
int main(void) {
    const unsigned long page = 4096, n = 2000;
    char *base = mmap(NULL, 2 * n * page, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (base == MAP_FAILED) return 1;
    for (unsigned long i = 0; i < n; i++) {
        munmap(base + (2 * i + 1) * page, page);
        if (i % 4 == 0) mprotect(base + 2 * i * page, page, PROT_READ | PROT_EXEC);
    }
    g_base = (unsigned long)base;
    park();
    return 0;
}
"#;

const PAGE: u64 = 4096;
const REGIONS: u64 = 2000;

fn starts(out: &Value) -> Vec<u64> {
    out["maps"]
        .as_array()
        .unwrap_or_else(|| panic!("maps: {out}"))
        .iter()
        .map(|r| r["start"].as_u64().unwrap())
        .collect()
}

/// Every page of `maps` with `args`, following `next_addr_hex`: the row starts in
/// order, and the page count. Each page's `total` must be `total`.
async fn page_all(state: &Arc<Mutex<AppState>>, mut args: Value, total: u64) -> (Vec<u64>, usize) {
    let limit = args["limit"].as_u64().unwrap() as usize;
    let (mut seen, mut pages) = (Vec::new(), 0);
    loop {
        let out = tool(state, "maps", args.clone()).await;
        assert_eq!(out["total"], total, "{args}: {out}");
        let rows = starts(&out);
        assert!(rows.len() <= limit, "{args}: {out}");
        seen.extend(rows);
        pages += 1;
        match out.get("next_addr_hex") {
            Some(next) => args["from"] = next.clone(),
            None => break,
        }
    }
    (seen, pages)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn maps_filters_and_pages_2000_regions() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-maps-filters", "mapsfix", MANY_MAPS_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "mapsfix" })).await;
    tool(&state, "set_breakpoint", json!({ "addr": "park" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let base = read_u64_at(&state, "g_base").await;
    let ours: Vec<u64> = (0..REGIONS).map(|i| base + 2 * i * PAGE).collect();
    let in_ours = |s: &u64| (base..base + 2 * REGIONS * PAGE).contains(s);

    // No arguments: every row, and total says how many.
    let all = tool(&state, "maps", json!({})).await;
    let all_starts = starts(&all);
    let total = all["total"].as_u64().unwrap();
    assert_eq!(all_starts.len() as u64, total, "{all}");
    assert!(total > REGIONS, "{total}");
    assert!(all.get("next_addr_hex").is_none());
    let mine: Vec<u64> = all_starts.iter().copied().filter(in_ours).collect();
    assert_eq!(mine, ours, "2000 separate regions");

    // Paging the whole map in small pages sees every row once, in order.
    let (seen, pages) = page_all(&state, json!({ "limit": 97 }), total).await;
    assert_eq!(seen, all_starts);
    assert_eq!(pages, (total as usize).div_ceil(97));

    // perms: substring of the column.
    let rx = tool(&state, "maps", json!({ "perms": "r-x" })).await;
    for r in rx["maps"].as_array().unwrap() {
        assert!(text(&r["perms"]).starts_with("r-x"), "{r}");
    }
    let rx_ours: Vec<u64> = starts(&rx).into_iter().filter(in_ours).collect();
    assert_eq!(rx_ours, ours.iter().copied().step_by(4).collect::<Vec<_>>());
    for r in tool(&state, "maps", json!({ "perms": "w" })).await["maps"]
        .as_array()
        .unwrap()
    {
        assert_eq!(&text(&r["perms"])[1..2], "w", "{r}");
    }

    // path: substring, and "[anon]" for no path.
    let exe = tool(&state, "maps", json!({ "path": "mapsfix" })).await;
    assert!(!starts(&exe).is_empty(), "{exe}");
    for r in exe["maps"].as_array().unwrap() {
        assert!(text(&r["path"]).ends_with("/mapsfix"), "{r}");
    }
    let anon = tool(&state, "maps", json!({ "path": "[anon]" })).await;
    for r in anon["maps"].as_array().unwrap() {
        assert_eq!(r["path"], "", "{r}");
    }
    assert_eq!(
        starts(&anon).into_iter().filter(in_ours).count() as u64,
        REGIONS
    );

    // Combined: our r-x anonymous regions, paged from base 50 at a time.
    let args =
        json!({ "perms": "r-xp", "path": "[anon]", "from": format!("0x{base:x}"), "limit": 50 });
    let rx_anon_total = rx["maps"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["path"] == "")
        .count() as u64;
    let (seen, _) = page_all(&state, args, rx_anon_total).await;
    let seen: Vec<u64> = seen.into_iter().filter(in_ours).collect();
    assert_eq!(seen, ours.iter().copied().step_by(4).collect::<Vec<_>>());
    let exec_code = tool(&state, "maps", json!({ "perms": "x", "path": "mapsfix" })).await;
    assert!(!starts(&exec_code).is_empty(), "{exec_code}");
    for r in exec_code["maps"].as_array().unwrap() {
        assert!(
            text(&r["perms"]).contains('x') && text(&r["path"]).contains("mapsfix"),
            "{r}"
        );
    }

    // addr: the one region holding it, by number, hex or register expression.
    let fifth = base + 2 * 5 * PAGE;
    let held = tool(&state, "maps", json!({ "addr": fifth + 100 })).await;
    assert_eq!(starts(&held), [fifth], "{held}");
    assert_eq!(held["maps"][0]["perms"], "rw-p");
    assert_eq!(held["total"], 1);
    let pc = tool(&state, "maps", json!({ "addr": "$rip" })).await;
    assert_eq!(starts(&pc).len(), 1, "{pc}");
    assert!(text(&pc["maps"][0]["path"]).ends_with("/mapsfix"), "{pc}");
    assert!(text(&pc["maps"][0]["perms"]).contains('x'), "{pc}");
    let excluded = tool(&state, "maps", json!({ "addr": fifth, "perms": "x" })).await;
    assert_eq!(excluded["maps"], json!([]), "{excluded}");
    assert!(
        text(&excluded["note"]).contains("does not match perms/path"),
        "{excluded}"
    );

    // An address in no region: an empty page naming the gap.
    let hole = base + PAGE + 8;
    let none = tool(&state, "maps", json!({ "addr": format!("0x{hole:x}") })).await;
    assert_eq!(none["maps"], json!([]), "{none}");
    assert_eq!(none["total"], 0);
    assert_eq!(
        none["note"],
        format!(
            "0x{hole:x} is in no mapped region: in the unmapped gap 0x{:x}-0x{:x}",
            base + PAGE,
            base + 2 * PAGE
        )
    );

    // Invalid arguments are refused with a clear error.
    for (args, want) in [
        (json!({ "perms": "rx" }), "can never match"),
        (json!({ "perms": "q" }), "must be 1 to 4 of the characters"),
        (json!({ "limit": 0 }), "limit must be an integer 1..=65536"),
        (json!({ "addr": "no_such_symbol_here" }), "maps addr"),
    ] {
        let err = call_tool("maps", args.clone(), &state)
            .await
            .expect_err(&args.to_string());
        let err = format!("{err:#}");
        assert!(err.contains(want), "{args}: {err}");
    }
    tool(&state, "stop", json!({})).await;
}

/// A `PR_SET_VMA_ANON_NAME` region (named with two consecutive spaces) and a deleted
/// file whose name has two consecutive spaces. `g_named` is 0 when the kernel has no
/// `CONFIG_ANON_VMA_NAME`.
const NAMED_MAPS_FIXTURE: &str = r#"#include <fcntl.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <unistd.h>
unsigned long g_anon, g_file, g_named;
char g_path[64];
__attribute__((noinline)) void park(void) {
    __asm__ volatile("" ::: "memory");
}
int main(void) {
    char *anon = mmap(NULL, 3 * 4096, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (anon == MAP_FAILED) return 1;
    mprotect(anon + 4096, 4096, PROT_READ | PROT_EXEC);
    g_named = prctl(0x53564d41 /* PR_SET_VMA */, 0 /* PR_SET_VMA_ANON_NAME */,
                    (unsigned long)anon + 4096, 4096, "petard  jit") == 0;
    snprintf(g_path, sizeof g_path, "/tmp/petard  maps %d", getpid());
    int fd = open(g_path, O_CREAT | O_RDWR | O_TRUNC, 0600);
    if (fd < 0 || ftruncate(fd, 4096) != 0) return 2;
    char *file = mmap(NULL, 4096, PROT_READ, MAP_SHARED, fd, 0);
    if (file == MAP_FAILED) return 3;
    close(fd);
    unlink(g_path);
    g_anon = (unsigned long)anon;
    g_file = (unsigned long)file;
    park();
    return 0;
}
"#;

/// `"[anon]"` includes named anonymous regions, and a path with consecutive spaces is
/// shown and filtered as the kernel wrote it, " (deleted)" included (#731).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn maps_named_anon_regions_and_paths_with_spaces() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-maps-named", "mapsnamed", NAMED_MAPS_FIXTURE).await;
    let launch = tool(&state, "launch", json!({ "binary": "mapsnamed" })).await;
    let pid = launch["pid"].as_u64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "park" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    let anon = read_u64_at(&state, "g_anon").await;
    let file = read_u64_at(&state, "g_file").await;

    // The deleted file: the path exactly as /proc shows it, and a filter copied from it.
    let path = format!("/tmp/petard  maps {pid} (deleted)");
    let held = tool(&state, "maps", json!({ "addr": file })).await;
    assert_eq!(starts(&held), [file], "{held}");
    assert_eq!(held["maps"][0]["path"], path.as_str(), "{held}");
    let by_path = tool(
        &state,
        "maps",
        json!({ "path": format!("petard  maps {pid}") }),
    )
    .await;
    assert_eq!(starts(&by_path), [file], "{by_path}");

    if read_u64_at(&state, "g_named").await == 0 {
        eprintln!("skipping named anon checks: PR_SET_VMA_ANON_NAME unsupported here");
        tool(&state, "stop", json!({})).await;
        return;
    }
    let jit = anon + PAGE;
    let named = tool(&state, "maps", json!({ "addr": jit })).await;
    assert_eq!(starts(&named), [jit], "{named}");
    assert_eq!(named["maps"][0]["path"], "[anon:petard  jit]", "{named}");
    assert_eq!(named["maps"][0]["perms"], "r-xp", "{named}");
    // "[anon]" lists it with its unnamed neighbours; "[anon]" + "x" finds the JIT page.
    let all_anon = starts(&tool(&state, "maps", json!({ "path": "[anon]" })).await);
    // (The unnamed pages may merge with neighbouring anonymous mappings.)
    for a in [anon, jit, anon + 2 * PAGE] {
        let s = starts(&tool(&state, "maps", json!({ "addr": a })).await)[0];
        assert!(all_anon.contains(&s), "0x{s:x} in {all_anon:x?}");
    }
    let code = tool(&state, "maps", json!({ "path": "[anon]", "perms": "x" })).await;
    assert!(starts(&code).contains(&jit), "{code}");
    for r in code["maps"].as_array().unwrap() {
        let p = text(&r["path"]);
        assert!(p.is_empty() || p.starts_with("[anon"), "{r}");
    }
    tool(&state, "stop", json!({})).await;
}

/// A file whose name is not UTF-8 and ends in a CR, mapped and kept (not unlinked, so
/// the name has no " (deleted)" suffix and the CR is its last byte).
const ODD_NAME_MAPS_FIXTURE: &str = r#"#include <fcntl.h>
#include <stdio.h>
#include <sys/mman.h>
#include <unistd.h>
unsigned long g_file;
char g_path[64];
__attribute__((noinline)) void park(void) {
    __asm__ volatile("" ::: "memory");
}
int main(void) {
    snprintf(g_path, sizeof g_path, "/tmp/petard \xff\xfe maps %d\r", getpid());
    int fd = open(g_path, O_CREAT | O_RDWR | O_TRUNC, 0600);
    if (fd < 0 || ftruncate(fd, 4096) != 0) return 2;
    char *file = mmap(NULL, 4096, PROT_READ, MAP_SHARED, fd, 0);
    if (file == MAP_FAILED) return 3;
    close(fd);
    g_file = (unsigned long)file;
    park();
    unlink(g_path);
    return 0;
}
"#;

/// One mapped file named with invalid UTF-8 and a trailing CR no longer fails the
/// whole maps read (#736): the rest of the map reads, and that row's path is lossy and
/// keeps its CR, in the `maps` tool and the human memory view alike.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn maps_reads_past_a_non_utf8_name_ending_in_cr() {
    use std::os::unix::ffi::OsStrExt;
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) =
        pthread_state("debug-maps-odd-name", "mapsodd", ODD_NAME_MAPS_FIXTURE).await;
    let launch = tool(&state, "launch", json!({ "binary": "mapsodd" })).await;
    let pid = launch["pid"].as_u64().unwrap();
    let mut raw = b"/tmp/petard \xff\xfe maps ".to_vec();
    raw.extend(format!("{pid}\r").bytes());
    let raw = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(&raw));
    tool(&state, "set_breakpoint", json!({ "addr": "park" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
    assert!(raw.exists(), "{}", raw.display());
    let file = read_u64_at(&state, "g_file").await;
    let lossy = format!("/tmp/petard \u{fffd}\u{fffd} maps {pid}\r");

    // The whole map reads: the executable's rows, the stack and the odd file's row.
    let all = tool(&state, "maps", json!({})).await;
    assert!(starts(&all).contains(&file), "{all}");
    let rows = all["maps"].as_array().unwrap();
    assert!(
        rows.iter().any(|r| text(&r["path"]).ends_with("/mapsodd")),
        "{all}"
    );
    assert!(rows.iter().any(|r| r["path"] == "[stack]"), "{all}");
    let held = tool(&state, "maps", json!({ "addr": file })).await;
    assert_eq!(starts(&held), [file], "{held}");
    assert_eq!(held["maps"][0]["path"], lossy.as_str(), "{held}");
    assert_eq!(held["maps"][0]["perms"], "r--s", "{held}");
    let by_path = tool(&state, "maps", json!({ "path": format!(" maps {pid}\r") })).await;
    assert_eq!(starts(&by_path), [file], "{by_path}");

    // The human memory view read the same map at the stop.
    let view = state.lock().await.session.memory_view();
    let (status, page) = view_get(
        &view,
        "/api/memory/maps",
        &[("target", format!("pid:{pid}")), ("limit", "2048".into())],
    );
    assert_eq!(status, 200, "{page}");
    let regions = page["regions"].as_array().unwrap();
    assert!(
        regions
            .iter()
            .any(|r| r["path"] == lossy.as_str() && r["start"] == file),
        "{page}"
    );
    assert!(
        regions
            .iter()
            .any(|r| text(&r["path"]).ends_with("/mapsodd")),
        "{page}"
    );
    tool(&state, "stop", json!({})).await;
    let _ = std::fs::remove_file(&raw);
}
