// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! x87, SSE and AVX register state (#491): the `set` and `view` of `get_regs`, and the
//! st, xmm, ymm, mxcsr and x87 control names `set_regs` takes.
//!
//! Read and written with `PTRACE_GETREGSET` / `PTRACE_SETREGSET`: `NT_PRFPREG` is the
//! 512-byte FXSAVE area (x87, mxcsr, xmm0-15), and `NT_X86_XSTATE` is the standard
//! (non-compacted) XSAVE area, whose size comes from CPUID 0xD.0 `ebx` and whose
//! YMM_Hi128 component offset comes from CPUID 0xD.2 `ebx`. AVX-512 state (opmask,
//! ZMM_Hi256, Hi16_ZMM) is neither read nor written: this stops at AVX2.
//!
//! A 32-bit process's (`-m32`) `NT_PRFPREG` is the 108-byte i387 FSAVE area instead
//! (#899): its FXSAVE area is read and written with `PTRACE_GETFPREGS` /
//! `PTRACE_SETFPREGS`, which use the tracer's 64-bit layout for any tracee. 32-bit code
//! has xmm0-7 only; xmm8-15 and ymm8-15 are refused for it.

use super::*;
use serde_json::{json, Map};

/// `NT_PRFPREG`: the FXSAVE area.
const NT_PRFPREG: usize = 2;
/// `NT_X86_XSTATE`: the XSAVE area in the standard format.
const NT_X86_XSTATE: usize = 0x202;
const FXSAVE_LEN: usize = 512;
/// Offset of the XSAVE header's `xstate_bv`.
const XSTATE_BV: usize = 512;
/// `xstate_fx_sw_bytes` in the FXSAVE area's software-reserved bytes: magic, then the
/// kernel's user-visible XCR0 at +8.
const SW_BYTES: usize = 464;
const FP_XSTATE_MAGIC1: u32 = 0x4650_5853;
const XFEATURE_X87: u64 = 1;
const XFEATURE_SSE: u64 = 1 << 1;
const XFEATURE_YMM: u64 = 1 << 2;
/// Opmask, ZMM_Hi256 and Hi16_ZMM: AVX-512, not shown.
const XFEATURE_AVX512: u64 = 0b111 << 5;
const ST_OFF: usize = 32;
const XMM_OFF: usize = 160;

const ROUNDING: [&str; 4] = ["nearest", "down", "up", "toward_zero"];
const PRECISION: [&str; 4] = ["single", "reserved", "double", "extended"];
const EXCEPTIONS: [&str; 6] = [
    "invalid",
    "denormal",
    "divide_by_zero",
    "overflow",
    "underflow",
    "precision",
];

/// Which registers `get_regs` returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegSet {
    /// The general-purpose registers: the output before #491, unchanged.
    Gp,
    /// x87 (st0-7, control, status, tags) and mxcsr.
    Fp,
    /// mxcsr and xmm0-15.
    Sse,
    /// mxcsr, ymm0-15 and the XSAVE header.
    Avx,
    /// All of them.
    All,
}

impl RegSet {
    pub fn parse(v: Option<&Value>) -> Result<Self> {
        Ok(match opt_str("set", v)? {
            None | Some("gp") => Self::Gp,
            Some("fp") => Self::Fp,
            Some("sse") => Self::Sse,
            Some("avx") => Self::Avx,
            Some("all") => Self::All,
            Some(s) => bail!("set {s:?} is not a register set: pass gp, fp, sse, avx or all"),
        })
    }
}

/// How `get_regs` shows xmm and ymm: `hex` alone, or `hex` plus lanes of one type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaneView {
    Hex,
    F32,
    F64,
    U32,
    U64,
    U8,
}

impl LaneView {
    pub fn parse(v: Option<&Value>, set: RegSet) -> Result<Self> {
        let Some(s) = opt_str("view", v)? else {
            return Ok(Self::Hex);
        };
        let view = Self::named(s).ok_or_else(|| {
            anyhow!("view {s:?} is not a lane view: pass hex, f32, f64, u32, u64 or u8")
        })?;
        if matches!(set, RegSet::Gp | RegSet::Fp) {
            bail!("view formats the vector registers (xmm, ymm): pass set sse, avx or all with it");
        }
        Ok(view)
    }

    fn named(s: &str) -> Option<Self> {
        Some(match s {
            "hex" => Self::Hex,
            "f32" => Self::F32,
            "f64" => Self::F64,
            "u32" => Self::U32,
            "u64" => Self::U64,
            "u8" => Self::U8,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Hex => "hex",
            Self::F32 => "f32",
            Self::F64 => "f64",
            Self::U32 => "u32",
            Self::U64 => "u64",
            Self::U8 => "u8",
        }
    }

    fn lane_bytes(self) -> usize {
        match self {
            Self::F64 | Self::U64 => 8,
            Self::F32 | Self::U32 => 4,
            Self::U8 | Self::Hex => 1,
        }
    }
}

fn opt_str<'a>(arg: &str, v: Option<&'a Value>) -> Result<Option<&'a str>> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(other) => bail!("{arg} must be a string, got {other}"),
    }
}

