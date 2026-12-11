// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `asan_shadow` and `asan_poison` (#500): ASan's shadow memory of a stopped target,
//! read as "is this pointer valid, and if not, why", and written as ASan's own
//! `__asan_poison_memory_region` would. The mapping and byte rules are in
//! `crate::memory::asan`; writes go through `write_memory_for_op`, so they are ledger
//! write ops with an IR `Patch` node, as `write_memory` is.

use super::*;
use crate::memory::asan::{self as shadow, GRANULE};

/// `asan_shadow` reads at most this many application bytes.
const MAX_SHADOW_LEN: u64 = 64 * 1024;
/// `asan_poison` covers at most this many application bytes.
const MAX_POISON_LEN: u64 = 1 << 20;
/// `region` looks this many granules each side of the byte it describes.
const REGION_GRANULES: u64 = 512;

impl DebugSession {
    /// The target's shadow offset and where it came from. ASan sets
    /// `__asan_shadow_memory_dynamic_address` to the shadow base at start-up, also for
    /// a fixed shadow; the x86-64 default is used when it is not there or not set yet.
    /// Refuses a target without the ASan runtime.
    fn asan_shadow_offset(&mut self, tool: &str) -> Result<(u64, &'static str)> {
        let via = self.mem_pid()?;
        let resolver = self.resolver()?;
        if !resolver.has_symbol("__asan_init") {
            bail!(
                "{tool} needs an AddressSanitizer target: no loaded module defines \
                 __asan_init (build with -fsanitize=address)"
            );
        }
        if let Ok(at) = resolver.resolve_str("__asan_shadow_memory_dynamic_address") {
            let mut word = [0u8; 8];
            if read_proc_mem(via, at, &mut word).is_ok() {
                let v = u64::from_le_bytes(word);
                // 0: not initialized yet; all ones: ASan's "not set" sentinel.
                if v != 0 && v != u64::MAX {
                    return Ok((v, "__asan_shadow_memory_dynamic_address"));
                }
            }
        }
        Ok((shadow::DEFAULT_SHADOW_OFFSET, "x86-64 default"))
    }

    /// `asan_shadow {addr, len}`: whether every byte of `[addr, addr + len)` is
    /// addressable, the first one that is not and why, the run of granules with the
    /// same shadow around it, and up to three lines of the shadow as ASan prints it.
    pub fn asan_shadow(&mut self, addr: u64, len: u64) -> Result<Value> {
        if len == 0 || len > MAX_SHADOW_LEN {
            bail!("len must be 1..={MAX_SHADOW_LEN}, got {len}");
        }
        let (offset, source) = self.asan_shadow_offset("asan_shadow")?;
        shadow::check_app_range(addr, len, offset).map_err(|e| anyhow!(e))?;
        let via = self.mem_pid()?;
        let g0 = addr & !(GRANULE - 1);
        let g_end = (addr + len).div_ceil(GRANULE) * GRANULE;
        let mut sh = vec![0u8; ((g_end - g0) / GRANULE) as usize];
        let sh_at = shadow::shadow_addr(g0, offset);
        read_proc_mem(via, sh_at, &mut sh).map_err(|e| {
            anyhow!("the shadow of 0x{addr:x} (at 0x{sh_at:x}) is not readable: {e:#}")
        })?;
        let shadow_of = |b: u64| sh[((b - g0) / GRANULE) as usize];
        let first_bad = (addr..addr + len).find(|&b| !shadow::byte_addressable(b, shadow_of(b)));
        let focus = first_bad.unwrap_or(addr);
        let focus_shadow = shadow_of(focus);
        let mut out = serde_json::json!({
            "addr": addr,
            "addr_hex": format!("0x{addr:x}"),
            "len": len,
            "addressable": first_bad.is_none(),
            "shadow_addr_hex": format!("0x{:x}", shadow::shadow_addr(addr, offset)),
            "shadow_offset_hex": format!("0x{offset:x}"),
            "shadow_offset_source": source,
            "region": self.shadow_region(via, focus, focus_shadow, offset),
            "map": self.shadow_map(via, focus, offset),
        });
        if let Some(bad) = first_bad {
            out["first_bad"] = format!("0x{bad:x}").into();
            out["reason"] = shadow::describe(focus_shadow).into();
        }
        Ok(out)
    }

