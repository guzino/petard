// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `search_memory`, `who_points_to` and `telescope`: patterns in heap, stack, data and
//! code, dangling references, pointer chains and cycles, bounds and unreadable memory.

use super::*;

const SCAN_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>

struct node { struct node *next; uint64_t value; char tag[8]; };
struct holder { uint64_t pad; void *ref; };

const char *g_needle = "needle-7f3a91";
volatile uint64_t g_data_magic = 0x5d41a7c3e9b20f16ULL;
volatile uint32_t g_be = 0x0a0b0c0d;
void *volatile g_victim_ref;
struct holder *volatile g_holder;
struct node *volatile g_head;
struct node *volatile g_loop;
unsigned char *volatile g_pages;
unsigned char *volatile g_big;

__attribute__((noinline)) int unused_probe(int x) { return x * 3 + 7; }
__attribute__((noinline)) void parked(void) { __asm__ volatile("" ::: "memory"); }

static struct node *node(const char *tag, struct node *next) {
    struct node *n = calloc(1, sizeof *n);
    n->next = next;
    n->value = 0x1000 + (uint64_t)tag[0];
    strcpy(n->tag, tag);
    return n;
}

int main(void) {
    volatile uint64_t stack_magic = 0x7a3c5e9f1b2d4e6fULL;
    char *heap_copy = strdup(g_needle);
    unsigned char *victim = malloc(48);
    memset(victim, 0x41, 48);
    g_victim_ref = victim;
    g_holder = calloc(1, sizeof *g_holder);
    g_holder->ref = victim + 16;
    free(victim);
    g_head = node("A", node("B", node("C", NULL)));
    struct node *x = node("X", NULL);
    x->next = node("Y", x);
    g_loop = x;
    g_pages = mmap(NULL, 3 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    mprotect(g_pages + 4096, 4096, PROT_NONE);
    strcpy((char *)g_pages + 2 * 4096 + 64, g_needle);
    g_big = mmap(NULL, 1UL << 30, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    strcpy((char *)g_big + 128, g_needle);
    parked();
    printf("%s %d %lu\n", heap_copy, unused_probe(1), (unsigned long)stack_magic);
    return 0;
}
"#;

fn hit_addrs(v: &Value) -> Vec<u64> {
    v["hits"]
        .as_array()
        .unwrap_or_else(|| panic!("hits in {v}"))
        .iter()
        .map(|h| h["addr"].as_u64().unwrap())
        .collect()
}

fn hit_at(v: &Value, addr: u64) -> &Value {
    v["hits"]
        .as_array()
        .and_then(|hits| hits.iter().find(|h| h["addr"] == addr))
        .unwrap_or_else(|| panic!("no hit at 0x{addr:x}: {v}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scan_tools_find_dangling_refs_strings_and_chains() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let base = scratch("debug-scan-tools");
    let workspace = base.join("workspace");
    let root = workspace.join("projects").join("p1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("scan.c"), SCAN_FIXTURE).unwrap();
    let built = std::process::Command::new("gcc")
        .args(["-O0", "-g", "-no-pie", "-o", "scan", "scan.c"])
        .current_dir(&root)
        .output()
        .expect("gcc available (run in the Docker test container)");
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let state = registered_state(&base, &root).await;
    let launched = tool(&state, "launch", json!({ "binary": "scan" })).await;
    let pid = launched["pid"].as_i64().unwrap();
    // A breakpoint planted in code the scan reads: its int3 must not show.
    let probe = tool(&state, "set_breakpoint", json!({ "addr": "unused_probe" })).await;
    let probe_at = probe["addr"].as_u64().unwrap();
    tool(&state, "set_breakpoint", json!({ "addr": "parked" })).await;
    let stop = cont(&state).await;
    assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");

    let rodata = read_u64_at(&state, "g_needle").await;
    let pages = read_u64_at(&state, "g_pages").await;
    let big = read_u64_at(&state, "g_big").await;

    // A string: the heap copy, the .rodata literal and the anonymous page past a
    // PROT_NONE page; not the copy in the 1 GiB MAP_NORESERVE mapping, which is skipped.
    let found = tool(
        &state,
        "search_memory",
        json!({ "string": "needle-7f3a91" }),
    )
    .await;
    assert_eq!(found["truncated"], false, "{found}");
    let lit = hit_at(&found, rodata);
    assert_eq!(lit["class"], "module", "{found}");
    assert!(text(&lit["where"]).contains(".rodata"), "{found}");
    let in_page = hit_at(&found, pages + 2 * 4096 + 64);
    assert_eq!(in_page["class"], "anon", "{found}");
    let heap_hits: Vec<&Value> = found["hits"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|h| h["class"] == "heap")
        .collect();
    assert_eq!(heap_hits.len(), 1, "the strdup copy: {found}");
    assert!(
        text(&heap_hits[0]["where"]).starts_with("[heap] +0x"),
        "{found}"
    );
    assert!(!hit_addrs(&found).contains(&(big + 128)), "{found}");
    let skipped = found["skipped_regions"].as_array().unwrap();
    let big_skip = skipped
        .iter()
        .find(|s| s["start_hex"] == format!("0x{big:x}"))
        .unwrap_or_else(|| panic!("1 GiB mapping skipped: {found}"));
    assert!(
        text(&big_skip["reason"]).starts_with("anonymous mapping over 256 MiB"),
        "{found}"
    );
    assert!(
        skipped
            .iter()
            .any(|s| s["start_hex"] == format!("0x{:x}", pages + 4096)
                && s["reason"] == "no read permission"),
        "{found}"
    );
    let scanned = found["scanned_bytes"].as_u64().unwrap();
    assert!(scanned > 0 && scanned < 256 << 20, "{found}");

    // Integers: a .data global, a big-endian 4-byte value, a stack local.
    let data_addr = tool(&state, "addr_info", json!({ "addr": "g_data_magic" })).await["addr"]
        .as_u64()
        .unwrap();
    let data = tool(
        &state,
        "search_memory",
        json!({ "value": { "int": "0x5d41a7c3e9b20f16", "size": 8 }, "align": 8 }),
    )
    .await;
    assert!(
        text(&hit_at(&data, data_addr)["where"]).contains("g_data_magic"),
        "{data}"
    );
    let be_addr = tool(&state, "addr_info", json!({ "addr": "g_be" })).await["addr"]
        .as_u64()
        .unwrap();
    let be = tool(
        &state,
        "search_memory",
        json!({ "value": { "int": "0x0d0c0b0a", "size": 4, "endian": "big" }, "regions": ["data"] }),
    )
    .await;
    assert!(hit_addrs(&be).contains(&be_addr), "{be}");
    let stack = tool(
        &state,
        "search_memory",
        json!({ "value": { "int": "0x7a3c5e9f1b2d4e6f", "size": 8 }, "regions": ["stack"] }),
    )
    .await;
    assert!(
        stack["hits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["class"] == "stack"),
        "{stack}"
    );

    // Code bytes across the planted breakpoint match with the original byte.
    assert_eq!(
        raw_target_bytes(pid, probe_at, 1).unwrap(),
        [0xCC],
        "int3 planted"
    );
    let orig = tool(
        &state,
        "read_memory",
        json!({ "addr": probe_at - 4, "len": 12 }),
    )
    .await;
    let code = tool(
        &state,
        "search_memory",
        json!({ "pattern_hex": orig["data_hex"].clone(), "regions": ["code"] }),
    )
    .await;
    assert!(hit_addrs(&code).contains(&(probe_at - 4)), "{code}");

    // Bounds: the hit limit and the byte budget both say what cut the scan short.
    let one = tool(
        &state,
        "search_memory",
        json!({ "string": "needle-7f3a91", "max_hits": 1 }),
    )
    .await;
    assert_eq!(one["hits"].as_array().unwrap().len(), 1, "{one}");
    assert_eq!(one["truncated"], true, "{one}");
    assert_eq!(one["truncated_by"], "max_hits", "{one}");
    let small = tool(
        &state,
        "search_memory",
        json!({ "string": "needle-7f3a91", "max_bytes": 4096 }),
    )
    .await;
    assert_eq!(small["scanned_bytes"], 4096, "{small}");
    assert_eq!(small["truncated"], true, "{small}");
    assert_eq!(small["truncated_by"], "max_bytes", "{small}");

    // A range over the three pages reads around the PROT_NONE one; an unmapped range
    // is listed, not an error.
    let range = format!("0x{pages:x}-0x{:x}", pages + 3 * 4096);
    let ranged = tool(
        &state,
        "search_memory",
        json!({ "string": "needle-7f3a91", "regions": [range] }),
    )
    .await;
    assert_eq!(hit_addrs(&ranged), [pages + 2 * 4096 + 64], "{ranged}");
    assert_eq!(ranged["scanned_bytes"], 2 * 4096, "{ranged}");
    assert_eq!(
        ranged["skipped_regions"][0]["reason"], "no read permission",
        "{ranged}"
    );
    let nothing = tool(
        &state,
        "search_memory",
        json!({ "string": "needle", "regions": ["0x1000-0x3000"] }),
    )
    .await;
    assert_eq!(nothing["hits"], json!([]), "{nothing}");
    assert_eq!(
        nothing["skipped_regions"][0]["reason"], "unmapped",
        "{nothing}"
    );

    // Who still points at the freed object: a global and an interior heap pointer.
    let victim = read_u64_at(&state, "g_victim_ref").await;
    let holder = read_u64_at(&state, "g_holder").await;
    let refs = tool(
        &state,
        "who_points_to",
        json!({ "addr": victim, "len": 48 }),
    )
    .await;
    let global_ref = tool(&state, "addr_info", json!({ "addr": "g_victim_ref" })).await["addr"]
        .as_u64()
        .unwrap();
    let g = hit_at(&refs, global_ref);
    assert_eq!(g["class"], "module", "{refs}");
    assert!(text(&g["where"]).contains("g_victim_ref"), "{refs}");
    assert_eq!(g["target_offset"], 0, "{refs}");
    let h = hit_at(&refs, holder + 8);
    assert_eq!(h["class"], "heap", "{refs}");
    assert_eq!(h["target_offset"], 16, "{refs}");
    assert_eq!(h["value_hex"], format!("0x{:x}", victim + 16), "{refs}");
    assert!(refs["hits"]
        .as_array()
        .unwrap()
        .iter()
        .all(|h| h["addr"].as_u64().unwrap() % 8 == 0));

    // A linked list to NULL, with heap labels; a cycle; the depth limit; a string.
    let a = read_u64_at(&state, "g_head").await;
    let list = tool(
        &state,
        "telescope",
        json!({ "addr": "g_head", "words": 1, "depth": 5 }),
    )
    .await;
    let row = &list["words"][0];
    assert_eq!(row["end"], "null", "{list}");
    let chain = row["chain"].as_array().unwrap();
    assert_eq!(chain.len(), 4, "A -> B -> C -> NULL: {list}");
    assert_eq!(chain[0]["value_hex"], format!("0x{a:x}"), "{list}");
    assert!(
        chain[..3]
            .iter()
            .all(|l| text(&l["label"]).starts_with("[heap] +0x")),
        "{list}"
    );
    assert!(text(&row["line"]).starts_with("+0x00: 0x"), "{list}");
    assert!(text(&row["line"]).ends_with(" -> NULL"), "{list}");
    assert!(text(&list["where"]).contains("g_head"), "{list}");
    let cycle = tool(
        &state,
        "telescope",
        json!({ "addr": "g_loop", "words": 1, "depth": 8 }),
    )
    .await;
    let row = &cycle["words"][0];
    assert_eq!(row["end"], "cycle", "{cycle}");
    assert_eq!(
        row["chain"].as_array().unwrap().len(),
        3,
        "X -> Y -> X: {cycle}"
    );
    assert_eq!(
        row["chain"][0]["value_hex"], row["chain"][2]["value_hex"],
        "{cycle}"
    );
    let short = tool(
        &state,
        "telescope",
        json!({ "addr": "g_head", "words": 1, "depth": 1 }),
    )
    .await;
    assert_eq!(short["words"][0]["end"], "depth", "{short}");
    let s = tool(
        &state,
        "telescope",
        json!({ "addr": "g_needle", "words": 1 }),
    )
    .await;
    assert_eq!(s["words"][0]["end"], "string", "{s}");
    assert_eq!(s["words"][0]["string"], "needle-7f3a91", "{s}");
    let bad = call_tool("telescope", json!({ "addr": pages + 4096 }), &state)
        .await
        .expect_err("telescope of a PROT_NONE page");
    assert!(format!("{bad:#}").contains("is not readable"), "{bad:#}");

    // Each scan is one ledger read op without bytes.
    {
        use crate::memory::ledger::{MemOpKind, OpsQuery};
        let app = state.lock().await;
        let page = app.session.memory_view().ledger().query(&OpsQuery {
            pid: None,
            addr_range: None,
            kind: Some(MemOpKind::Read),
            turn_id: None,
            since_seq: None,
            since_op_id: None,
            limit: 200,
        });
        let scans: Vec<_> = page
            .ops
            .iter()
            .filter(|o| o.tool == "search_memory")
            .collect();
        assert_eq!(scans.len(), 9, "{scans:?}");
        assert!(scans.iter().all(|o| o.bytes_b64.is_none()), "{scans:?}");
        assert!(
            scans
                .iter()
                .any(|o| o.region.as_deref().is_some_and(|r| r.contains("hit(s)"))),
            "{scans:?}"
        );
        assert!(page.ops.iter().any(|o| o.tool == "who_points_to"));
        assert!(page.ops.iter().any(|o| o.tool == "telescope"));
    }
    tool(&state, "reset", json!({})).await;
}

const EDGES_FIXTURE: &str = r#"#include <stdint.h>
#include <string.h>
#include <sys/mman.h>

unsigned char *volatile g_area;
unsigned char *volatile g_ptrs;

__attribute__((noinline)) void parked(void) { __asm__ volatile("" ::: "memory"); }

int main(void) {
    g_area = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    memcpy(g_area + 100, "AAAAAAA", 7);
    g_area[200] = 0x11;
    g_area[232] = 0x22;
    g_ptrs = mmap(NULL, 4UL << 20, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    uint64_t self = (uint64_t)g_ptrs;
    memcpy(g_ptrs + 64, &self, 8);
    memcpy(g_ptrs + (1UL << 20), &self, 8);
    memcpy(g_ptrs + (2UL << 20), &self, 8);
    parked();
    return 0;
}
"#;

/// Overlapping and aligned matches (#835), pointer words straddling the end of a chunk
/// when the named range starts unaligned, and a telescope at the top of the address space.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scans_find_overlapping_matches_and_words_across_unaligned_chunks() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let (state, _root) = pthread_state("debug-scan-edges", "edges", EDGES_FIXTURE).await;
    tool(&state, "launch", json!({ "binary": "edges" })).await;
    stop_at(&state, json!("parked"), false).await;
    let area = read_u64_at(&state, "g_area").await;
    let ptrs = read_u64_at(&state, "g_ptrs").await;
    let range = |from: u64, to: u64| json!([format!("0x{from:x}-0x{to:x}")]);
    let offsets =
        |v: &Value, base: u64| -> Vec<u64> { hit_addrs(v).into_iter().map(|a| a - base).collect() };

    let r = tool(
        &state,
        "search_memory",
        json!({ "string": "AAAA", "regions": range(area + 100, area + 107) }),
    )
    .await;
    assert_eq!(offsets(&r, area), [100, 101, 102, 103], "{r}");
    let r = tool(
        &state,
        "search_memory",
        json!({ "value": { "int": 0, "size": 8 }, "align": 8, "regions": range(area + 200, area + 240) }),
    )
    .await;
    assert_eq!(offsets(&r, area), [208, 216, 224], "{r}");
    let r = tool(
        &state,
        "search_memory",
        json!({ "value": { "int": 0, "size": 8 }, "regions": range(area + 200, area + 240), "max_hits": 100 }),
    )
    .await;
    assert_eq!(
        offsets(&r, area),
        (1..=24).map(|o| 200 + o).collect::<Vec<_>>(),
        "{r}"
    );

    // 1 MiB chunks from ptrs+3: the words at +1 MiB and +2 MiB straddle chunk ends.
    for start in [0, 3] {
        let r = tool(
            &state,
            "who_points_to",
            json!({ "addr": ptrs, "regions": range(ptrs + start, ptrs + (4 << 20)), "max_hits": 100 }),
        )
        .await;
        assert_eq!(
            offsets(&r, ptrs),
            [64, 1 << 20, 2 << 20],
            "range from +{start}: {r}"
        );
    }

    // Past the end of the address space: refused with a message, not a panic.
    let e = refused(
        &state,
        "telescope",
        json!({ "addr": "0xfffffffffffffff8", "words": 4 }),
    )
    .await;
    assert!(e.contains("is not readable"), "{e}");
    tool(&state, "reset", json!({})).await;
}