/// The XSAVE layout from CPUID leaf 0xD.
#[derive(Clone, Copy, Debug)]
struct XLayout {
    /// 0xD.0 `ebx`: the XSAVE area size for the features XCR0 enables.
    size: u32,
    /// 0xD.0 `ecx`: the size for every feature the CPU supports.
    max_size: u32,
    /// 0xD.0 `edx:eax`: the features the CPU supports (used when the kernel's own
    /// XCR0 is missing from the buffer).
    supported: u64,
    /// 0xD.2 `ebx`: the YMM_Hi128 component's offset in the standard format.
    ymm_offset: u32,
    /// 0xD.2 `eax`: its size, 256 when the CPU has AVX.
    ymm_size: u32,
}

impl XLayout {
    fn has_ymm(&self) -> bool {
        self.ymm_size == 256 && self.ymm_offset as usize >= XSTATE_BV + 64
    }
}

/// CPUID leaf 0xD, or `None` without XSAVE enabled by the OS (CPUID.1:ECX.OSXSAVE).
#[allow(unused_unsafe)]
fn xsave_layout() -> Option<XLayout> {
    use std::arch::x86_64::{__cpuid, __cpuid_count};
    let max_leaf = unsafe { __cpuid(0) }.eax;
    if max_leaf < 0xd || unsafe { __cpuid(1) }.ecx & (1 << 27) == 0 {
        return None;
    }
    let d0 = unsafe { __cpuid_count(0xd, 0) };
    let d2 = unsafe { __cpuid_count(0xd, 2) };
    Some(XLayout {
        size: d0.ebx,
        max_size: d0.ecx,
        supported: u64::from(d0.eax) | (u64::from(d0.edx) << 32),
        ymm_offset: d2.ebx,
        ymm_size: d2.eax,
    })
}

fn regset(op: libc::c_uint, tid: Pid, nt: usize, buf: &mut [u8]) -> Result<usize, Errno> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr() as *mut libc::c_void,
        iov_len: buf.len(),
    };
    let ret = unsafe {
        libc::ptrace(
            op,
            tid.as_raw(),
            nt as *const libc::c_void,
            &mut iov as *mut libc::iovec as *mut libc::c_void,
        )
    };
    if ret == -1 {
        Err(Errno::last())
    } else {
        Ok(iov.iov_len)
    }
}

/// `xmm0`'s 16 bytes (a `double` or `float` return value is in its low lanes).
pub(super) fn xmm0_of(tid: Pid) -> Result<[u8; 16]> {
    let fx = read_fxsave(tid)?;
    let mut x = [0u8; 16];
    x.copy_from_slice(&fx[160..176]);
    Ok(x)
}

fn read_fxsave(tid: Pid) -> Result<Vec<u8>> {
    read_fxsave_how(tid).map(|(buf, _)| buf)
}

/// The length of a 32-bit process's `NT_PRFPREG`: the i387 `user_i387_ia32_struct`.
const I387_FSAVE_LEN: usize = 108;

/// The FXSAVE area, and whether the thread is a 32-bit process's, read (and to be
/// written) with `PTRACE_GETFPREGS` / `PTRACE_SETFPREGS` (#899).
fn read_fxsave_how(tid: Pid) -> Result<(Vec<u8>, bool)> {
    let mut buf = vec![0u8; FXSAVE_LEN];
    let len = regset(libc::PTRACE_GETREGSET, tid, NT_PRFPREG, &mut buf)
        .map_err(|e| anyhow!("read the x87/SSE registers (NT_PRFPREG): {e}"))?;
    if len == FXSAVE_LEN {
        return Ok((buf, false));
    }
    if len != I387_FSAVE_LEN {
        bail!("read the x87/SSE registers (NT_PRFPREG): {len} bytes, not {FXSAVE_LEN}");
    }
    buf.fill(0);
    fpregs(libc::PTRACE_GETFPREGS, tid, &mut buf).map_err(|e| {
        anyhow!("read the x87/SSE registers of a 32-bit process (PTRACE_GETFPREGS): {e}")
    })?;
    Ok((buf, true))
}

/// `PTRACE_GETFPREGS` / `PTRACE_SETFPREGS`: the 512-byte FXSAVE area in the tracer's
/// (64-bit) layout, whatever the tracee's.
fn fpregs(op: libc::c_uint, tid: Pid, buf: &mut [u8]) -> Result<(), Errno> {
    debug_assert_eq!(buf.len(), FXSAVE_LEN);
    let ret = unsafe {
        libc::ptrace(
            op,
            tid.as_raw(),
            std::ptr::null_mut::<libc::c_void>(),
            buf.as_mut_ptr() as *mut libc::c_void,
        )
    };
    if ret == -1 {
        Err(Errno::last())
    } else {
        Ok(())
    }
}

/// The thread's XSAVE area, exactly as long as the kernel's regset (`PTRACE_SETREGSET`
/// takes back only that length). The buffer has room past CPUID's sizes, so the
/// returned `iov_len` is the regset's own size, never a truncation.
fn read_xstate(tid: Pid, layout: &XLayout) -> Result<Vec<u8>> {
    let room = layout.size.max(layout.max_size) as usize;
    let mut buf = vec![0u8; room.next_multiple_of(64) + 4096];
    let len = regset(libc::PTRACE_GETREGSET, tid, NT_X86_XSTATE, &mut buf)
        .map_err(|e| anyhow!("read the XSAVE area (NT_X86_XSTATE): {e}"))?;
    if len < XSTATE_BV + 64 {
        bail!("read the XSAVE area (NT_X86_XSTATE): only {len} bytes");
    }
    buf.truncate(len);
    Ok(buf)
}

