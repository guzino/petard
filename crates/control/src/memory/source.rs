// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `ProcPtraceSource`: debuggee byte reads that are legal from any thread.
//!
//! `process_vm_readv` first, then `/proc/<pid>/mem` per page. Neither is a ptrace
//! request, so the surface can read without the tracer thread or the `AppState`
//! lock. Pages that stay unreadable become holes instead of failing the range,
//! and software breakpoint bytes are replaced with the originals from the shadow.

use super::MemRegion;
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::IoSliceMut;
use std::os::unix::fs::FileExt;

const PAGE: u64 = 4096;
const INT3: u8 = 0xCC;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hole {
    pub addr: u64,
    pub addr_hex: String,
    pub len: u64,
    /// `unmapped`, `eperm` (mapping not readable), or `eio` (read failed).
    pub reason: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MaskedBreakpoint {
    pub addr: u64,
    pub addr_hex: String,
    pub original: u8,
}

/// Bytes for `[addr, addr + len)`; hole bytes are zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadChunk {
    pub addr: u64,
    pub bytes: Vec<u8>,
    pub holes: Vec<Hole>,
    pub masked: Vec<MaskedBreakpoint>,
}

impl ReadChunk {
    pub fn fully_unreadable(&self) -> bool {
        self.holes.iter().map(|h| h.len).sum::<u64>() == self.bytes.len() as u64
    }
}

pub struct ProcPtraceSource;

impl ProcPtraceSource {
    /// Reads, splits unreadable pages into holes, then masks breakpoints.
    /// `regions` classifies holes and skips pages without `r`; `len` must be > 0
    /// and `addr + len` must not overflow (callers validate).
    pub fn read(
        pid: i32,
        addr: u64,
        len: usize,
        regions: &[MemRegion],
        bp_shadow: &BTreeMap<u64, u8>,
    ) -> ReadChunk {
        let mut bytes = vec![0u8; len];
        let mut holes: Vec<Hole> = Vec::new();
        let unreadable = regions_without_read(regions, addr, len as u64);
        if unreadable.is_empty() && vm_read(pid, addr, &mut bytes) {
            let masked = mask_breakpoints(addr, &mut bytes, bp_shadow);
            return ReadChunk {
                addr,
                bytes,
                holes,
                masked,
            };
        }
        let mem = std::fs::File::open(format!("/proc/{pid}/mem")).ok();
        // Near the top of the address space the window ends at u64::MAX.
        let end = addr.saturating_add(len as u64);
        bytes.truncate((end - addr) as usize);
        let mut cur = addr;
        while cur < end {
            let next = ((cur / PAGE) + 1).saturating_mul(PAGE).min(end);
            let off = (cur - addr) as usize;
            let slice = &mut bytes[off..off + (next - cur) as usize];
            let reason = match region_at(regions, cur) {
                Some(r) if !r.perms.starts_with('r') => Some("eperm"),
                found => {
                    if vm_read(pid, cur, slice)
                        || mem
                            .as_ref()
                            .is_some_and(|f| f.read_exact_at(slice, cur).is_ok())
                    {
                        None
                    } else {
                        slice.fill(0);
                        Some(if found.is_some() { "eio" } else { "unmapped" })
                    }
                }
            };
            if let Some(reason) = reason {
                push_hole(&mut holes, cur, next - cur, reason);
            }
            cur = next;
        }
        let masked = mask_breakpoints(addr, &mut bytes, bp_shadow);
        ReadChunk {
            addr,
            bytes,
            holes,
            masked,
        }
    }
}

fn vm_read(pid: i32, addr: u64, buf: &mut [u8]) -> bool {
    let want = buf.len();
    let local = IoSliceMut::new(buf);
    let remote = nix::sys::uio::RemoteIoVec {
        base: addr as usize,
        len: want,
    };
    matches!(
        nix::sys::uio::process_vm_readv(nix::unistd::Pid::from_raw(pid), &mut [local], &[remote]),
        Ok(n) if n == want
    )
}

fn region_at(regions: &[MemRegion], addr: u64) -> Option<&MemRegion> {
    regions.iter().find(|r| r.start <= addr && addr < r.end)
}

fn regions_without_read(regions: &[MemRegion], addr: u64, len: u64) -> Vec<&MemRegion> {
    let end = addr.saturating_add(len);
    regions
        .iter()
        .filter(|r| r.start < end && addr < r.end && !r.perms.starts_with('r'))
        .collect()
}

