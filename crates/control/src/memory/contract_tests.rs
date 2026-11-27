// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Shared contract fixtures under `crates/ui/fixtures/memory/`. Control must emit
//! exactly these bodies; the UI deserializes the same files. Regenerate with
//! `PETARD_BLESS_FIXTURES=1 cargo test -p petard-control memory::contract`.

use super::*;
use crate::events::EventBus;
use std::path::PathBuf;

const MAPS: &str = "\
00400000-00401000 r--p 00000000 08:01 393228                             /usr/local/bin/memfixture
00401000-00402000 r-xp 00001000 08:01 393228                             /usr/local/bin/memfixture
00402000-00403000 r--p 00002000 08:01 393228                             /usr/local/bin/memfixture
00403000-00404000 r--p 00002000 08:01 393228                             /usr/local/bin/memfixture
00404000-00405000 rw-p 00003000 08:01 393228                             /usr/local/bin/memfixture
01d8e000-01daf000 rw-p 00000000 00:00 0                                  [heap]
7f2b40000000-7f2b80000000 rw-p 00000000 00:00 0 
7f2b8a5f0000-7f2b8a5f1000 rwxp 00000000 00:00 0 
7f2b8a5f1000-7f2b8a5f2000 rw-p 00000000 00:00 0 
7f2b8a5f2000-7f2b8a5f3000 ---p 00000000 00:00 0 
7f2b8a5f3000-7f2b8a5f4000 rw-p 00000000 00:00 0 
7f2b8a600000-7f2b8a628000 r--p 00000000 08:01 1048601                    /usr/lib/x86_64-linux-gnu/libc.so.6
7f2b8a628000-7f2b8a7bd000 r-xp 00028000 08:01 1048601                    /usr/lib/x86_64-linux-gnu/libc.so.6
7ffc5e1d0000-7ffc5e1f1000 rw-p 00000000 00:00 0                          [stack]
7ffc5e1f8000-7ffc5e1fa000 r-xp 00000000 00:00 0                          [vdso]
";

const GROWN: &str = "7f2b20000000-7f2b30001000 rw-p 00000000 00:00 0 \n";

fn regs() -> Value {
    json!({
        "r15": 0, "r14": 0, "r13": 140722887376536u64, "r12": 0,
        "rbp": 140722887376320u64, "rbx": 140722887376520u64,
        "r11": 582, "r10": 0, "r9": 0, "r8": 0,
        "rax": 1, "rcx": 0, "rdx": 0, "rsi": 0, "rdi": 1,
        "orig_rax": u64::MAX, "rip": 4198742u64, "cs": 51, "eflags": 582,
        "rsp": 140722887376304u64, "ss": 43,
        "fs_base": 139825045206848u64, "gs_base": 0,
        "ds": 0, "es": 0, "fs": 0, "gs": 0
    })
}

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../ui/fixtures/memory")
}

fn check(name: &str, actual: &Value) {
    let path = fixture_dir().join(name);
    let pretty = serde_json::to_string_pretty(actual).unwrap() + "\n";
    if std::env::var_os("PETARD_BLESS_FIXTURES").is_some() {
        std::fs::create_dir_all(fixture_dir()).unwrap();
        std::fs::write(&path, pretty).unwrap();
        return;
    }
    let expected: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!(
                "{}: {e}; bless with PETARD_BLESS_FIXTURES=1",
                path.display()
            )
        }))
        .unwrap();
    assert_eq!(
        &expected, actual,
        "{name} drifted from the shared contract fixture"
    );
}

fn q(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn memory_routes_and_events_match_shared_fixtures() {
    let bus = EventBus::new();
    let mut rx = bus.subscribe();
    let v = MemoryView::default();
    v.attach_bus(bus);
    v.set_sandbox_backend("docker");
    v.launched(
        40,
        "memfixture",
        "launch",
        parse_maps_text(MAPS),
        Some((40, regs())),
    );
    v.set_breakpoints(40, [(0x401196u64, 0x55u8)].into_iter().collect());
    v.launched(57, "hello", "attach", parse_maps_text(MAPS), None);
    v.gone(57, "exited", Some(0));

    check(
        "targets.json",
        &handle(&v, "GET", "/api/memory/targets", &q(&[])).1,
    );
    let (s, maps) = handle(
        &v,
        "GET",
        "/api/memory/maps",
        &q(&[("target", "pid:40"), ("limit", "8")]),
    );
    assert_eq!(s, 200);
    check("maps.json", &maps);
    let hash = maps["hash"].as_str().unwrap().to_string();
    check(
        "maps_unchanged.json",
        &handle(
            &v,
            "GET",
            "/api/memory/maps",
            &q(&[("target", "pid:40"), ("since_hash", &hash)]),
        )
        .1,
    );
    check(
        "regs.json",
        &handle(&v, "GET", "/api/memory/regs", &q(&[("target", "pid:40")])).1,
    );

    v.resumed(40);
    let (s, running) = handle(&v, "GET", "/api/memory/regs", &q(&[("target", "pid:40")]));
    assert_eq!(s, 409);
    check("regs_running_409.json", &running);
    let (s, unknown) = handle(&v, "GET", "/api/memory/maps", &q(&[("target", "pid:99")]));
    assert_eq!(s, 404);
    check("error_unknown_target_404.json", &unknown);

    let mut all = parse_maps_text(MAPS);
    all.extend(parse_maps_text(GROWN));
    v.stopped(40, "interrupted", Some(all), Some((40, regs())));

    let events: Vec<Value> = std::iter::from_fn(|| rx.try_recv().ok())
        .map(|l| serde_json::from_str(&l).unwrap())
        .collect();
    let last_of = |kind: &str| {
        events
            .iter()
            .rev()
            .find(|e| e["type"] == kind)
            .cloned()
            .unwrap()
    };
    check("ws_memory_epoch.json", &last_of("memory_epoch"));
    check(
        "ws_memory_regions_changed.json",
        &last_of("memory_regions_changed"),
    );
}