/// The XCR0 the kernel exposes in the buffer's software bytes, else CPUID's supported set.
fn xcr0_of(xs: &[u8], layout: &XLayout) -> u64 {
    if u32_at(xs, SW_BYTES) == FP_XSTATE_MAGIC1 {
        u64_at(xs, SW_BYTES + 8)
    } else {
        layout.supported
    }
}

/// The XSAVE area with AVX state, or why there is none.
fn avx_xstate(tid: Pid) -> Result<std::result::Result<(Vec<u8>, XLayout), String>> {
    let Some(layout) = xsave_layout() else {
        return Ok(Err(
            "the CPU or kernel has no XSAVE (CPUID.1:ECX.OSXSAVE)".into()
        ));
    };
    if !layout.has_ymm() {
        return Ok(Err(
            "the CPU has no AVX (CPUID 0xD.2 gives no YMM_Hi128)".into()
        ));
    }
    let xs = read_xstate(tid, &layout)?;
    if xcr0_of(&xs, &layout) & XFEATURE_YMM == 0 {
        return Ok(Err(
            "the kernel does not enable AVX state (XCR0 bit 2)".into()
        ));
    }
    if xs.len() < layout.ymm_offset as usize + 256 {
        bail!(
            "the XSAVE area is {} bytes, short of YMM_Hi128 at {}+256",
            xs.len(),
            layout.ymm_offset
        );
    }
    Ok(Ok((xs, layout)))
}

/// The `get_regs` keys for `set` (not `gp`): `x87`, `mxcsr`, `xmm`, `ymm`, `xstate`.
pub(super) fn read_sets(tid: Pid, set: RegSet, view: LaneView) -> Result<Map<String, Value>> {
    let avx = if matches!(set, RegSet::Avx | RegSet::All) {
        match avx_xstate(tid)? {
            Ok(x) => Some(x),
            Err(why) if set == RegSet::Avx => {
                bail!("set avx: {why}; set sse reads xmm0-15")
            }
            Err(why) => {
                let mut out = read_legacy(&read_fxsave(tid)?, set, view);
                out.insert("xstate".into(), json!({ "avx": false, "note": why }));
                return Ok(out);
            }
        }
    } else {
        None
    };
    let Some((xs, layout)) = avx else {
        return Ok(read_legacy(&read_fxsave(tid)?, set, view));
    };
    let mut out = read_legacy(&xs[..FXSAVE_LEN], set, view);
    out.insert("ymm".into(), ymm_json(&xs, &layout, view));
    out.insert("xstate".into(), xstate_json(&xs, &layout));
    Ok(out)
}

fn read_legacy(fx: &[u8], set: RegSet, view: LaneView) -> Map<String, Value> {
    let mut out = Map::new();
    if matches!(set, RegSet::Fp | RegSet::All) {
        out.insert("x87".into(), x87_json(fx));
    }
    out.insert("mxcsr".into(), mxcsr_json(u32_at(fx, 24), u32_at(fx, 28)));
    if matches!(set, RegSet::Sse | RegSet::All) {
        let xmm = (0..16).map(|i| {
            let at = XMM_OFF + 16 * i;
            (format!("xmm{i}"), vector_json(&fx[at..at + 16], view))
        });
        out.insert("xmm".into(), Value::Object(xmm.collect()));
    }
    out
}

fn ymm_json(xs: &[u8], layout: &XLayout, view: LaneView) -> Value {
    // A component not in xstate_bv is in its initial state: the upper halves are zero.
    let live = u64_at(xs, XSTATE_BV) & XFEATURE_YMM != 0;
    let hi = layout.ymm_offset as usize;
    let ymm = (0..16).map(|i| {
        let mut b = xs[XMM_OFF + 16 * i..XMM_OFF + 16 * i + 16].to_vec();
        if live {
            b.extend_from_slice(&xs[hi + 16 * i..hi + 16 * i + 16]);
        } else {
            b.extend_from_slice(&[0; 16]);
        }
        (format!("ymm{i}"), vector_json(&b, view))
    });
    Value::Object(ymm.collect())
}

fn xstate_json(xs: &[u8], layout: &XLayout) -> Value {
    let bv = u64_at(xs, XSTATE_BV);
    let xcr0 = xcr0_of(xs, layout);
    let mut out = json!({
        "avx": true,
        "xstate_bv": format!("0x{bv:x}"),
        "xcr0": format!("0x{xcr0:x}"),
        "components": component_names(bv),
        "size": xs.len(),
        "cpuid_size": layout.size,
        "ymm_hi128_offset": layout.ymm_offset,
    });
    if xcr0 & XFEATURE_AVX512 != 0 {
        out["note"] = json!(
            "AVX-512 state (k0-k7, zmm upper halves, zmm16-31) is not read: get_regs stops at AVX2"
        );
    }
    out
}

fn component_names(bv: u64) -> Vec<String> {
    const NAMES: [&str; 10] = [
        "x87",
        "sse",
        "avx",
        "bndregs",
        "bndcsr",
        "opmask",
        "zmm_hi256",
        "hi16_zmm",
        "pt",
        "pkru",
    ];
    (0..64)
        .filter(|b| bv & (1u64 << b) != 0)
        .map(|b| {
            NAMES
                .get(b)
                .map_or_else(|| format!("bit{b}"), |n| n.to_string())
        })
        .collect()
}