    /// The run of granules around `focus` whose shadow byte is `s` (one granule for a
    /// partially addressable one), at most `REGION_GRANULES` each side.
    fn shadow_region(&self, via: Pid, focus: u64, s: u8, offset: u64) -> Value {
        let g = focus & !(GRANULE - 1);
        let mut start = g;
        let mut end = g + GRANULE;
        let mut capped = false;
        if !(1..=7).contains(&s) {
            let lo = g.saturating_sub(REGION_GRANULES * GRANULE);
            let hi = g.saturating_add(REGION_GRANULES * GRANULE);
            let mut window = vec![0u8; ((hi - lo) / GRANULE) as usize];
            let readable = shadow::check_app_range(lo, hi - lo, offset).is_ok()
                && read_proc_mem(via, shadow::shadow_addr(lo, offset), &mut window).is_ok();
            if readable {
                let at = ((g - lo) / GRANULE) as usize;
                let mut i = at;
                while i > 0 && window[i - 1] == s {
                    i -= 1;
                }
                let mut j = at + 1;
                while j < window.len() && window[j] == s {
                    j += 1;
                }
                start = lo + i as u64 * GRANULE;
                end = lo + j as u64 * GRANULE;
                capped = i == 0 || j == window.len();
            }
        }
        let mut region = serde_json::json!({
            "start": format!("0x{start:x}"),
            "end": format!("0x{end:x}"),
            "class": shadow::describe(s),
        });
        if capped {
            region["capped"] = true.into();
        }
        region
    }

    /// Up to three lines of 8 shadow bytes (64 application bytes each), the line of
    /// `focus` in the middle and its granule in brackets, as ASan's reports show them.
    fn shadow_map(&self, via: Pid, focus: u64, offset: u64) -> Vec<String> {
        const LINE: u64 = 8 * GRANULE;
        let line_of = focus & !(LINE - 1);
        let read_line = |base: u64| -> Option<[u8; 8]> {
            shadow::check_app_range(base, LINE, offset).ok()?;
            let mut b = [0u8; 8];
            read_proc_mem(via, shadow::shadow_addr(base, offset), &mut b).ok()?;
            Some(b)
        };
        let focus_g = (focus & (LINE - 1)) / GRANULE;
        [
            line_of.checked_sub(LINE),
            Some(line_of),
            line_of.checked_add(LINE),
        ]
        .into_iter()
        .flatten()
        .filter_map(|base| Some((base, read_line(base)?)))
        .map(|(base, bytes)| {
            let cells: Vec<String> = bytes
                .iter()
                .enumerate()
                .map(|(k, b)| {
                    if base == line_of && k as u64 == focus_g {
                        format!("[{b:02x}]")
                    } else {
                        format!("{b:02x}")
                    }
                })
                .collect();
            format!("0x{base:x}: {}", cells.join(" "))
        })
        .collect()
    }

    /// `asan_poison {addr, len, unpoison}` before it writes: the shadow address, the
    /// new bytes in hex, the current ones, and what is reported. `addr` must start a
    /// granule; the tail granule follows ASan's rules (`memory::asan::poison_bytes`).
    pub fn plan_asan_poison(
        &mut self,
        addr: u64,
        len: u64,
        unpoison: bool,
    ) -> Result<(u64, String, Vec<u8>, Value)> {
        if len == 0 || len > MAX_POISON_LEN {
            bail!("len must be 1..={MAX_POISON_LEN}, got {len}");
        }
        let (offset, source) = self.asan_shadow_offset("asan_poison")?;
        if !addr.is_multiple_of(GRANULE) {
            let down = addr & !(GRANULE - 1);
            let up = down + GRANULE;
            bail!(
                "addr 0x{addr:x} is not 8-byte aligned: ASan poisons whole 8-byte granules \
                 from a granule start. Use addr 0x{down:x} len {} to cover it from the granule \
                 it is in, or addr 0x{up:x} len {} to start at the next granule",
                len + (addr - down),
                len.saturating_sub(up - addr).max(1)
            );
        }
        shadow::check_app_range(addr, len, offset).map_err(|e| anyhow!(e))?;
        let via = self.mem_pid()?;
        let at = shadow::shadow_addr(addr, offset);
        let mut old = vec![0u8; len.div_ceil(GRANULE) as usize];
        read_proc_mem(via, at, &mut old).map_err(|e| {
            anyhow!("the shadow of 0x{addr:x} (at 0x{at:x}) is not readable: {e:#}")
        })?;
        let (new, note) = shadow::poison_bytes(len, &old, unpoison);
        // `addr` / `addr_hex` are the application address asked for; the shadow write's
        // own address is `shadow_addr` / `shadow_addr_hex` (#832 review: `addr` was the
        // shadow address while `addr_hex` was the application one).
        let mut info = serde_json::json!({
            "addr": addr,
            "addr_hex": format!("0x{addr:x}"),
            "shadow_addr": at,
            "len": len,
            "unpoison": unpoison,
            "shadow_addr_hex": format!("0x{at:x}"),
            "shadow_offset_source": source,
            "granules": new.len(),
            "shadow_before": hex::encode(&old),
            "shadow_after": hex::encode(&new),
        });
        if let Some(note) = note {
            info["tail_note"] = note.into();
        }
        if let Some(w) = shadow::shadow_change_warning(&old, &new, unpoison) {
            info["warning"] = w.into();
        }
        Ok((at, hex::encode(&new), old, info))
    }
}