pub(crate) fn push_hole(holes: &mut Vec<Hole>, addr: u64, len: u64, reason: &'static str) {
    if let Some(last) = holes.last_mut() {
        if last.reason == reason && last.addr + last.len == addr {
            last.len += len;
            return;
        }
    }
    holes.push(Hole {
        addr,
        addr_hex: format!("0x{addr:x}"),
        len,
        reason,
    });
}

/// Replaces planted `int3` bytes with the originals. A site whose original is
/// already restored (the target is stopped on it) reads correctly and is not listed.
pub fn mask_breakpoints(
    addr: u64,
    bytes: &mut [u8],
    bp_shadow: &BTreeMap<u64, u8>,
) -> Vec<MaskedBreakpoint> {
    let end = addr.saturating_add(bytes.len() as u64);
    let mut masked = Vec::new();
    for (&bp, &original) in bp_shadow.range(addr..end) {
        let i = (bp - addr) as usize;
        if bytes[i] == INT3 {
            bytes[i] = original;
            masked.push(MaskedBreakpoint {
                addr: bp,
                addr_hex: format!("0x{bp:x}"),
                original,
            });
        }
    }
    masked
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::parse_maps_text;

    #[test]
    fn masks_only_planted_int3_inside_the_range() {
        let shadow: BTreeMap<u64, u8> = [(0x1000, 0x55), (0x1002, 0x48), (0x2000, 0x90)]
            .into_iter()
            .collect();
        let mut bytes = vec![0xCC, 0x89, 0x48, 0xCC];
        let masked = mask_breakpoints(0x1000, &mut bytes, &shadow);
        assert_eq!(bytes, vec![0x55, 0x89, 0x48, 0xCC]);
        assert_eq!(masked.len(), 1, "0x1002 already holds its original");
        assert_eq!(masked[0].addr_hex, "0x1000");
    }

    #[test]
    fn holes_merge_and_classify_against_regions() {
        let mut holes = Vec::new();
        push_hole(&mut holes, 0x1000, 0x1000, "eperm");
        push_hole(&mut holes, 0x2000, 0x1000, "eperm");
        push_hole(&mut holes, 0x3000, 0x1000, "unmapped");
        assert_eq!(holes.len(), 2);
        assert_eq!(holes[0].len, 0x2000);

        let regions = parse_maps_text(
            "00001000-00002000 rw-p 00000000 00:00 0\n00002000-00003000 ---p 00000000 00:00 0\n",
        );
        assert_eq!(regions_without_read(&regions, 0x1800, 0x1000).len(), 1);
        assert!(regions_without_read(&regions, 0x1000, 0x1000).is_empty());
    }

    #[test]
    fn reads_own_process_with_a_protected_page_as_a_hole() {
        let len = 3 * PAGE as usize;
        let p = unsafe {
            let base = libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            assert_ne!(base, libc::MAP_FAILED);
            let p = base as *mut u8;
            std::ptr::write_bytes(p, 0x11, PAGE as usize);
            std::ptr::write_bytes(p.add(2 * PAGE as usize), 0x33, PAGE as usize);
            assert_eq!(
                libc::mprotect(
                    p.add(PAGE as usize) as *mut _,
                    PAGE as usize,
                    libc::PROT_NONE
                ),
                0
            );
            p
        };
        let pid = std::process::id() as i32;
        let regions = crate::memory::read_regions(pid).unwrap();
        let a = p as u64;
        let chunk = ProcPtraceSource::read(
            pid,
            a + PAGE - 2,
            PAGE as usize + 4,
            &regions,
            &BTreeMap::new(),
        );
        assert_eq!(&chunk.bytes[..2], &[0x11, 0x11]);
        assert_eq!(&chunk.bytes[chunk.bytes.len() - 2..], &[0x33, 0x33]);
        assert_eq!(chunk.holes.len(), 1);
        assert_eq!(
            (
                chunk.holes[0].addr,
                chunk.holes[0].len,
                chunk.holes[0].reason
            ),
            (a + PAGE, PAGE, "eperm")
        );
        assert!(!chunk.fully_unreadable());
        unsafe { libc::munmap(p as *mut _, len) };
    }
}