fn x87_json(fx: &[u8]) -> Value {
    let fcw = u16_at(fx, 0);
    let fsw = u16_at(fx, 2);
    let ftw = fx[4];
    let top = usize::from((fsw >> 11) & 7);
    let mut out = json!({
        "fcw": format!("0x{fcw:04x}"),
        "fsw": format!("0x{fsw:04x}"),
        "ftw": format!("0x{ftw:02x}"),
        "fop": format!("0x{:04x}", u16_at(fx, 6)),
        "fip": format!("0x{:x}", u64_at(fx, 8)),
        "fdp": format!("0x{:x}", u64_at(fx, 16)),
        "top": top,
        "rounding": ROUNDING[usize::from((fcw >> 10) & 3)],
        "precision": PRECISION[usize::from((fcw >> 8) & 3)],
        "raised": exception_names(u32::from(fsw)),
        "unmasked": exception_names(u32::from(!fcw)),
        "stack_fault": fsw & 0x40 != 0,
    });
    for i in 0..8 {
        let b = &fx[ST_OFF + 16 * i..ST_OFF + 16 * i + 10];
        // The abridged tag word marks physical registers; st(i) is physical (top + i) & 7.
        let empty = ftw & (1 << ((top + i) & 7)) == 0;
        out[format!("st{i}")] = json!({
            "hex": hex_of(b),
            "f64": float_json(ext80_to_f64(b)),
            "empty": empty,
        });
    }
    out
}

fn mxcsr_json(v: u32, mask: u32) -> Value {
    json!({
        "value": v,
        "hex": format!("0x{v:04x}"),
        "rounding": ROUNDING[((v >> 13) & 3) as usize],
        "flush_to_zero": v & 0x8000 != 0,
        "denormals_are_zero": v & 0x40 != 0,
        "raised": exception_names(v),
        "unmasked": exception_names(!(v >> 7)),
        "mask": format!("0x{mask:04x}"),
    })
}

/// The names of exception bits 0-5 set in `bits`.
fn exception_names(bits: u32) -> Vec<&'static str> {
    EXCEPTIONS
        .iter()
        .enumerate()
        .filter(|(i, _)| bits & (1 << i) != 0)
        .map(|(_, n)| *n)
        .collect()
}

fn vector_json(b: &[u8], view: LaneView) -> Value {
    let mut out = json!({ "hex": hex_of(b) });
    if view != LaneView::Hex {
        out[view.name()] = Value::Array(lanes(b, view));
    }
    out
}

fn lanes(b: &[u8], view: LaneView) -> Vec<Value> {
    let chunks = b.chunks_exact(view.lane_bytes());
    match view {
        LaneView::F64 => chunks
            .map(|c| float_json(f64::from_le_bytes(c.try_into().unwrap())))
            .collect(),
        LaneView::F32 => chunks
            .map(|c| f32_json(f32::from_le_bytes(c.try_into().unwrap())))
            .collect(),
        LaneView::U64 => chunks
            .map(|c| json!(u64::from_le_bytes(c.try_into().unwrap())))
            .collect(),
        LaneView::U32 => chunks
            .map(|c| json!(u32::from_le_bytes(c.try_into().unwrap())))
            .collect(),
        LaneView::U8 | LaneView::Hex => chunks.map(|c| json!(c[0])).collect(),
    }
}

/// A float as a JSON number, or `"nan"`, `"inf"`, `"-inf"` (JSON has no such numbers).
fn float_json(x: f64) -> Value {
    if x.is_nan() {
        json!("nan")
    } else if x.is_infinite() {
        json!(if x > 0.0 { "inf" } else { "-inf" })
    } else {
        json!(x)
    }
}

/// An f32 lane at its shortest round-trip spelling (`1.1`, not `1.100000023841858`).
fn f32_json(x: f32) -> Value {
    if !x.is_finite() {
        return float_json(f64::from(x));
    }
    format!("{x}")
        .parse::<f64>()
        .map_or_else(|_| float_json(f64::from(x)), |v| json!(v))
}

