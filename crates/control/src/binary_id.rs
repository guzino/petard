// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Binary identity of an ELF file (#453): its GNU build-id note, the sha256 of its bytes and
//! the `DW_AT_producer` of its first compile units.
//!
//! Every read is bounded: the hash streams the file through one fixed buffer, and the
//! build-id and producers come from the ELF and section headers, the note sections and a
//! prefix of each compile unit, never from the whole file in memory. Results are cached by
//! `(dev, ino, mtime, size)`, so a file is hashed once per change, however many processes
//! map it.

use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::sync::Arc;

use serde::Serialize;

/// The buffer the hash streams the file through.
pub const HASH_BUF: usize = 64 * 1024;
/// Files above this size are not hashed; their build-id identifies them.
pub const SHA256_LIMIT: u64 = 1 << 30;
/// At most this many bytes of each note section or segment.
const NOTE_LIMIT: u64 = 64 * 1024;
/// At most this many bytes of section headers (64 KiB sections).
const SHDR_LIMIT: u64 = 4 << 20;
/// At most this many bytes of the section-name string table.
const SHSTRTAB_LIMIT: u64 = 1 << 20;
/// The prefix of a compile unit read for its root DIE.
const UNIT_PREFIX: u64 = 64 * 1024;
/// At most this many bytes of one unit's abbreviation table.
const ABBREV_LIMIT: u64 = 256 * 1024;
/// At most this many bytes of one string.
const STR_LIMIT: u64 = 4096;
/// Producer strings are cut to this many characters.
const PRODUCER_CHARS: usize = 512;
/// Units read for producers, and distinct producers kept.
const MAX_UNITS: usize = 16;
const MAX_PRODUCERS: usize = 4;
/// Cache entries before the cache starts over.
const CACHE_CAP: usize = 512;

const SHT_NOTE: u32 = 7;
const PT_NOTE: u32 = 4;
const NT_GNU_BUILD_ID: u32 = 3;
const SHF_COMPRESSED: u64 = 0x800;

/// What a file's identity is cached by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileKey {
    pub dev: u64,
    pub ino: u64,
    pub mtime: i64,
    pub mtime_nsec: i64,
    /// Inode change time: a rewrite that puts the old mtime back (`touch -r`) still moves
    /// it, and no user can set it, so a forged mtime does not hit the cache (#453).
    pub ctime: i64,
    pub ctime_nsec: i64,
    pub size: u64,
}

impl FileKey {
    pub fn of(meta: &Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
            size: meta.size(),
        }
    }
}

/// The identity of one ELF file's bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BinaryIdentity {
    /// The `NT_GNU_BUILD_ID` note, hex; `None` for a file linked without `--build-id`.
    pub build_id: Option<String>,
    /// sha256 of the file's bytes, hex; `None` above [`SHA256_LIMIT`] or when unreadable.
    pub sha256: Option<String>,
    pub size: u64,
    pub mtime_unix_ms: i64,
    /// Distinct `DW_AT_producer` strings of the first compile units (at most 4).
    pub producers: Vec<String>,
    /// Where the DWARF came from: `inline` (the file's own sections) or `none`.
    pub debug_source: &'static str,
    /// Why a field is missing (no build-id, stripped, compressed DWARF, not hashed).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl BinaryIdentity {
    /// The IR key of this identity: the build-id, else `sha256:<hex>`.
    pub fn key(&self) -> Option<String> {
        self.build_id
            .clone()
            .or_else(|| self.sha256.as_ref().map(|s| format!("sha256:{s}")))
    }
}

/// Identities by [`FileKey`].
#[derive(Default)]
pub struct IdentityCache {
    by_key: HashMap<FileKey, Arc<BinaryIdentity>>,
    /// Files identified (cache misses), for tests and cost checks.
    pub identified: u64,
}

impl IdentityCache {
    #[cfg(test)]
    pub fn identify_path(&mut self, path: &str) -> Result<Arc<BinaryIdentity>, String> {
        let file = File::open(path).map_err(|e| format!("{path}: {e}"))?;
        self.identify(&file)
    }

    /// The identity of the open `file`, from the cache when its key is unchanged.
    pub fn identify(&mut self, file: &File) -> Result<Arc<BinaryIdentity>, String> {
        let meta = file.metadata().map_err(|e| e.to_string())?;
        let key = FileKey::of(&meta);
        if let Some(hit) = self.by_key.get(&key) {
            return Ok(Arc::clone(hit));
        }
        self.identified += 1;
        let identity = Arc::new(identify_file(file, &meta));
        // A file that changed while it was read is not cached: its key names other bytes.
        let settled = file
            .metadata()
            .map(|m| FileKey::of(&m) == key)
            .unwrap_or(false);
        if settled {
            if self.by_key.len() >= CACHE_CAP {
                self.by_key.clear();
            }
            self.by_key.insert(key, Arc::clone(&identity));
        }
        Ok(identity)
    }
}

