// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! x87, SSE and AVX registers through `get_regs {set, view}` and `set_regs` (#491).

use super::*;

/// `f` multiplies in xmm0; `rounded` is a probe called before and after `fesetround`.
const FP_FIXTURE: &str = r#"
#include <fenv.h>
#include <stdio.h>

__attribute__((noinline, noipa)) double f(double x) { return x * 1.5; }
__attribute__((noinline, noipa)) void rounded(void) { __asm__ volatile("" ::: "memory"); }

int main(void) {
    volatile double in = 2.0;
    rounded();
    fesetround(FE_TOWARDZERO);
    rounded();
    printf("f=%.1f\n", f(in));
    return 0;
}
"#;

/// `avx_probe` gets `_mm256_set1_ps(2.5f)` in ymm0 and returns its first plus last lane.
const AVX_FIXTURE: &str = r#"
#include <immintrin.h>
#include <stdio.h>

__attribute__((noinline, noipa)) float avx_probe(__m256 v) {
    float out[8];
    _mm256_storeu_ps(out, v);
    return out[0] + out[7];
}

int main(void) {
    volatile float x = 2.5f;
    printf("sum=%g\n", avx_probe(_mm256_set1_ps(x)));
    return 0;
}
"#;

/// The error `set_regs` gives for `regs`, after which every register reads as `before`.
async fn refused_unchanged(state: &Arc<Mutex<AppState>>, regs: Value, why: &str, before: &Value) {
    let err = call_tool("set_regs", json!({ "regs": regs }), state)
        .await
        .expect_err(&format!("set_regs {regs} refused"));
    let msg = format!("{err:#}");
    assert!(msg.contains(why), "{regs}: {msg}");
    let now = tool(state, "get_regs", json!({ "set": "all", "view": "u64" })).await;
    assert_eq!(
        &now, before,
        "set_regs {regs} was refused but changed registers"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fp_sse_avx_registers_read_and_write() {
    let _serial = crate::tracer::TEST_SERIAL.lock().await;
    let flags = ["-O2", "-Wl,--no-as-needed", "-lm"];
    let state = cc_state("gcc", "c", "debug-fp-regs", "fpregs", FP_FIXTURE, &flags).await;
    tool(&state, "launch", json!({ "binary": "fpregs" })).await;

    // fesetround changes the rounding of both the x87 control word and mxcsr.
    let bp = tool(&state, "set_breakpoint", json!({ "addr": "rounded" })).await;
    for want in ["nearest", "toward_zero"] {
        let stop = cont(&state).await;
        assert_eq!(stop["stop_reason"]["kind"], "breakpoint", "{stop}");
        let fp = tool(&state, "get_regs", json!({ "set": "fp" })).await;
        assert_eq!(fp["x87"]["rounding"], want, "{fp}");
        assert_eq!(fp["mxcsr"]["rounding"], want, "{fp}");
        assert_eq!(fp["x87"]["precision"], "extended", "{fp}");
        assert_eq!(fp["mxcsr"]["flush_to_zero"], false, "{fp}");
        assert_eq!(text(&fp["x87"]["st7"]["hex"]).len(), 22, "{fp}");
        assert!(fp["x87"]["st7"]["f64"].is_number(), "{fp}");
        assert!(fp.get("regs").is_none() && fp.get("xmm").is_none(), "{fp}");
        assert!(text(&fp["pc_location"]).starts_with("rounded"), "{fp}");
    }
    tool(&state, "remove_breakpoint", json!({ "id": bp["id"] })).await;
    for (args, why) in [
        (json!({ "set": "xmm" }), "not a register set"),
        (json!({ "set": "sse", "view": "f16" }), "not a lane view"),
        (
            json!({ "set": "fp", "view": "f64" }),
            "view formats the vector registers",
        ),
        (
            json!({ "view": "f64" }),
            "view formats the vector registers",
        ),
        (json!({ "set": 1 }), "set must be a string"),
    ] {
        let err = call_tool("get_regs", args.clone(), &state)
            .await
            .expect_err(&format!("get_regs {args} refused"));
        assert!(format!("{err:#}").contains(why), "{args}: {err:#}");
    }

    // At f's ret, xmm0 holds the product.
    let dis = tool(&state, "disassemble", json!({ "addr": "f", "count": 8 })).await;
    let ret = dis["instructions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| {
            matches!(
                text(&i["text"]).split_whitespace().next(),
                Some("ret" | "retq")
            )
        })
        .unwrap_or_else(|| panic!("ret in f: {dis}"))["addr_hex"]
        .clone();
    stop_at(&state, ret, false).await;
    let sse = tool(&state, "get_regs", json!({ "set": "sse", "view": "f64" })).await;
    assert_eq!(sse["xmm"]["xmm0"]["f64"][0], 3.0, "{sse}");
    assert_eq!(sse["mxcsr"]["rounding"], "toward_zero", "{sse}");
    assert_eq!(text(&sse["xmm"]["xmm15"]["hex"]).len(), 34, "{sse}");

    // A refused write changes no register, the general-purpose ones included.
    let before = tool(&state, "get_regs", json!({ "set": "all", "view": "u64" })).await;
    assert!(
        before["regs"]["rax"].is_u64() && before["x87"].is_object(),
        "{before}"
    );
    let wide = format!("0x1{}", "0".repeat(32));
    let st_wide = format!("0x{}", "f".repeat(21));
    for (regs, why) in [
        (
            json!({ "rax": 7, "xmm0": { "f64": [42.0] } }),
            "f64 takes 2 lanes, got 1",
        ),
        (json!({ "rax": 7, "xmm1": wide }), "has 33 hex digits"),
        (
            json!({ "rax": 7, "xmm0": { "f64": [1, 2], "u64": [1, 2] } }),
            "not a vector value",
        ),
        (
            json!({ "rax": 7, "xmm0": { "u8": vec![256; 16] } }),
            "unsigned 8-bit",
        ),
        (
            json!({ "rax": 7, "ymm0": { "f32": [1.0, 2.0, 3.0, 4.0] } }),
            "takes 8 lanes, got 4",
        ),
        (
            json!({ "rax": 7, "xmm16": "0x1" }),
            "unknown register \"xmm16\"",
        ),
        (
            json!({ "rax": 7, "zmm0": "0x1" }),
            "unknown register \"zmm0\"",
        ),
        (json!({ "rax": 7, "xmm2": "0x1", "ymm2": "0x1" }), "overlap"),
        (
            json!({ "rax": 7, "mxcsr": "0xffffffff" }),
            "outside mxcsr_mask",
        ),
        (json!({ "rax": 7, "st0": st_wide }), "has 21 hex digits"),
        (json!({ "rax": 7, "fcw": 0x10000 }), "wider than 16 bits"),
        (json!({ "xmm0": "0x2a", "rax": "seven" }), "register rax"),
    ] {
        refused_unchanged(&state, regs, why, &before).await;
    }

    // xmm0 = 42.0 before the ret: the caller prints it. r11 is written in the same call.
    let set = json!({ "xmm0": { "f64": [42.0, 0] }, "r11": "0x1234" });
    let ok = tool(&state, "set_regs", json!({ "regs": set })).await;
    assert_eq!(ok["ok"], true, "{ok}");
    let after = tool(&state, "get_regs", json!({ "set": "all", "view": "f64" })).await;
    assert_eq!(after["xmm"]["xmm0"]["f64"], json!([42.0, 0.0]), "{after}");
    assert_eq!(
        after["xmm"]["xmm0"]["hex"],
        format!("0x{:032x}", 42f64.to_bits()),
        "{after}"
    );
    assert_eq!(after["regs"]["r11"], 0x1234, "{after}");
    let mut kept = before["regs"].clone();
    kept["r11"] = json!(0x1234);
    assert_eq!(
        after["regs"], kept,
        "only r11 of the general registers changed"
    );
    for i in 1..16 {
        let x = format!("xmm{i}");
        assert_eq!(after["xmm"][&x]["hex"], before["xmm"][&x]["hex"], "{x}");
    }
    let (_, end) = breakpoints_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "f=42.0\n", "{out}");

    if !std::arch::is_x86_feature_detected!("avx") {
        eprintln!("fp_sse_avx_registers_read_and_write: AVX fixture skipped: the CPU has no AVX");
        return;
    }
    let flags = ["-O2", "-mavx"];
    let state = cc_state("gcc", "c", "debug-avx-regs", "avxregs", AVX_FIXTURE, &flags).await;
    tool(&state, "launch", json!({ "binary": "avxregs" })).await;
    stop_at(&state, json!("avx_probe"), false).await;
    let avx = tool(&state, "get_regs", json!({ "set": "avx", "view": "f32" })).await;
    assert_eq!(avx["ymm"]["ymm0"]["f32"], json!(vec![2.5; 8]), "{avx}");
    assert_eq!(text(&avx["ymm"]["ymm0"]["hex"]).len(), 66, "{avx}");
    let xstate = &avx["xstate"];
    assert_eq!(xstate["avx"], true, "{avx}");
    assert!(
        xstate["components"]
            .as_array()
            .unwrap()
            .contains(&json!("avx")),
        "a live ymm upper half: {avx}"
    );
    assert!(xstate["ymm_hi128_offset"].as_u64().unwrap() >= 576, "{avx}");
    assert!(
        xstate["size"].as_u64().unwrap() >= xstate["ymm_hi128_offset"].as_u64().unwrap() + 256,
        "{avx}"
    );
    let before = tool(&state, "get_regs", json!({ "set": "all", "view": "u64" })).await;
    assert_eq!(before["xstate"]["avx"], true, "{before}");
    let all = tool(&state, "get_regs", json!({ "set": "all", "view": "f32" })).await;
    assert_eq!(all["xmm"]["xmm0"]["f32"], json!(vec![2.5; 4]), "{all}");
    for (regs, why) in [
        (
            json!({ "ymm0": { "f32": [1, 2, 3, 4, 5, 6, 7, 8] }, "rax": "seven" }),
            "register rax",
        ),
        (
            json!({ "ymm0": format!("0x{}", "1".repeat(65)), "rax": 7 }),
            "has 65 hex digits",
        ),
        (
            json!({ "ymm1": { "u64": [1, 2, 3] }, "rax": 7 }),
            "u64 takes 4 lanes, got 3",
        ),
    ] {
        refused_unchanged(&state, regs, why, &before).await;
    }
    let lanes = json!([1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]);
    tool(
        &state,
        "set_regs",
        json!({ "regs": { "ymm0": { "f32": lanes } } }),
    )
    .await;
    let after = tool(&state, "get_regs", json!({ "set": "avx", "view": "f32" })).await;
    assert_eq!(after["ymm"]["ymm0"]["f32"], lanes, "{after}");
    assert_eq!(after["ymm"]["ymm1"], avx["ymm"]["ymm1"], "{after}");
    let (_, end) = breakpoints_to_exit(&state).await;
    assert_eq!(end["stop_reason"]["kind"], "exited", "{end}");
    let out = tool(&state, "read_output", json!({})).await;
    assert_eq!(out["stdout"]["text"], "sum=9\n", "{out}");
}