/// Little-endian `b` as one `"0x..."` number, every digit of its width kept.
fn hex_of(b: &[u8]) -> String {
    let digits: String = b.iter().rev().map(|x| format!("{x:02x}")).collect();
    format!("0x{digits}")
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// An 80-bit x87 extended value (little-endian: 64-bit significand with its explicit
/// integer bit, then sign and 15-bit exponent) as the nearest f64: the f64 bits are
/// built with one round-half-even of the significand, in the subnormal range too.
pub(super) fn ext80_to_f64(b: &[u8]) -> f64 {
    let mant = u64::from_le_bytes(b[0..8].try_into().unwrap());
    let se = u16::from_le_bytes([b[8], b[9]]);
    let exp = i32::from(se & 0x7fff);
    let sign = u64::from(se >> 15) << 63;
    if exp == 0x7fff {
        return if mant << 1 == 0 {
            f64::from_bits(sign | f64::INFINITY.to_bits())
        } else {
            f64::NAN
        };
    }
    if mant == 0 {
        return f64::from_bits(sign);
    }
    // Normalize: the leading one at bit 63, worth 2^e (denormals use exponent 1 - bias).
    let lz = mant.leading_zeros();
    let m = mant << lz;
    let e = exp.max(1) - 16383 - lz as i32;
    let biased = e + 1023;
    // Bits of m dropped: 11 for a normal f64 (53 kept), more below the normal range.
    let shift = if biased >= 1 { 11 } else { 11 + (1 - biased) } as u32;
    if shift >= 128 {
        return f64::from_bits(sign);
    }
    let wide = u128::from(m);
    let mut kept = wide >> shift;
    let rem = wide & ((1u128 << shift) - 1);
    let half = 1u128 << (shift - 1);
    if rem > half || (rem == half && kept & 1 == 1) {
        kept += 1;
    }
    let bits = if biased >= 1 {
        // kept is 1.f with 53 bits; rounding may carry into a 54th.
        let (kept, biased) = if kept >> 53 != 0 {
            (kept >> 1, biased + 1)
        } else {
            (kept, biased)
        };
        if biased >= 0x7ff {
            return f64::from_bits(sign | f64::INFINITY.to_bits());
        }
        ((biased as u64) << 52) | (kept as u64 & ((1 << 52) - 1))
    } else {
        // Subnormal: kept is the fraction; a carry to 2^52 is the smallest normal.
        kept as u64
    };
    f64::from_bits(sign | bits)
}

/// `x` as an 80-bit x87 extended value, exactly (every f64 is representable).
pub(super) fn f64_to_ext80(x: f64) -> [u8; 10] {
    let bits = x.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as u16;
    let frac = bits & ((1 << 52) - 1);
    let (e80, mant) = if exp == 0x7ff {
        (0x7fff, (1 << 63) | (frac << 11))
    } else if exp == 0 {
        if frac == 0 {
            (0, 0)
        } else {
            let lz = frac.leading_zeros();
            (15372 - lz as u16, frac << lz)
        }
    } else {
        (exp + (16383 - 1023), (1 << 63) | (frac << 11))
    };
    let se = e80 | if bits >> 63 != 0 { 0x8000 } else { 0 };
    let mut out = [0u8; 10];
    out[..8].copy_from_slice(&mant.to_le_bytes());
    out[8..].copy_from_slice(&se.to_le_bytes());
    out
}

/// `name` as `prefix` followed by an index below `count` (`xmm7`), without leading zeros.
fn indexed(name: &str, prefix: &str, count: usize) -> Option<usize> {
    let digits = name.strip_prefix(prefix)?;
    if digits.is_empty()
        || !digits.bytes().all(|b| b.is_ascii_digit())
        || (digits.len() > 1 && digits.starts_with('0'))
    {
        return None;
    }
    digits.parse().ok().filter(|&n| n < count)
}

/// Whether `set_regs` writes `name` through the FP/SSE/AVX state, not the GP registers.
pub(super) fn is_fp_name(name: &str) -> bool {
    matches!(name, "fcw" | "fsw" | "ftw" | "fop" | "mxcsr")
        || indexed(name, "st", 8).is_some()
        || indexed(name, "xmm", 16).is_some()
        || indexed(name, "ymm", 16).is_some()
}

/// A checked FP/SSE/AVX write: bytes for the FXSAVE area and for YMM_Hi128.
#[derive(Debug, Default)]
pub(super) struct FpPlan {
    legacy: Vec<(usize, Vec<u8>)>,
    ymm_hi: Vec<(usize, Vec<u8>)>,
    mxcsr: Option<u32>,
}

/// Check every FP/SSE/AVX entry of a `set_regs` object; nothing is read or written.
pub(super) fn plan(given: &[(&String, &Value)]) -> Result<FpPlan> {
    let mut plan = FpPlan::default();
    let names: Vec<&str> = given.iter().map(|(n, _)| n.as_str()).collect();
    for &(name, v) in given {
        if let Some(n) = indexed(name, "xmm", 16) {
            if names.contains(&format!("ymm{n}").as_str()) {
                bail!("registers xmm{n} and ymm{n} overlap: set one of them");
            }
            plan.legacy
                .push((XMM_OFF + 16 * n, vector_value(name, v, 16)?));
        } else if let Some(n) = indexed(name, "ymm", 16) {
            let mut b = vector_value(name, v, 32)?;
            plan.ymm_hi.push((n, b.split_off(16)));
            plan.legacy.push((XMM_OFF + 16 * n, b));
        } else if let Some(n) = indexed(name, "st", 8) {
            plan.legacy
                .push((ST_OFF + 16 * n, st_value(name, v)?.to_vec()));
        } else {
            let (at, width) = match name.as_str() {
                "fcw" => (0, 2),
                "fsw" => (2, 2),
                "ftw" => (4, 1),
                "fop" => (6, 2),
                "mxcsr" => (24, 4),
                _ => bail!("unknown register {name:?}: get_regs lists the names set_regs takes"),
            };
            let n = reg_value(name, v)?;
            if n >> (8 * width) != 0 {
                bail!(
                    "register {name}: {v} is wider than {} bits{}",
                    8 * width,
                    if name == "ftw" {
                        " (the abridged tag word: one valid bit per register)"
                    } else {
                        ""
                    }
                );
            }
            if name == "mxcsr" {
                plan.mxcsr = Some(n as u32);
            }
            plan.legacy.push((at, n.to_le_bytes()[..width].to_vec()));
        }
    }
    Ok(plan)
}

/// The registers' state before an FP write, to put back if a later write fails.
pub(super) struct FpUndo {
    /// The regset written; `None`: the FXSAVE area of a 32-bit process, by
    /// `PTRACE_SETFPREGS`.
    nt: Option<usize>,
    buf: Vec<u8>,
}

impl FpUndo {
    pub(super) fn restore(mut self, tid: Pid) -> Result<()> {
        match self.nt {
            Some(nt) => regset(libc::PTRACE_SETREGSET, tid, nt, &mut self.buf).map(drop),
            None => fpregs(libc::PTRACE_SETFPREGS, tid, &mut self.buf),
        }
        .map_err(|e| anyhow!("restore the FP registers: {e}"))
    }
}

/// xmm8-15 (and ymm8-15) exist only in 64-bit code: refuse them for a 32-bit process.
fn check_i386_names(plan: &FpPlan) -> Result<()> {
    let high_xmm = plan
        .legacy
        .iter()
        .find(|(at, _)| *at >= XMM_OFF + 16 * 8 && *at < XMM_OFF + 16 * 16)
        .map(|(at, _)| (at - XMM_OFF) / 16);
    let high_ymm = plan.ymm_hi.iter().find(|(n, _)| *n >= 8).map(|(n, _)| *n);
    if let Some(n) = high_ymm.or(high_xmm) {
        let kind = if high_ymm.is_some() { "ymm" } else { "xmm" };
        bail!(
            "register {kind}{n}: a 32-bit process has {kind}0-{kind}7 only ({kind}8-{kind}15 \
             exist in 64-bit code)"
        );
    }
    Ok(())
}

/// Read-modify-write the thread's FP state with `plan`: `NT_PRFPREG` unless a ymm is
/// written, then `NT_X86_XSTATE`. Checks that need the current state (mxcsr against
/// `mxcsr_mask`, AVX being there) run before the one write.
pub(super) fn write(tid: Pid, plan: &FpPlan) -> Result<FpUndo> {
    let (before, i386) = read_fxsave_how(tid)?;
    if i386 {
        check_i386_names(plan)?;
    }
    if plan.ymm_hi.is_empty() {
        let mut fx = before.clone();
        check_mxcsr(&fx, plan.mxcsr)?;
        apply(&mut fx, &plan.legacy);
        if i386 {
            fpregs(libc::PTRACE_SETFPREGS, tid, &mut fx).map_err(|e| {
                anyhow!("write the x87/SSE registers of a 32-bit process (PTRACE_SETFPREGS): {e}")
            })?;
            return Ok(FpUndo {
                nt: None,
                buf: before,
            });
        }
        regset(libc::PTRACE_SETREGSET, tid, NT_PRFPREG, &mut fx)
            .map_err(|e| anyhow!("write the x87/SSE registers (NT_PRFPREG): {e}"))?;
        return Ok(FpUndo {
            nt: Some(NT_PRFPREG),
            buf: before,
        });
    }
    let (before, layout) =
        avx_xstate(tid)?.map_err(|why| anyhow!("cannot write ymm registers: {why}"))?;
    let mut xs = before.clone();
    check_mxcsr(&xs, plan.mxcsr)?;
    let bv = u64_at(&xs, XSTATE_BV);
    let hi = layout.ymm_offset as usize;
    if bv & XFEATURE_YMM == 0 {
        // AVX was in its initial state: make every upper half zero before marking it live.
        xs[hi..hi + 256].fill(0);
    }
    // The legacy area as read is complete (the kernel fills initial values), so x87 and
    // SSE are marked live too: the kernel takes a component only when its bit is set.
    let bv = bv | XFEATURE_X87 | XFEATURE_SSE | XFEATURE_YMM;
    xs[XSTATE_BV..XSTATE_BV + 8].copy_from_slice(&bv.to_le_bytes());
    apply(&mut xs, &plan.legacy);
    for (n, b) in &plan.ymm_hi {
        xs[hi + 16 * n..hi + 16 * n + 16].copy_from_slice(b);
    }
    regset(libc::PTRACE_SETREGSET, tid, NT_X86_XSTATE, &mut xs)
        .map_err(|e| anyhow!("write the XSAVE area (NT_X86_XSTATE): {e}"))?;
    Ok(FpUndo {
        nt: Some(NT_X86_XSTATE),
        buf: before,
    })
}

fn apply(buf: &mut [u8], edits: &[(usize, Vec<u8>)]) {
    for (at, b) in edits {
        buf[*at..*at + b.len()].copy_from_slice(b);
    }
}

/// Bits outside `mxcsr_mask` fault when the state is restored; the kernel refuses them.
fn check_mxcsr(fx: &[u8], mxcsr: Option<u32>) -> Result<()> {
    let Some(v) = mxcsr else { return Ok(()) };
    let mask = match u32_at(fx, 28) {
        0 => 0xffbf,
        m => m,
    };
    if v & !mask != 0 {
        bail!(
            "register mxcsr: 0x{v:x} sets bits outside mxcsr_mask 0x{mask:x} (reserved bits \
             fault when the state is restored)"
        );
    }
    Ok(())
}

/// A `width`-byte vector register value, little-endian: a `"0x..."` string of at most
/// `2 * width` hex digits, or one lane view (`{"f64": [..]}`) with exactly its lane count.
fn vector_value(name: &str, v: &Value, width: usize) -> Result<Vec<u8>> {
    if let Some(s) = v.as_str() {
        return hex_value(name, s, width);
    }
    let bad = || {
        anyhow!(
            "register {name}: {v} is not a vector value; pass a \"0x...\" string of at most {} \
             hex digits or one lane view such as {{\"f64\": [..]}} (hex, f32, f64, u8, u32, u64)",
            2 * width
        )
    };
    let obj = v.as_object().filter(|o| o.len() == 1).ok_or_else(bad)?;
    let (key, lanes) = obj.iter().next().ok_or_else(bad)?;
    let view = LaneView::named(key).ok_or_else(bad)?;
    if view == LaneView::Hex {
        return hex_value(name, lanes.as_str().ok_or_else(bad)?, width);
    }
    let want = width / view.lane_bytes();
    let arr = lanes
        .as_array()
        .ok_or_else(|| anyhow!("register {name}: {key} takes an array of {want} lanes"))?;
    if arr.len() != want {
        bail!(
            "register {name}: {key} takes {want} lanes, got {}",
            arr.len()
        );
    }
    let mut out = Vec::with_capacity(width);
    for (i, lane) in arr.iter().enumerate() {
        let bad_lane = |why: &str| anyhow!("register {name}: {key} lane {i} {lane} {why}");
        match view {
            LaneView::F64 => {
                let x = lane_float(lane).ok_or_else(|| bad_lane("is not a number"))?;
                out.extend_from_slice(&x.to_le_bytes());
            }
            LaneView::F32 => {
                let x = lane_float(lane).ok_or_else(|| bad_lane("is not a number"))?;
                let f = x as f32;
                if x.is_finite() && f.is_infinite() {
                    return Err(bad_lane("is out of f32 range"));
                }
                out.extend_from_slice(&f.to_le_bytes());
            }
            _ => {
                let bits = 8 * view.lane_bytes();
                let n = lane
                    .as_u64()
                    .filter(|n| bits == 64 || n >> bits == 0)
                    .ok_or_else(|| bad_lane(&format!("is not an unsigned {bits}-bit integer")))?;
                out.extend_from_slice(&n.to_le_bytes()[..view.lane_bytes()]);
            }
        }
    }
    Ok(out)
}

/// A float lane: a JSON number, or `"nan"`, `"inf"`, `"-inf"` as `get_regs` gives them.
fn lane_float(v: &Value) -> Option<f64> {
    if let Some(x) = v.as_f64() {
        return Some(x);
    }
    match v.as_str()?.to_ascii_lowercase().as_str() {
        "nan" => Some(f64::NAN),
        "inf" | "+inf" => Some(f64::INFINITY),
        "-inf" => Some(f64::NEG_INFINITY),
        _ => None,
    }
}

/// `"0x..."` with 1 to `2 * width` hex digits as `width` little-endian bytes.
fn hex_value(name: &str, s: &str, width: usize) -> Result<Vec<u8>> {
    let digits = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| {
            anyhow!(
                "register {name}: {s:?} is not a \"0x...\" string of at most {} hex digits",
                2 * width
            )
        })?;
    if digits.len() > 2 * width {
        bail!(
            "register {name}: {s:?} has {} hex digits; {name} holds {} ({} bits)",
            digits.len(),
            2 * width,
            8 * width
        );
    }
    let padded = format!("{digits:0>w$}", w = 2 * width);
    Ok((0..width)
        .map(|i| {
            let at = 2 * (width - 1 - i);
            u8::from_str_radix(&padded[at..at + 2], 16).unwrap()
        })
        .collect())
}