/// Build-id, sha256 and producers of `file` (whose metadata is `meta`).
pub fn identify_file(file: &File, meta: &Metadata) -> BinaryIdentity {
    let size = meta.size();
    let mut notes = Vec::new();
    let sha256 = if size > SHA256_LIMIT {
        notes.push(format!(
            "sha256 not computed: the file is over {} MiB; the build-id identifies it",
            SHA256_LIMIT >> 20
        ));
        None
    } else {
        match sha256_streamed(file, size) {
            Ok(h) => Some(h),
            Err(e) => {
                notes.push(format!("sha256 not computed: {e}"));
                None
            }
        }
    };
    let elf = read_elf(file, size, &mut notes);
    if elf.build_id.is_none() {
        notes.push("no build-id note (linked without --build-id); sha256 identifies it".into());
    }
    BinaryIdentity {
        build_id: elf.build_id,
        sha256,
        size,
        mtime_unix_ms: meta.mtime() * 1000 + meta.mtime_nsec() / 1_000_000,
        producers: elf.producers,
        debug_source: elf.debug_source,
        notes,
    }
}

/// sha256 of the first `size` bytes of `file`, read through one [`HASH_BUF`] buffer.
pub fn sha256_streamed(file: &File, size: u64) -> std::io::Result<String> {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; HASH_BUF];
    let mut off = 0u64;
    while off < size {
        let want = (size - off).min(HASH_BUF as u64) as usize;
        let n = file.read_at(&mut buf[..want], off)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "the file shrank while it was hashed",
            ));
        }
        ctx.update(&buf[..n]);
        off += n as u64;
    }
    Ok(hex::encode(ctx.finish().as_ref()))
}

struct ElfFacts {
    build_id: Option<String>,
    producers: Vec<String>,
    debug_source: &'static str,
}

#[derive(Clone, Copy)]
struct Sec {
    name: u32,
    ty: u32,
    flags: u64,
    offset: u64,
    size: u64,
    align: u64,
    link: u32,
}

