// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! AddressSanitizer shadow memory (#500): the x86-64 Linux mapping, the names of its
//! magic bytes, and what reading or poisoning a range of application memory means in
//! shadow bytes. The target is read and written by the caller (`asan_shadow`,
//! `asan_poison` in `debug/asan_shadow.rs`); this module is pure.

/// ASan's shadow granule: one shadow byte describes 8 bytes of application memory.
pub const GRANULE: u64 = 8;

/// The x86-64 Linux shadow offset of a fixed-shadow build:
/// `shadow = (addr >> 3) + 0x7fff8000`.
pub const DEFAULT_SHADOW_OFFSET: u64 = 0x7fff_8000;

/// The highest x86-64 user address (47-bit).
const MAX_USER_ADDR: u64 = 0x7fff_ffff_ffff;

/// `(addr >> 3) + offset`.
pub fn shadow_addr(addr: u64, offset: u64) -> u64 {
    (addr >> 3).wrapping_add(offset)
}

/// Whether `[addr, addr + len)` is application memory in ASan's x86-64 layout with this
/// shadow offset: low memory below the shadow (`0 ..= offset - 1`) or high memory above
/// it (`shadow(MAX_USER_ADDR) + 1 ..= MAX_USER_ADDR`). The shadow and the gap between
/// have no shadow of their own. An error names the two ranges.
pub fn check_app_range(addr: u64, len: u64, offset: u64) -> Result<(), String> {
    let last = addr
        .checked_add(len.saturating_sub(1))
        .ok_or_else(|| format!("0x{addr:x} + {len} overflows"))?;
    let low_end = offset.saturating_sub(1);
    let high_beg = shadow_addr(MAX_USER_ADDR, offset) + 1;
    let low = last <= low_end;
    let high = addr >= high_beg && last <= MAX_USER_ADDR;
    if low || high {
        return Ok(());
    }
    Err(format!(
        "0x{addr:x}..0x{:x} is not application memory in ASan's x86-64 layout (low memory \
         0x0..0x{low_end:x}, high memory 0x{high_beg:x}..0x{MAX_USER_ADDR:x}); the shadow \
         itself and the gap have no shadow",
        last + 1
    ))
}

/// What a magic (negative) shadow byte marks, as ASan's report legend names it.
pub fn magic_name(s: u8) -> Option<&'static str> {
    Some(match s {
        // ASan marks both sides of a heap chunk fa; fb is its legend's right redzone.
        0xfa => "heap redzone",
        0xfb => "heap right redzone",
        0xfd => "freed heap",
        0xf1 => "stack left redzone",
        0xf2 => "stack mid redzone",
        0xf3 => "stack right redzone",
        0xf5 => "stack after return",
        0xf8 => "stack use after scope",
        0xf9 => "global redzone",
        0xf6 => "global init order",
        0xf7 => "user poisoned",
        0xfc => "container overflow",
        0xac => "array cookie",
        0xbb => "intra-object redzone",
        0xca => "left alloca redzone",
        0xcb => "right alloca redzone",
        0xfe => "ASan internal",
        _ => return None,
    })
}

/// A shadow byte in words: `addressable (00)`, `partial: first 5 of 8 bytes
/// addressable (05)`, `freed heap (fd)`, `unknown poison (e0)`.
pub fn describe(s: u8) -> String {
    match s {
        0 => "addressable (00)".into(),
        1..=7 => format!("partial: first {s} of 8 bytes addressable ({s:02x})"),
        _ => match magic_name(s) {
            Some(name) => format!("{name} ({s:02x})"),
            None => format!("unknown poison ({s:02x})"),
        },
    }
}

/// Whether the byte at `addr` is addressable, given the shadow byte of its granule.
pub fn byte_addressable(addr: u64, shadow: u8) -> bool {
    match shadow {
        0 => true,
        1..=7 => (addr & 7) < u64::from(shadow),
        _ => false,
    }
}

