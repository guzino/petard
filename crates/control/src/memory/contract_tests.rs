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
    assert!(FIXTURES.contains(&name), "{name} missing from FIXTURES");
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

/// Deterministic stand-in for `ProcPtraceSource`: byte = low address byte, a
/// planted `int3` at every shadow site, holes for `---p` and unmapped pages.
fn fake_source(
    _pid: i32,
    addr: u64,
    len: usize,
    regions: &[MemRegion],
    shadow: &BTreeMap<u64, u8>,
) -> source::ReadChunk {
    let mut bytes: Vec<u8> = (addr..addr + len as u64).map(|a| a as u8).collect();
    for &bp in shadow.range(addr..addr + len as u64).map(|(a, _)| a) {
        bytes[(bp - addr) as usize] = 0xCC;
    }
    let mut holes = Vec::new();
    let mut cur = addr;
    while cur < addr + len as u64 {
        let next = ((cur / 4096) + 1) * 4096;
        let next = next.min(addr + len as u64);
        let reason = match regions.iter().find(|r| r.contains(cur)) {
            None => Some("unmapped"),
            Some(r) if !r.perms.starts_with('r') => Some("eperm"),
            Some(_) => None,
        };
        if let Some(reason) = reason {
            bytes[(cur - addr) as usize..(next - addr) as usize].fill(0);
            source::push_hole(&mut holes, cur, next - cur, reason);
        }
        cur = next;
    }
    let masked = source::mask_breakpoints(addr, &mut bytes, shadow);
    source::ReadChunk {
        addr,
        bytes,
        holes,
        masked,
    }
}

fn call(
    v: &MemoryView,
    method: &str,
    path: &str,
    params: &[(&str, &str)],
    body: Value,
) -> (u16, Value) {
    let body = if body.is_null() {
        Vec::new()
    } else {
        body.to_string().into_bytes()
    };
    handle_with_source(v, method, path, &q(params), &body, fake_source)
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
    v.seed_breakpoints(40, [(0x401196u64, 0x55u8)].into_iter().collect());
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

    let read = |extra: &[(&str, &str)]| {
        let mut p = vec![("target", "pid:40")];
        p.extend_from_slice(extra);
        call(&v, "GET", "/api/memory/read", &p, Value::Null)
    };
    let (s, body) = read(&[("addr", "0x401180"), ("len", "16"), ("epoch", "0")]);
    assert_eq!(s, 200, "{body}");
    check("read.json", &body);
    let (s, body) = read(&[("addr", "0x401190"), ("len", "16")]);
    assert_eq!(
        (s, body["masked_breakpoints"][0]["original"].as_u64()),
        (200, Some(0x55))
    );
    check("read_masked_bp.json", &body);
    let (s, body) = read(&[("addr", "0x7f2b8a5f1ff8"), ("len", "8208")]);
    assert_eq!(s, 200, "{body}");
    let mut trimmed = body.clone();
    trimmed["bytes_hex"] = json!(format!("<{} bytes elided>", body["len"]));
    check("read_holes.json", &trimmed);
    let (s, body) = read(&[("addr", "0x401180"), ("len", "8"), ("epoch", "3")]);
    assert_eq!(s, 409);
    check("read_epoch_mismatch_409.json", &body);
    let (s, body) = call(
        &v,
        "POST",
        "/api/memory/read_batch",
        &[],
        json!({
            "target": "pid:40",
            "epoch": 0,
            "ranges": [
                { "addr": "0x401194", "len": 4 },
                { "addr": 4210688u64, "len": 8 },
                { "addr": "0x7f2b8a5f2000", "len": 4 },
            ],
        }),
    );
    assert_eq!(s, 200, "{body}");
    check("read_batch.json", &body);
    let (s, body) = call(
        &v,
        "POST",
        "/api/memory/eval",
        &[],
        json!({ "target": "pid:40", "expr": "*(u32)($rip + 0x10)", "epoch": 0 }),
    );
    assert_eq!(s, 200, "{body}");
    check("eval.json", &body);
    let (s, body) = call(
        &v,
        "POST",
        "/api/memory/eval",
        &[],
        json!({ "target": "pid:40", "expr": "*0x7f2b8a5f2000" }),
    );
    assert_eq!(s, 400);
    check("eval_error_400.json", &body);

    v.resumed(40);
    let (s, body) = read(&[("addr", "0x401180"), ("len", "8")]);
    assert_eq!(s, 409);
    check("read_running_409.json", &body);
    let (s, body) = read(&[("addr", "0x401180"), ("len", "8"), ("live", "1")]);
    assert_eq!((s, body["torn"].as_bool()), (200, Some(true)), "{body}");
    check("read_live_torn.json", &body);
    let (s, running) = handle(&v, "GET", "/api/memory/regs", &q(&[("target", "pid:40")]));
    assert_eq!(s, 409);
    check("regs_running_409.json", &running);
    let (s, unknown) = handle(&v, "GET", "/api/memory/maps", &q(&[("target", "pid:99")]));
    assert_eq!(s, 404);
    check("error_unknown_target_404.json", &unknown);

    let mut all = parse_maps_text(MAPS);
    all.extend(parse_maps_text(GROWN));
    v.stopped(40, 40, "interrupted", Some(all), Some((40, regs())));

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

const FIXTURES: &[&str] = &[
    "constraint_memory.json",
    "error_unknown_target_404.json",
    "eval.json",
    "eval_error_400.json",
    "maps.json",
    "maps_unchanged.json",
    "ops.json",
    "read.json",
    "read_batch.json",
    "read_epoch_mismatch_409.json",
    "read_holes.json",
    "read_live_torn.json",
    "read_masked_bp.json",
    "read_running_409.json",
    "regs.json",
    "regs_running_409.json",
    "targets.json",
    "ws_memory_epoch.json",
    "ws_memory_op.json",
    "ws_memory_regions_changed.json",
];

#[test]
fn fixture_dir_matches_the_checked_set() {
    let mut on_disk: Vec<String> = std::fs::read_dir(fixture_dir())
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.ends_with(".json"))
        .collect();
    on_disk.sort();
    assert_eq!(
        on_disk, FIXTURES,
        "every memory fixture must be produced by contract_tests"
    );
}