/// `len` bytes at `off`, when they are inside the file.
fn read_at(file: &File, size: u64, off: u64, len: u64) -> Option<Vec<u8>> {
    if off.checked_add(len)? > size {
        return None;
    }
    let mut v = vec![0u8; usize::try_from(len).ok()?];
    file.read_exact_at(&mut v, off).ok()?;
    Some(v)
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

fn read_elf(file: &File, size: u64, notes: &mut Vec<String>) -> ElfFacts {
    let mut facts = ElfFacts {
        build_id: None,
        producers: Vec::new(),
        debug_source: "none",
    };
    let Some(h) = read_at(file, size, 0, 64) else {
        notes.push("not an ELF file (shorter than an ELF header)".into());
        return facts;
    };
    if &h[..4] != b"\x7fELF" {
        notes.push("not an ELF file".into());
        return facts;
    }
    if h[4] != 2 || h[5] != 1 {
        notes.push("not a little-endian ELF64 file: build-id and producer not read".into());
        return facts;
    }
    let sections = section_headers(file, size, &h);
    // Build-id: from the note sections, else (no section headers) the note segments.
    for s in sections.iter().filter(|s| s.ty == SHT_NOTE) {
        if let Some(id) = note_build_id(file, size, s.offset, s.size, s.align) {
            facts.build_id = Some(id);
            break;
        }
    }
    if facts.build_id.is_none() && sections.is_empty() {
        facts.build_id = segment_build_id(file, size, &h);
    }
    if sections.is_empty() {
        notes.push("no section headers: DWARF producer not read".into());
        return facts;
    }
    let shstrndx = match u16_at(&h, 0x3e) {
        0xffff => sections[0].link as usize,
        n => n as usize,
    };
    let names = sections
        .get(shstrndx)
        .and_then(|s| read_at(file, size, s.offset, s.size.min(SHSTRTAB_LIMIT)))
        .unwrap_or_default();
    let name_of = |s: &Sec| -> &str {
        let start = s.name as usize;
        if start >= names.len() {
            return "";
        }
        let end = names[start..]
            .iter()
            .position(|&b| b == 0)
            .map_or(names.len(), |p| start + p);
        std::str::from_utf8(&names[start..end]).unwrap_or("")
    };
    let find = |name: &str| sections.iter().find(|s| name_of(s) == name).copied();
    let Some(info) = find(".debug_info") else {
        if find(".zdebug_info").is_some() {
            facts.debug_source = "inline";
            notes.push("compressed DWARF (.zdebug_info): producer not read".into());
        } else {
            notes.push("no DWARF (.debug_info absent: stripped or built without -g)".into());
        }
        return facts;
    };
    facts.debug_source = "inline";
    if info.flags & SHF_COMPRESSED != 0 {
        notes.push("compressed .debug_info: producer not read".into());
        return facts;
    }
    let dwarf = DwarfSecs {
        info,
        abbrev: find(".debug_abbrev"),
        str: find(".debug_str"),
        line_str: find(".debug_line_str"),
        str_offsets: find(".debug_str_offsets"),
    };
    facts.producers = producers(file, size, &dwarf);
    if facts.producers.is_empty() {
        notes.push("no DW_AT_producer in the first compile units".into());
    }
    facts
}

fn section_headers(file: &File, size: u64, h: &[u8]) -> Vec<Sec> {
    let shoff = u64_at(h, 0x28);
    let shentsize = u16_at(h, 0x3a) as u64;
    let parse = |b: &[u8]| Sec {
        name: u32_at(b, 0),
        ty: u32_at(b, 4),
        flags: u64_at(b, 8),
        offset: u64_at(b, 24),
        size: u64_at(b, 32),
        link: u32_at(b, 40),
        align: u64_at(b, 48),
    };
    if shoff == 0 || shentsize != 64 {
        return Vec::new();
    }
    let Some(first) = read_at(file, size, shoff, 64) else {
        return Vec::new();
    };
    // More than 0xff00 sections: the count is in section 0's size.
    let shnum = match u16_at(h, 0x3c) as u64 {
        0 => parse(&first).size,
        n => n,
    };
    let Some(bytes) = shnum
        .checked_mul(64)
        .filter(|&n| n <= SHDR_LIMIT)
        .and_then(|n| read_at(file, size, shoff, n))
    else {
        return Vec::new();
    };
    bytes.chunks_exact(64).map(parse).collect()
}

fn segment_build_id(file: &File, size: u64, h: &[u8]) -> Option<String> {
    let phoff = u64_at(h, 0x20);
    let phentsize = u16_at(h, 0x36) as u64;
    let phnum = u16_at(h, 0x38) as u64;
    if phoff == 0 || phentsize != 56 {
        return None;
    }
    let bytes = read_at(file, size, phoff, phnum * 56)?;
    bytes
        .chunks_exact(56)
        .filter(|p| u32_at(p, 0) == PT_NOTE)
        .find_map(|p| note_build_id(file, size, u64_at(p, 8), u64_at(p, 32), u64_at(p, 48)))
}

fn note_build_id(file: &File, size: u64, off: u64, len: u64, align: u64) -> Option<String> {
    let data = read_at(file, size, off, len.min(NOTE_LIMIT))?;
    build_id_in_notes(&data, align)
}

/// The `NT_GNU_BUILD_ID` descriptor in a run of notes, hex.
pub fn build_id_in_notes(data: &[u8], align: u64) -> Option<String> {
    let align = if align == 8 { 8 } else { 4 };
    let pad = |n: usize| n.div_ceil(align) * align;
    let mut o = 0usize;
    while o + 12 <= data.len() {
        let namesz = u32_at(data, o) as usize;
        let descsz = u32_at(data, o + 4) as usize;
        let ty = u32_at(data, o + 8);
        let name_start = o + 12;
        let desc_start = name_start.checked_add(pad(namesz))?;
        let desc_end = desc_start.checked_add(descsz)?;
        if desc_end > data.len() {
            return None;
        }
        if ty == NT_GNU_BUILD_ID && descsz > 0 && &data[name_start..name_start + namesz] == b"GNU\0"
        {
            return Some(hex::encode(&data[desc_start..desc_end]));
        }
        o = desc_start + pad(descsz);
    }
    None
}

struct DwarfSecs {
    info: Sec,
    abbrev: Option<Sec>,
    str: Option<Sec>,
    line_str: Option<Sec>,
    str_offsets: Option<Sec>,
}

/// Distinct producers of the first [`MAX_UNITS`] units, each read from a bounded prefix.
fn producers(file: &File, size: u64, d: &DwarfSecs) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut off = 0u64;
    for _ in 0..MAX_UNITS {
        if off >= d.info.size || out.len() >= MAX_PRODUCERS {
            break;
        }
        let Some(head) = read_at(file, size, d.info.offset + off, (d.info.size - off).min(12))
        else {
            break;
        };
        if head.len() < 4 {
            break;
        }
        let (init, len) = match u32_at(&head, 0) {
            0xffff_ffff if head.len() >= 12 => (12u64, u64_at(&head, 4)),
            n if n < 0xffff_fff0 => (4u64, n as u64),
            _ => break,
        };
        let Some(total) = init.checked_add(len).filter(|&t| t > init) else {
            break;
        };
        let take = total.min(UNIT_PREFIX).min(d.info.size - off);
        if let Some(mut unit) = read_at(file, size, d.info.offset + off, take) {
            // The prefix stands for the whole unit: its length says where the prefix ends.
            let prefix_len = take - init;
            if init == 12 {
                unit[4..12].copy_from_slice(&prefix_len.to_le_bytes());
            } else {
                unit[0..4].copy_from_slice(&(prefix_len as u32).to_le_bytes());
            }
            if let Some(p) = unit_producer(file, size, d, &unit) {
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        off = match off.checked_add(total) {
            Some(o) => o,
            None => break,
        };
    }
    out
}

fn unit_producer(file: &File, size: u64, d: &DwarfSecs, unit: &[u8]) -> Option<String> {
    use gimli::{AttributeValue, LittleEndian};
    let info = gimli::DebugInfo::new(unit, LittleEndian);
    let header = info.units().next().ok()??;
    if !matches!(
        header.type_(),
        gimli::UnitType::Compilation | gimli::UnitType::Partial | gimli::UnitType::Skeleton(_)
    ) {
        return None;
    }
    let abbrev = d.abbrev?;
    let at = header.debug_abbrev_offset().0 as u64;
    if at >= abbrev.size {
        return None;
    }
    let abbrev_bytes = read_at(
        file,
        size,
        abbrev.offset + at,
        (abbrev.size - at).min(ABBREV_LIMIT),
    )?;
    let abbrevs = gimli::DebugAbbrev::new(&abbrev_bytes, LittleEndian)
        .abbreviations(gimli::DebugAbbrevOffset(0))
        .ok()?;
    let mut cursor = header.entries(&abbrevs);
    let root = cursor.next_dfs().ok()??;
    let word = header.format().word_size() as u64;
    let text = match root.attr_value(gimli::DW_AT_producer)? {
        AttributeValue::String(s) => s.to_string_lossy().into_owned(),
        AttributeValue::DebugStrRef(o) => cstr_in(file, size, d.str?, o.0 as u64)?,
        AttributeValue::DebugLineStrRef(o) => cstr_in(file, size, d.line_str?, o.0 as u64)?,
        AttributeValue::DebugStrOffsetsIndex(i) => {
            let base = match root.attr_value(gimli::DW_AT_str_offsets_base) {
                Some(AttributeValue::DebugStrOffsetsBase(b)) => b.0 as u64,
                // The DWARF 5 `.debug_str_offsets` header of the first contribution.
                _ => 2 * word,
            };
            let table = d.str_offsets?;
            let at = base.checked_add((i.0 as u64).checked_mul(word)?)?;
            if at.checked_add(word)? > table.size {
                return None;
            }
            let b = read_at(file, size, table.offset + at, word)?;
            let off = if word == 8 {
                u64_at(&b, 0)
            } else {
                u32_at(&b, 0) as u64
            };
            cstr_in(file, size, d.str?, off)?
        }
        _ => return None,
    };
    Some(text.chars().take(PRODUCER_CHARS).collect())
}

/// The NUL-terminated string at `off` in section `s` (at most [`STR_LIMIT`] bytes).
fn cstr_in(file: &File, size: u64, s: Sec, off: u64) -> Option<String> {
    if off >= s.size {
        return None;
    }
    let b = read_at(file, size, s.offset + off, (s.size - off).min(STR_LIMIT))?;
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    Some(String::from_utf8_lossy(&b[..end]).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("petard-binid-{}-{name}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn build_id_note_is_found_among_other_notes() {
        let mut notes = Vec::new();
        // An ABI-tag note first, then the build-id.
        for (name, ty, desc) in [
            (
                &b"GNU\0"[..],
                1u32,
                &[0u8, 0, 0, 0, 3, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0][..],
            ),
            (
                &b"GNU\0"[..],
                NT_GNU_BUILD_ID,
                &[0xde, 0xad, 0xbe, 0xef, 0x01][..],
            ),
        ] {
            notes.extend((name.len() as u32).to_le_bytes());
            notes.extend((desc.len() as u32).to_le_bytes());
            notes.extend(ty.to_le_bytes());
            notes.extend(name);
            notes.extend(desc);
            while notes.len() % 4 != 0 {
                notes.push(0);
            }
        }
        assert_eq!(build_id_in_notes(&notes, 4).as_deref(), Some("deadbeef01"));
        // Cut short: no descriptor read past the end.
        assert_eq!(build_id_in_notes(&notes[..notes.len() - 4], 4), None);
    }

    #[test]
    fn a_file_that_is_not_elf_gets_only_a_sha256() {
        let path = scratch("text").join("plain.txt");
        std::fs::write(&path, b"abc").unwrap();
        let id = IdentityCache::default()
            .identify_path(path.to_str().unwrap())
            .unwrap();
        assert_eq!(
            id.sha256.as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert_eq!(id.build_id, None);
        assert_eq!(
            id.key().as_deref(),
            Some("sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert!(id
            .notes
            .iter()
            .any(|n| n == "not an ELF file (shorter than an ELF header)"));
    }

    /// The cache answers an unchanged file without reading it again, and a rewritten file
    /// (new mtime and size) is identified afresh.
    #[test]
    fn cache_is_keyed_by_file_stat() {
        let path = scratch("cache").join("f.bin");
        std::fs::write(&path, vec![7u8; 1000]).unwrap();
        let p = path.to_str().unwrap();
        let mut cache = IdentityCache::default();
        let a = cache.identify_path(p).unwrap();
        let b = cache.identify_path(p).unwrap();
        assert_eq!(cache.identified, 1);
        assert!(Arc::ptr_eq(&a, &b));
        std::thread::sleep(std::time::Duration::from_millis(20));
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(b"more").unwrap();
        drop(f);
        let c = cache.identify_path(p).unwrap();
        assert_eq!(cache.identified, 2);
        assert_ne!(a.sha256, c.sha256);
        assert_eq!(c.size, 1004);
    }

    /// Same inode, same size, other bytes, and the old mtime put back (`touch -r`): the
    /// ctime moved, so the cache does not answer with the old bytes' identity.
    #[test]
    fn a_rewrite_with_its_mtime_restored_is_not_a_cache_hit() {
        let path = scratch("forge").join("f.bin");
        std::fs::write(&path, vec![1u8; 4096]).unwrap();
        let p = path.to_str().unwrap();
        let mut cache = IdentityCache::default();
        let a = cache.identify_path(p).unwrap();
        let before = std::fs::metadata(&path).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        // Rewritten in place: same inode, same length.
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.write_at(&[2u8; 16], 100).unwrap();
        f.set_modified(before.modified().unwrap()).unwrap();
        drop(f);
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!(after.ino(), before.ino());
        assert_eq!(after.size(), before.size());
        assert_eq!(
            (after.mtime(), after.mtime_nsec()),
            (before.mtime(), before.mtime_nsec())
        );
        let b = cache.identify_path(p).unwrap();
        assert_eq!(cache.identified, 2, "the forged mtime hit the cache");
        assert_ne!(a.sha256, b.sha256);
    }

    fn peak_rss_kib() -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find_map(|l| l.strip_prefix("VmHWM:"))
            .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
            .unwrap()
    }

    /// A 768 MiB file is hashed through the fixed buffer: the peak resident size grows by
    /// far less than the file, which a whole-file read would add.
    ///
    /// The peak (`VmHWM`) is the whole process's, so tests running beside this one move
    /// it (#921): the measurement runs in a child of the test binary that runs this test
    /// alone, and the parent checks that it ran and passed.
    #[test]
    fn large_file_is_hashed_without_reading_it_into_memory() {
        const ALONE: &str = "PETARD_TEST_HASH_ALONE";
        const NAME: &str = "binary_id::tests::large_file_is_hashed_without_reading_it_into_memory";
        if std::env::var_os(ALONE).is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(ALONE, "1")
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.status.success(), "{text}");
            assert!(text.contains("test result: ok. 1 passed"), "{text}");
            return;
        }
        let path = scratch("big").join("sparse.bin");
        let f = File::create(&path).unwrap();
        let size = 768u64 << 20;
        f.set_len(size).unwrap();
        f.write_at(b"tail", size - 4).unwrap();
        drop(f);
        let before = peak_rss_kib();
        let id = IdentityCache::default()
            .identify_path(path.to_str().unwrap())
            .unwrap();
        let grown_mib = peak_rss_kib().saturating_sub(before) / 1024;
        let _ = std::fs::remove_file(&path);
        assert_eq!(id.size, size);
        assert_eq!(id.sha256.as_ref().map(String::len), Some(64));
        assert!(
            grown_mib < 64,
            "peak RSS grew {grown_mib} MiB hashing 768 MiB"
        );
    }
}