/// An st register: a `"0x..."` string of at most 20 hex digits (the 80 bits as
/// `get_regs` gives them) or a number, converted exactly from f64.
fn st_value(name: &str, v: &Value) -> Result<[u8; 10]> {
    if let Some(s) = v.as_str() {
        if let Some(x) = lane_float(v) {
            return Ok(f64_to_ext80(x));
        }
        let b = hex_value(name, s, 10)?;
        return Ok(b.try_into().unwrap());
    }
    let x = v.as_f64().ok_or_else(|| {
        anyhow!(
            "register {name}: {v} is not an x87 value; pass a number or a \"0x...\" string of \
             at most 20 hex digits (the 80 bits)"
        )
    })?;
    Ok(f64_to_ext80(x))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ext80_round_trips_f64() {
        for x in [
            0.0,
            -0.0,
            1.0,
            -1.5,
            3.0,
            42.0,
            f64::MAX,
            f64::MIN_POSITIVE,
            5e-324,
            1e-310,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            let e = f64_to_ext80(x);
            assert_eq!(ext80_to_f64(&e).to_bits(), x.to_bits(), "{x}");
        }
        assert!(ext80_to_f64(&f64_to_ext80(f64::NAN)).is_nan());
        // 1.0 in x87 extended: significand 0x8000000000000000, exponent 0x3fff.
        assert_eq!(hex_of(&f64_to_ext80(1.0)), "0x3fff8000000000000000");
        // 2^-16400 is an 80-bit value below every f64: it reads as 0.
        let mut tiny = [0u8; 10];
        tiny[7] = 0x80;
        assert_eq!(ext80_to_f64(&tiny), 0.0);
        // One rounding in the f64 subnormal range: the remainder below half rounds down
        // (#819 review: rounding to 53 bits first, then scaling, gave ...0002).
        let st = |hex: &str| hex_value("st0", hex, 10).unwrap();
        let sub = ext80_to_f64(&st("0x3bf8800000000017ffff"));
        assert_eq!(sub.to_bits(), 0x0000_0800_0000_0001);
        // A tie rounds to even, both ways.
        assert_eq!(
            ext80_to_f64(&st("0x3bf88000000000180000")).to_bits(),
            0x0000_0800_0000_0002
        );
        assert_eq!(
            ext80_to_f64(&st("0x3bf88000000000080000")).to_bits(),
            0x0000_0800_0000_0000
        );
        // A normal value rounding up across the 53-bit significand.
        assert_eq!(ext80_to_f64(&st("0x3fffffffffffffffffff")), 2.0);
        // Overflow to inf, half of the smallest subnormal ties to 0, a bit above rounds up.
        assert_eq!(ext80_to_f64(&st("0x7ffe8000000000000000")), f64::INFINITY);
        assert_eq!(
            ext80_to_f64(&st("0xbbcc8000000000000000")).to_bits(),
            1 << 63
        );
        assert_eq!(ext80_to_f64(&st("0x3bcc8000000000000001")).to_bits(), 1);
    }

    #[test]
    fn vector_values_are_checked_strictly() {
        let ok = |v: Value, w| vector_value("xmm0", &v, w).unwrap();
        let err = |v: Value, w| format!("{:#}", vector_value("xmm0", &v, w).unwrap_err());
        assert_eq!(ok(json!("0x1"), 16)[0], 1);
        assert_eq!(
            ok(json!({ "f64": [42.0, 0] }), 16)[..8],
            42f64.to_le_bytes()
        );
        assert_eq!(ok(json!({ "u8": vec![7; 32] }), 32), vec![7; 32]);
        assert_eq!(
            ok(json!({ "f64": ["nan", "-inf"] }), 16)[8..],
            f64::NEG_INFINITY.to_le_bytes()
        );
        assert!(err(json!({ "f64": [1.0] }), 16).contains("takes 2 lanes, got 1"));
        assert!(err(json!(format!("0x{}", "1".repeat(33))), 16).contains("has 33 hex digits"));
        assert!(err(json!("12"), 16).contains("not a \"0x...\" string"));
        assert!(err(json!({ "f64": [1, 2], "u64": [1, 2] }), 16).contains("not a vector value"));
        assert!(err(json!({ "f16": [1] }), 16).contains("not a vector value"));
        assert!(err(json!({ "u32": [1, 2, 3, 4294967296u64] }), 16).contains("lane 3"));
        assert!(err(json!({ "u8": vec![-1; 16] }), 16).contains("unsigned 8-bit"));
        assert!(err(json!({ "f32": [1e300, 0, 0, 0] }), 16).contains("out of f32 range"));
        assert!(err(json!(1.5), 16).contains("not a vector value"));
    }

    #[test]
    fn fp_names_and_plans() {
        for n in ["xmm0", "xmm15", "ymm9", "st7", "mxcsr", "fcw", "ftw"] {
            assert!(is_fp_name(n), "{n}");
        }
        for n in ["xmm16", "xmm01", "ymm", "st8", "zmm0", "k1", "rax"] {
            assert!(!is_fp_name(n), "{n}");
        }
        let x = "xmm3".to_string();
        let y = "ymm3".to_string();
        let v = json!("0x1");
        let e = plan(&[(&x, &v), (&y, &v)]).unwrap_err();
        assert!(format!("{e:#}").contains("overlap"), "{e:#}");
        let f = "ftw".to_string();
        let w = json!(0x100);
        assert!(format!("{:#}", plan(&[(&f, &w)]).unwrap_err()).contains("wider than 8 bits"));
        let m = "mxcsr".to_string();
        let p = plan(&[(&m, &json!("0x3f80"))]).unwrap();
        assert_eq!(p.mxcsr, Some(0x3f80));
        let mut fx = vec![0u8; FXSAVE_LEN];
        fx[28..32].copy_from_slice(&0xffffu32.to_le_bytes());
        assert!(check_mxcsr(&fx, Some(0xffff)).is_ok());
        assert!(check_mxcsr(&fx, Some(0x1_0000)).is_err());
    }

    #[test]
    fn mxcsr_and_x87_decode() {
        let m = mxcsr_json(0x7f80 | 0x8040 | 0x21, 0xffff);
        assert_eq!(m["rounding"], "toward_zero");
        assert_eq!(m["flush_to_zero"], true);
        assert_eq!(m["denormals_are_zero"], true);
        assert_eq!(m["raised"], json!(["invalid", "precision"]));
        assert_eq!(m["unmasked"], json!([]));
        assert_eq!(mxcsr_json(0x1f80, 0xffff)["rounding"], "nearest");
        let mut fx = vec![0u8; FXSAVE_LEN];
        fx[0..2].copy_from_slice(&0x0f7fu16.to_le_bytes());
        // top = 7: st0 is physical register 7, the only valid one.
        fx[2..4].copy_from_slice(&(7u16 << 11).to_le_bytes());
        fx[4] = 0x80;
        fx[ST_OFF..ST_OFF + 10].copy_from_slice(&f64_to_ext80(2.5));
        let x = x87_json(&fx);
        assert_eq!(x["rounding"], "toward_zero");
        assert_eq!(x["precision"], "extended");
        assert_eq!(x["st0"]["f64"], 2.5);
        assert_eq!(x["st0"]["empty"], false);
        assert_eq!(x["st1"]["empty"], true);
        let v = vector_json(&[0x80, 0x3f, 0, 0], LaneView::U8);
        assert_eq!(v["hex"], "0x00003f80");
        let f = vector_json(&1.1f32.to_le_bytes(), LaneView::F32);
        assert_eq!(f["f32"], json!([1.1]));
    }
}