#[test]
fn memory_ops_and_guard_match_shared_fixtures() {
    let v = MemoryView::default();
    v.set_sandbox_backend("docker");
    v.launched(
        40,
        "memfixture",
        "launch",
        parse_maps_text(MAPS),
        Some((40, regs())),
    );
    let ledger = v.ledger();
    let meta = OpMeta {
        turn_id: Some("turn-001".into()),
        call_id: Some("call-001".into()),
        agent_id: Some("agent-main".into()),
        actor: "agent".into(),
    };
    let _read = ledger.record(RecordOpInput {
        op_id: "op-0001",
        kind: MemOpKind::Read,
        tool: "read_memory",
        meta: &meta,
        pid: 40,
        epoch: 0,
        write_seq: 0,
        addr: 0x0040_4000,
        len: 4,
        region: Some("/usr/local/bin/memfixture".into()),
        read_bytes: Some(&[0x01, 0x00, 0x00, 0x00]),
        before_bytes: None,
        after_bytes: None,
        ir_node_id: "address_range:op-0001:0x404000:4:read_memory",
        t_ms: 1_700_000_000_001,
    });
    let write = ledger.record(RecordOpInput {
        op_id: "op-0002",
        kind: MemOpKind::Write,
        tool: "write_memory",
        meta: &meta,
        pid: 40,
        epoch: 0,
        write_seq: 1,
        addr: 0x0040_4000,
        len: 4,
        region: Some("/usr/local/bin/memfixture".into()),
        read_bytes: None,
        before_bytes: Some(&[0x01, 0x00, 0x00, 0x00]),
        after_bytes: Some(&[0x2a, 0x00, 0x00, 0x00]),
        ir_node_id: "patch:op-0002:0x404000:4:write_memory",
        t_ms: 1_700_000_000_002,
    });

    let (s, ops_body) = handle(&v, "GET", "/api/memory/ops", &q(&[("target", "pid:40")]));
    assert_eq!(s, 200);
    check("ops.json", &ops_body);
    check("ws_memory_op.json", &write.ws_summary());

    let mut ir = crate::ir::IrGraph::new();
    let spec = crate::ir::MemoryConstraintSpec {
        target_id: "pid:40".into(),
        addr: 0x0040_4000,
        len: 16,
        rule: "no_agent_write".into(),
        expr: None,
        region: Some("/usr/local/bin/memfixture".into()),
    };
    ir.apply_constraint_with_memory(
        "protect-header",
        "contract",
        "Do not overwrite the fixture header globals",
        None,
        None,
        Some(&spec),
        crate::ir::ConstraintSource::Human,
        None,
    )
    .unwrap();
    let items = crate::review::constraint_items(&ir, None);
    let constraint_json = serde_json::to_value(&items[0]).unwrap();
    check("constraint_memory.json", &constraint_json);
}