/// The new shadow bytes for the granules from the 8-aligned `addr` that cover `len`
/// bytes, given their current bytes `old`, as ASan's `__asan_poison_memory_region` /
/// `__asan_unpoison_memory_region` would write them:
/// - poison: whole granules become `f7`; a last partial granule (`len % 8 = r`) is
///   poisoned only when no byte from `r` on is addressable now (its shadow is 1..=r),
///   since shadow cannot mark a prefix of a granule unaddressable, else it is kept;
/// - unpoison: whole granules become `00`; a last partial granule (`r` bytes) that is
///   not already fully addressable (`00`) becomes `max(r, current)` read as a signed
///   byte, so `r` over any poison and a wider partial value kept; a `00` one stays `00`.
///
/// Returns the bytes and, when the tail granule was kept, why.
pub fn poison_bytes(len: u64, old: &[u8], unpoison: bool) -> (Vec<u8>, Option<String>) {
    let full = (len / GRANULE) as usize;
    let tail = (len % GRANULE) as u8;
    let mut new = old.to_vec();
    for b in new.iter_mut().take(full) {
        *b = if unpoison { 0 } else { 0xf7 };
    }
    let mut note = None;
    if tail > 0 {
        if let Some(b) = new.get_mut(full) {
            let cur = *b;
            if unpoison {
                // As `__asan_unpoison_memory_region`: `if (end.value != 0)`.
                if cur != 0 {
                    *b = (cur as i8).max(tail as i8) as u8;
                }
            } else if (1..=tail).contains(&cur) {
                *b = 0xf7;
            } else if (cur as i8) < 0 {
                // Already poisoned or a redzone: its bytes are unaddressable as asked.
                note = Some(format!(
                    "the last {tail} byte(s) are already unaddressable (their granule's shadow \
                     is {cur:02x}) and were left as they were"
                ));
            } else {
                note = Some(format!(
                    "the last {tail} byte(s) were left as they were: their granule's shadow is \
                     {cur:02x}, and ASan's shadow cannot mark the first {tail} bytes of a granule \
                     unaddressable while later ones stay addressable"
                ));
            }
        }
    }
    (new, note)
}

/// When a shadow write changes ASan's own markings (freed heap, heap redzones, stack
/// redzones and scopes, global redzones), naming each kind (with its granule count).
/// Unpoisoning makes them addressable, so ASan stops reporting bugs there; poisoning
/// replaces them with user poison (`f7`), so a bad access there is still caught but
/// reported as use-after-poison instead of its own kind.
pub fn shadow_change_warning(old: &[u8], new: &[u8], unpoison: bool) -> Option<String> {
    let mut cleared: Vec<(u8, usize)> = Vec::new();
    for (&o, &n) in old.iter().zip(new) {
        let asans_own = matches!(
            o,
            0xfa | 0xfb | 0xfd | 0xf1 | 0xf2 | 0xf3 | 0xf5 | 0xf8 | 0xf9
        );
        if asans_own && o != n {
            match cleared.iter_mut().find(|(b, _)| *b == o) {
                Some((_, count)) => *count += 1,
                None => cleared.push((o, 1)),
            }
        }
    }
    if cleared.is_empty() {
        return None;
    }
    let names: Vec<String> = cleared
        .iter()
        .map(|(b, n)| format!("{} x{n}", describe(*b)))
        .collect();
    let names = names.join(", ");
    Some(if unpoison {
        format!(
            "unpoisoning cleared ASan's own shadow ({names}): ASan will no longer detect bad \
             accesses there"
        )
    } else {
        format!(
            "poisoning replaced ASan's own shadow ({names}) with user poison (f7): bad \
             accesses there are still detected, but reported as use-after-poison instead of \
             their own kind, and unpoisoning these bytes later makes them addressable"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shadow_mapping_and_layout() {
        assert_eq!(
            shadow_addr(0x602000000010, DEFAULT_SHADOW_OFFSET),
            0xc047fff8002
        );
        assert!(check_app_range(0x602000000010, 16, DEFAULT_SHADOW_OFFSET).is_ok());
        assert!(check_app_range(0x404000, 8, DEFAULT_SHADOW_OFFSET).is_ok());
        assert!(check_app_range(0x7fffffffe000, 0x2000, DEFAULT_SHADOW_OFFSET).is_ok());
        // The shadow itself (0x7fff8000..0x10007fff8000) has no shadow.
        let e = check_app_range(0x8000_0000, 8, DEFAULT_SHADOW_OFFSET).unwrap_err();
        assert!(e.contains("not application memory"), "{e}");
        assert!(check_app_range(0x7fff7ff8, 16, DEFAULT_SHADOW_OFFSET).is_err());
        assert!(check_app_range(u64::MAX - 3, 8, DEFAULT_SHADOW_OFFSET).is_err());
    }

    #[test]
    fn shadow_bytes_are_named() {
        assert_eq!(describe(0), "addressable (00)");
        assert_eq!(describe(5), "partial: first 5 of 8 bytes addressable (05)");
        assert_eq!(describe(0xfd), "freed heap (fd)");
        assert_eq!(describe(0xfa), "heap redzone (fa)");
        assert_eq!(describe(0xe0), "unknown poison (e0)");
        assert!(byte_addressable(0x1004, 5));
        assert!(!byte_addressable(0x1005, 5));
        assert!(!byte_addressable(0x1000, 0xf7));
    }

    #[test]
    fn poisoning_follows_asans_granule_rules() {
        // Two whole granules.
        assert_eq!(poison_bytes(16, &[0, 0], false), (vec![0xf7, 0xf7], None));
        // 12 bytes over addressable memory: the tail granule stays addressable.
        let (b, note) = poison_bytes(12, &[0, 0], false);
        assert_eq!(b, [0xf7, 0]);
        assert!(note.unwrap().contains("cannot mark the first 4 bytes"));
        // #832 nit: a tail granule already poisoned is not reported as un-markable.
        let (b, note) = poison_bytes(9, &[0, 0xf7], false);
        assert_eq!(b, [0xf7, 0xf7]);
        let note = note.unwrap();
        assert!(note.contains("already unaddressable"), "{note}");
        assert!(!note.contains("cannot mark"), "{note}");
        let (_, note) = poison_bytes(9, &[0, 0xfa], false);
        assert!(note.unwrap().contains("already unaddressable"));
        // 12 bytes when only 3 of the tail granule are addressable: it is poisoned.
        assert_eq!(poison_bytes(12, &[0, 3], false).0, [0xf7, 0xf7]);
        // Unpoison: whole granules 00, the tail r over poison, kept when wider.
        assert_eq!(poison_bytes(12, &[0xf7, 0xf7], true).0, [0, 4]);
        assert_eq!(poison_bytes(12, &[0xf7, 6], true).0, [0, 6]);
        // #832 review: a fully addressable tail granule stays 00; a partial one widens.
        assert_eq!(poison_bytes(12, &[0, 0], true).0, [0, 0]);
        assert_eq!(poison_bytes(12, &[0, 3], true).0, [0, 4]);
        assert_eq!(poison_bytes(12, &[0, 6], true).0, [0, 6]);
        assert_eq!(poison_bytes(4, &[0], true).0, [0]);
        assert_eq!(poison_bytes(4, &[0xfd], true).0, [4]);
        // Clearing ASan's own markings warns; clearing user poison does not.
        let w = shadow_change_warning(&[0xfd, 0xfd, 0xfa], &[0, 0, 0], true).unwrap();
        assert!(w.starts_with("unpoisoning cleared"), "{w}");
        assert!(w.contains("freed heap (fd) x2"), "{w}");
        assert!(w.contains("heap redzone (fa) x1"), "{w}");
        assert!(w.contains("no longer detect"), "{w}");
        assert_eq!(shadow_change_warning(&[0xf7, 0], &[0, 0], true), None);
        // #832 review: poisoning over a redzone says what poisoning did, not unpoisoning.
        let w = shadow_change_warning(&[0xfa, 0xfa, 0], &[0xf7, 0xf7, 0xf7], false).unwrap();
        assert!(w.starts_with("poisoning replaced ASan's own shadow"), "{w}");
        assert!(w.contains("heap redzone (fa) x2"), "{w}");
        assert!(w.contains("use-after-poison"), "{w}");
        assert!(!w.contains("unpoisoning cleared"), "{w}");
        assert_eq!(
            shadow_change_warning(&[0, 0xf7], &[0xf7, 0xf7], false),
            None
        );
    }
}
