// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The main module's ELF file as the dynamic loader relocates it (#718, #741): the bytes
//! and dynamic relocations (`RELA`/`REL` and packed `RELR`) that virtual-base placement
//! reads vtable and typeinfo words from. The file is read only when it is the very file
//! the target maps (same device and inode as the maps line), and the parse is kept
//! between calls by file identity, within a memory budget (#744).

use super::*;
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};

/// A dynamic relocation: the symbol's name (`None` for a `RELATIVE` one) and the addend;
/// `None` for a kind Petard does not apply.
pub(super) type FileReloc = Option<(Option<String>, i64)>;

/// The bytes of the module's ELF file and its dynamic relocations (#718).
pub(super) struct FileImage {
    data: Vec<u8>,
    /// `(link-time address, size, file offset)` of each section with bytes in the file.
    sections: Vec<(u64, u64, u64)>,
    /// Dynamic relocations by link-time address. A `RELR` entry (#741) is a `RELATIVE`
    /// one whose addend is the word stored at its address in the file. Each is taken to
    /// write one word (`word` bytes) there, wherever it starts (#744).
    relocs: BTreeMap<u64, FileReloc>,
    /// The size of an address: 8 bytes, or 4 in a 32-bit file.
    word: u64,
}

impl FileImage {
    /// The parsed image of `data`, or why it cannot be used.
    fn parse(data: Vec<u8>) -> std::result::Result<Self, String> {
        use object::{Object, ObjectSection, ObjectSymbol, ObjectSymbolTable};
        let file = object::File::parse(&*data).map_err(|e| format!("not an ELF file: {e}"))?;
        if file.format() != object::BinaryFormat::Elf || !file.is_little_endian() {
            return Err("not a little-endian ELF file".into());
        }
        let sections = file
            .sections()
            .filter(|s| s.address() != 0)
            .filter_map(|s| {
                let (off, size) = s.file_range()?;
                Some((s.address(), size, off))
            })
            .collect();
        let relative = match file.architecture() {
            object::Architecture::X86_64 => object::elf::R_X86_64_RELATIVE,
            object::Architecture::I386 => object::elf::R_386_RELATIVE,
            object::Architecture::Aarch64 => object::elf::R_AARCH64_RELATIVE,
            a => return Err(format!("relocations of {a:?} are not applied")),
        };
        let dynsyms = file.dynamic_symbol_table();
        let mut relocs = BTreeMap::new();
        for (at, r) in file.dynamic_relocations().into_iter().flatten() {
            let object::RelocationFlags::Elf { r_type } = r.flags() else {
                relocs.insert(at, None);
                continue;
            };
            let target = match r.target() {
                object::RelocationTarget::Absolute if r_type == relative => Some(None),
                object::RelocationTarget::Symbol(i) => dynsyms
                    .as_ref()
                    .and_then(|t| t.symbol_by_index(i).ok())
                    .and_then(|s| s.name().ok().map(str::to_string))
                    .map(Some),
                _ => None,
            };
            let explicit = !r.has_implicit_addend();
            relocs.insert(at, target.filter(|_| explicit).map(|t| (t, r.addend())));
        }
        let word: usize = if file.is_64() { 8 } else { 4 };
        let relr = match &file {
            object::File::Elf32(f) => relr_table(f),
            object::File::Elf64(f) => relr_table(f),
            _ => Ok(None),
        }?;
        let mut image = Self {
            data,
            sections,
            relocs,
            word: word as u64,
        };
        if let Some((at, size, entry)) = relr {
            if let Some(e) = entry.filter(|e| *e != word as u64) {
                return Err(format!("DT_RELRENT is {e}, not the word size {word}"));
            }
            let table = image
                .slice(at, size)
                .ok_or_else(|| format!("DT_RELR table at 0x{at:x} ({size} bytes) not in the file"))?
                .to_vec();
            let words = relr_addresses(&table, word)
                .ok_or_else(|| format!("malformed DT_RELR table at 0x{at:x}"))?;
            image.add_relr(words);
        }
        Ok(image)
    }

    /// The `RELATIVE` relocations of a `RELR` table at link-time addresses `words`.
    fn add_relr(&mut self, words: Vec<u64>) {
        for w in words {
            // The loader adds the load bias to the word stored there.
            let reloc = self.bytes(w, self.word).map(|stored| (None, stored as i64));
            self.relocs
                .entry(w)
                // Relocated twice: Petard does not know which the loader applies last.
                .and_modify(|r| *r = None)
                .or_insert(reloc);
        }
    }

    /// What the dynamic loader writes over the `len` bytes at link-time address `at`:
    /// `Ok(None)` when no relocation touches them, `Ok(Some(r))` when they are exactly
    /// the word relocation `r` writes, and `Err(())` when a relocation writes only some of
    /// them or more than one writes there. A relocation is taken to write the word that
    /// starts at its offset, so one at an offset that is not a multiple of the word size
    /// (#744) makes both aligned words it overlaps unreadable, rather than leaving them
    /// to be read as the file's bytes, which the loader overwrites.
    pub(super) fn reloc_over(
        &self,
        at: u64,
        len: u64,
    ) -> std::result::Result<Option<&FileReloc>, ()> {
        let end = at.checked_add(len).ok_or(())?;
        let mut over = self.relocs.range(at.saturating_sub(self.word - 1)..end);
        match (over.next(), over.next()) {
            (None, _) => Ok(None),
            (Some((k, r)), None) if *k == at && len == self.word => Ok(Some(r)),
            _ => Err(()),
        }
    }

    /// How much memory the image holds, for the cache's budget.
    fn bytes_held(&self) -> usize {
        self.data.len()
    }

    /// The `len` bytes at link-time address `at`, from the section holding them all.
    fn slice(&self, at: u64, len: u64) -> Option<&[u8]> {
        let end = at.checked_add(len)?;
        let (start, _, off) = *self
            .sections
            .iter()
            .find(|(s, n, _)| *s <= at && end <= s.saturating_add(*n))?;
        let from = usize::try_from(off.checked_add(at - start)?).ok()?;
        self.data
            .get(from..from.checked_add(usize::try_from(len).ok()?)?)
    }

    /// The `len` (at most 8) bytes at link-time address `at`, little-endian.
    pub(super) fn bytes(&self, at: u64, len: u64) -> Option<u64> {
        let raw = self.slice(at, len)?;
        let mut buf = [0u8; 8];
        buf.get_mut(..raw.len())?.copy_from_slice(raw);
        Some(u64::from_le_bytes(buf))
    }
}

/// `(DT_RELR, DT_RELRSZ, DT_RELRENT)` of the file's dynamic table, when it has `DT_RELR`:
/// the packed relative relocations the loader applies (`-z pack-relative-relocs`). That
/// table is the `SHT_RELR` section (`.relr.dyn`) the linker wrote.
fn relr_table<Elf: object::read::elf::FileHeader<Endian = object::Endianness>>(
    f: &object::read::elf::ElfFile<'_, Elf>,
) -> std::result::Result<Option<(u64, u64, Option<u64>)>, String> {
    use object::read::elf::Dyn;
    let endian = f.endian();
    let dynamic = f
        .elf_section_table()
        .dynamic(endian, f.data())
        .map_err(|e| format!("dynamic table unreadable: {e}"))?;
    let Some((entries, _)) = dynamic else {
        return Ok(None);
    };
    let (mut at, mut size, mut entry) = (None, None, None);
    for d in entries {
        let tag = d.tag(endian);
        if tag == object::elf::DT_NULL {
            break;
        } else if tag == object::elf::DT_RELR {
            at = Some(d.val(endian));
        } else if tag == object::elf::DT_RELRSZ {
            size = Some(d.val(endian));
        } else if tag == object::elf::DT_RELRENT {
            entry = Some(d.val(endian));
        }
    }
    match (at, size) {
        (Some(at), Some(size)) => Ok(Some((at, size, entry))),
        (None, _) => Ok(None),
        (Some(at), None) => Err(format!("DT_RELR at 0x{at:x} without DT_RELRSZ")),
    }
}

/// The link-time addresses a `RELR` table relocates, as the gABI lays one out: little-
/// endian words of `word` bytes; an even word is an address (and the next word after it is
/// where a bitmap starts), an odd one a bitmap whose bits 1 to `8 * word - 1` mark which
/// of the next `8 * word - 1` words, from where the last entry left off, are relocated.
/// `None` for a malformed table: a bitmap before any address, a partial word, or an
/// address past the end of the address space.
pub(super) fn relr_addresses(table: &[u8], word: usize) -> Option<Vec<u64>> {
    if !matches!(word, 4 | 8) || !table.len().is_multiple_of(word) {
        return None;
    }
    let w = word as u64;
    let per_bitmap = 8 * w - 1;
    let limit = if word == 4 {
        u64::from(u32::MAX)
    } else {
        u64::MAX
    };
    let mut out = Vec::new();
    let mut next: Option<u64> = None;
    for chunk in table.chunks_exact(word) {
        let mut buf = [0u8; 8];
        buf[..word].copy_from_slice(chunk);
        let entry = u64::from_le_bytes(buf);
        if entry & 1 == 0 {
            out.push(entry);
            next = Some(entry.checked_add(w)?);
        } else {
            let base = next?;
            let mut bits = entry >> 1;
            let mut i = 0;
            while bits != 0 {
                if bits & 1 == 1 {
                    out.push(base.checked_add(i * w).filter(|a| *a <= limit)?);
                }
                bits >>= 1;
                i += 1;
            }
            next = Some(base.checked_add(per_bitmap * w)?);
        }
    }
    Some(out)
}

/// The `major:minor` device column of a maps line (hex, `fd:01`, `103:02`).
pub(super) fn maps_dev(text: &str) -> Option<(u64, u64)> {
    let (major, minor) = text.split_once(':')?;
    Some((
        u64::from_str_radix(major, 16).ok()?,
        u64::from_str_radix(minor, 16).ok()?,
    ))
}

/// How a mapping of a file reads in maps: its device (`major`, `minor`) and inode.
pub(super) type MappedId = ((u64, u64), u64);

/// How the kernel names `file` in a maps line, found by mapping its first page into
/// Petard's own process and reading that line of `/proc/self/maps` (#741), which is
/// Petard's own whatever pid namespace `/proc` was mounted from (#744). This is what
/// the target's maps lines are compared with, not `fstat`: on overlayfs (Docker) maps
/// shows the device of the layer holding the file (`08:30`), while `st_dev` is the
/// overlay's own (`00:55`), with the same inode. `/proc/<pid>/map_files` would give the
/// mapped file itself, but opening it needs `CAP_SYS_ADMIN` (or
/// `CAP_CHECKPOINT_RESTORE`), which the sandbox does not grant.
pub(super) fn mapped_id(file: &fs::File) -> std::result::Result<MappedId, String> {
    use std::os::fd::AsRawFd;
    let page = 4096;
    // SAFETY: a private read-only mapping of one page of an open file, unmapped below
    // and never dereferenced.
    let at = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            page,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            file.as_raw_fd(),
            0,
        )
    };
    if at == libc::MAP_FAILED {
        return Err(format!(
            "cannot map it: {}",
            std::io::Error::last_os_error()
        ));
    }
    let start = at as u64;
    let line = fs::read("/proc/self/maps")
        .map_err(|e| format!("cannot read Petard's own maps: {e}"))
        .and_then(|own| {
            memory::parse_maps_bytes(&own)
                .into_iter()
                .find(|r| r.start == start)
                .ok_or_else(|| "its mapping is not in Petard's own maps".to_string())
        });
    // SAFETY: the mapping made above, not used after this.
    unsafe { libc::munmap(at, page) };
    let line = line?;
    let dev = maps_dev(&line.dev).ok_or_else(|| format!("bad device column {}", line.dev))?;
    Ok((dev, line.inode))
}

/// Why the file at `path`, which maps as `own`, is not the one the target maps at that
/// path, if it is not: every maps line of `path` must name the same device and inode
/// (#741).
pub(super) fn identity_mismatch(
    path: &str,
    own: MappedId,
    regions: &[memory::MemRegion],
) -> Option<String> {
    let mapped: Vec<&memory::MemRegion> = regions.iter().filter(|r| r.path == path).collect();
    if mapped.is_empty() {
        return Some(format!("{path} is no longer mapped by the target"));
    }
    let ((major, minor), ino) = own;
    mapped.iter().find_map(|r| {
        let same = r.inode == ino && maps_dev(&r.dev) == Some((major, minor));
        (!same).then(|| {
            format!(
                "{path} on disk ({major:02x}:{minor:02x} inode {ino}) is not the file the \
                 target maps there ({} inode {}): it was replaced since the target loaded \
                 it, so its vtables and typeinfo are not read from it",
                r.dev, r.inode
            )
        })
    })
}

/// What identifies the bytes of a file whose parse is kept: another inode, size, mtime or
/// ctime is another file (#741), as for the DWARF cache.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ImageKey {
    path: String,
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl ImageKey {
    fn new(path: &str, meta: &fs::Metadata) -> Self {
        Self {
            path: path.to_string(),
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

/// Most files whose parse is kept; the least recently used goes first.
const MAX_IMAGES: usize = 4;

/// Most bytes of file contents kept by the cache (#744): the least recently used images
/// go first, and a file larger than this is parsed for the call that needs it and not
/// kept.
const MAX_CACHED_BYTES: usize = 512 << 20;

/// Keep `image` of the file `key` in `images`, most recently used last, dropping the
/// least recently used ones so that at most `max_images` images of at most `max_bytes`
/// in all stay. An image larger than `max_bytes` is not kept. An older parse of the
/// same path goes either way.
fn keep_image(
    images: &mut Vec<(ImageKey, Arc<FileImage>)>,
    key: ImageKey,
    image: Arc<FileImage>,
    max_images: usize,
    max_bytes: usize,
) {
    images.retain(|(k, _)| k.path != key.path);
    let size = image.bytes_held();
    if size > max_bytes {
        return;
    }
    let held = |images: &[(ImageKey, Arc<FileImage>)]| -> usize {
        images.iter().map(|(_, i)| i.bytes_held()).sum()
    };
    while !images.is_empty() && (images.len() >= max_images || held(images) + size > max_bytes) {
        images.remove(0);
    }
    images.push((key, image));
}

/// What kind of file `meta` is, for a refusal: anything but a regular file.
fn file_kind(meta: &fs::Metadata) -> &'static str {
    let t = meta.file_type();
    if t.is_dir() {
        "a directory"
    } else if t.is_fifo() {
        "a FIFO"
    } else if t.is_char_device() {
        "a character device"
    } else if t.is_block_device() {
        "a block device"
    } else if t.is_socket() {
        "a socket"
    } else {
        "not a regular file"
    }
}

/// Parsed images by file identity, most recently used last.
static IMAGES: Mutex<Vec<(ImageKey, Arc<FileImage>)>> = Mutex::new(Vec::new());

/// Tests only: how many times each path was read and parsed, to tell a cache hit (#741).
#[cfg(test)]
pub(crate) static FILE_IMAGE_PARSES: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());

/// Tests only: run once, right before `path` is opened, to replace the file between the
/// maps read and the open (#741).
#[cfg(test)]
pub(crate) type BeforeImageOpen = Option<(String, Box<dyn FnOnce() + Send>)>;
#[cfg(test)]
pub(crate) static BEFORE_IMAGE_OPEN: Mutex<BeforeImageOpen> = Mutex::new(None);

/// `path` opened for reading, and its metadata, only when it is a regular file (#744).
/// The type is checked through an `O_PATH` descriptor first, which opens nothing: no
/// wait on a FIFO for a writer, no device driver's open (a watchdog, a tape). That same
/// file is then reopened for reading through `/proc/self/fd`, so a file swapped in at
/// the path between the two is never opened, and non-blocking without a controlling
/// terminal all the same; its device and inode are checked again.
pub(crate) fn open_regular(path: &str) -> std::result::Result<(fs::File, fs::Metadata), String> {
    use std::os::fd::AsRawFd;
    let probe = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(path)
        .map_err(|e| format!("cannot open {path}: {e}"))?;
    let first = probe
        .metadata()
        .map_err(|e| format!("cannot stat {path}: {e}"))?;
    if !first.file_type().is_file() {
        return Err(format!(
            "{path} is {}, not a regular file, so it is not read",
            file_kind(&first)
        ));
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(format!("/proc/self/fd/{}", probe.as_raw_fd()))
        .map_err(|e| format!("cannot open {path}: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot stat {path}: {e}"))?;
    if !meta.file_type().is_file() || (meta.dev(), meta.ino()) != (first.dev(), first.ino()) {
        return Err(format!(
            "{path} changed while it was opened, so it is not read"
        ));
    }
    Ok((file, meta))
}

/// Whether the file at `path` now is the one a maps line names with device `dev` and
/// `inode` (#744): the same check as [`identity_mismatch`], through a mapping of it in
/// Petard's own process, so overlayfs device numbers compare as maps writes them.
pub(crate) fn is_mapped_file(path: &str, dev: &str, inode: u64) -> bool {
    let Ok((file, _)) = open_regular(path) else {
        return false;
    };
    mapped_id(&file).is_ok_and(|(d, ino)| ino == inode && maps_dev(dev) == Some(d))
}

/// The image of `path`, the module the target maps per `regions`, or why it is not read:
/// the file opened must be the one mapped (device and inode of its maps lines), and is
/// read through that same open file. A parse is reused while the file's identity holds.
pub(super) fn load(
    path: &str,
    regions: &[memory::MemRegion],
) -> std::result::Result<Arc<FileImage>, String> {
    #[cfg(test)]
    {
        let mut hook = BEFORE_IMAGE_OPEN.lock().unwrap_or_else(|e| e.into_inner());
        if hook.as_ref().is_some_and(|(p, _)| p == path) {
            if let Some((_, run)) = hook.take() {
                drop(hook);
                run();
            }
        }
    }
    let (mut handle, meta) = open_regular(path)?;
    let own = mapped_id(&handle).map_err(|e| format!("{path}: {e}"))?;
    if let Some(why) = identity_mismatch(path, own, regions) {
        return Err(why);
    }
    let key = ImageKey::new(path, &meta);
    {
        let mut images = IMAGES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = images.iter().position(|(k, _)| *k == key) {
            let entry = images.remove(i);
            let kept = entry.1.clone();
            images.push(entry);
            return Ok(kept);
        }
    }
    let mut data = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    handle
        .read_to_end(&mut data)
        .map_err(|e| format!("cannot read {path}: {e}"))?;
    #[cfg(test)]
    {
        let mut parses = FILE_IMAGE_PARSES.lock().unwrap_or_else(|e| e.into_inner());
        *parses.entry(path.to_string()).or_default() += 1;
    }
    let after = handle.metadata().ok();
    if after.is_none_or(|a| ImageKey::new(path, &a) != key || a.len() != data.len() as u64) {
        return Err(format!("{path} changed while it was read"));
    }
    let image = Arc::new(FileImage::parse(data).map_err(|e| format!("{path}: {e}"))?);
    let mut images = IMAGES.lock().unwrap_or_else(|e| e.into_inner());
    keep_image(
        &mut images,
        key,
        image.clone(),
        MAX_IMAGES,
        MAX_CACHED_BYTES,
    );
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words64(entries: &[u64]) -> Vec<u8> {
        entries.iter().flat_map(|e| e.to_le_bytes()).collect()
    }

    fn words32(entries: &[u32]) -> Vec<u8> {
        entries.iter().flat_map(|e| e.to_le_bytes()).collect()
    }

    /// A synthetic `RELR` table decodes as the gABI says (#741): address entries, then
    /// bitmaps continuing from them, one with its highest bit set, and a second bitmap in a
    /// row starting 63 (or 31) words further on.
    #[test]
    fn relr_tables_decode_addresses_and_bitmaps() {
        // 64-bit: 0x1000; bitmap 0b101 (bits 1 and 3 of the entry) → 0x1008, 0x1018.
        let bitmap_low = (0b101 << 1) | 1;
        // Bitmap with only its top bit (bit 63 of the entry: word 62) → 0x1008 + 62 * 8.
        let high = (1u64 << 63) | 1;
        // The next bitmap starts 63 words after the last one's base: its bit 1 → base.
        let table = words64(&[0x1000, bitmap_low, high, 0b11, 0x4000]);
        let got = relr_addresses(&table, 8).unwrap();
        let first = 0x1008u64;
        let second = first + 63 * 8;
        let third = second + 63 * 8;
        assert_eq!(
            got,
            [0x1000, first, first + 2 * 8, second + 62 * 8, third, 0x4000]
        );
        // A bitmap of all ones covers every one of the 63 words after the address.
        let all = words64(&[0x2000, u64::MAX]);
        let got = relr_addresses(&all, 8).unwrap();
        assert_eq!(got.len(), 64);
        assert_eq!(got[63], 0x2000 + 63 * 8);
        assert!(got.windows(2).all(|w| w[1] == w[0] + 8));

        // 32-bit: 31 words per bitmap, top bit is bit 31 (word 30).
        let table = words32(&[0x8000, (1u32 << 31) | (1 << 1) | 1, 0b11]);
        let got = relr_addresses(&table, 4).unwrap();
        let base = 0x8004u64;
        assert_eq!(got, [0x8000, base, base + 30 * 4, base + 31 * 4]);

        // Malformed: a bitmap first, a partial word, a word size not 4 or 8, overflow.
        assert_eq!(relr_addresses(&words64(&[0b11]), 8), None);
        assert_eq!(relr_addresses(&[0, 0, 0], 4), None);
        assert_eq!(relr_addresses(&words64(&[0x1000]), 2), None);
        assert_eq!(relr_addresses(&words32(&[0xffff_fffc, 0b111]), 4), None);
        assert_eq!(relr_addresses(&words64(&[u64::MAX - 7, 0b11]), 8), None);
        assert_eq!(relr_addresses(&[], 8), Some(vec![]));
    }

    /// The maps device column is `major:minor` in hex.
    #[test]
    fn maps_devices_parse_as_major_and_minor() {
        assert_eq!(maps_dev("fd:01"), Some((0xfd, 1)));
        assert_eq!(maps_dev("103:02"), Some((0x103, 2)));
        assert_eq!(maps_dev("00:2a"), Some((0, 0x2a)));
        assert_eq!(maps_dev("zz"), None);
    }

    /// The identity check (#741): a file is read only when every maps line of its path
    /// names the device and inode it maps with. A file maps as its inode, and another
    /// file as another one.
    #[test]
    fn a_replaced_file_is_not_the_mapped_one() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("petard-741-{}", std::process::id()));
        let other = dir.join(format!("petard-741-{}-other", std::process::id()));
        fs::write(&path, b"x").unwrap();
        fs::write(&other, b"y").unwrap();
        let p = path.to_str().unwrap();
        let own = mapped_id(&fs::File::open(&path).unwrap()).unwrap();
        assert_eq!(own.1, fs::metadata(&path).unwrap().ino());
        let not_own = mapped_id(&fs::File::open(&other).unwrap()).unwrap();
        assert_ne!(own, not_own);
        let ((major, minor), ino) = own;
        let line = |dev: &str, ino: u64, at: &str| {
            format!("{at} r--p 00000000 {dev} {ino}                      {p}")
        };
        let regions = |lines: &[String]| memory::parse_maps_text(&lines.join("\n"));
        let dev = format!("{major:02x}:{minor:02x}");
        let same = regions(&[line(&dev, ino, "1000-2000"), line(&dev, ino, "2000-3000")]);
        assert_eq!(identity_mismatch(p, own, &same), None);
        let other_ino = regions(&[
            line(&dev, ino, "1000-2000"),
            line(&dev, ino + 1, "2000-3000"),
        ]);
        let why = identity_mismatch(p, own, &other_ino).unwrap();
        assert!(
            why.contains("is not the file the target maps there"),
            "{why}"
        );
        assert!(why.contains(&format!("inode {}", ino + 1)), "{why}");
        let other_dev = format!("{:02x}:{minor:02x}", major + 1);
        let moved = regions(&[line(&other_dev, ino, "1000-2000")]);
        assert!(identity_mismatch(p, own, &moved).is_some());
        assert!(identity_mismatch(p, not_own, &same).is_some());
        let why = identity_mismatch(p, own, &[]).unwrap();
        assert!(why.contains("no longer mapped"), "{why}");
        fs::remove_file(&path).unwrap();
        fs::remove_file(&other).unwrap();
    }

    /// Only a regular file is opened for reading (#744): a directory, a device and a FIFO
    /// with no writer are refused by type, without being opened (the FIFO's open would
    /// wait for a writer), and a regular file opens as itself.
    #[test]
    fn only_regular_files_are_opened() {
        let dir = std::env::temp_dir().join(format!("petard-744-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("fifo");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        for (path, kind) in [
            (dir.to_str().unwrap(), "a directory"),
            ("/dev/null", "a character device"),
            (fifo.to_str().unwrap(), "a FIFO"),
        ] {
            let why = open_regular(path).unwrap_err();
            assert_eq!(
                why,
                format!("{path} is {kind}, not a regular file, so it is not read")
            );
        }
        let file = dir.join("file");
        fs::write(&file, b"x").unwrap();
        let (_, meta) = open_regular(file.to_str().unwrap()).unwrap();
        assert_eq!(meta.ino(), fs::metadata(&file).unwrap().ino());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// An image of `len` bytes (each its own offset) in one section at 0x1000, with no
    /// relocations yet.
    fn image(word: u64, len: usize) -> FileImage {
        FileImage {
            data: (0..len).map(|i| i as u8).collect(),
            sections: vec![(0x1000, len as u64, 0)],
            relocs: BTreeMap::new(),
            word,
        }
    }

    /// A relocation at an offset that is not a multiple of the word size (#744), from a
    /// `RELR` address entry or a `RELA` offset, makes the aligned words it overlaps
    /// unreadable, as constants and as pointers, rather than leaving them to the file's
    /// bytes: the loader writes over them. The relocated word itself is what the loader
    /// writes, and the words around stay readable.
    #[test]
    fn misaligned_relocations_make_the_words_they_overlap_unreadable() {
        // A RELR address entry at 2 mod 8: relocated by the word stored at 0x1012.
        let mut img = image(8, 0x40);
        img.add_relr(relr_addresses(&words64(&[0x1012]), 8).unwrap());
        let stored = u64::from_le_bytes(std::array::from_fn(|i| 0x12 + i as u8)) as i64;
        assert_eq!(img.reloc_over(0x1012, 8), Ok(Some(&Some((None, stored)))));
        for (at, len) in [
            (0x1010, 8),
            (0x1018, 8),
            (0x1014, 4),
            (0x1018, 4),
            (0x1019, 1),
        ] {
            assert_eq!(img.reloc_over(at, len), Err(()), "0x{at:x} {len}");
        }
        for (at, len) in [(0x1008, 8), (0x1020, 8), (0x1010, 2), (0x101a, 2)] {
            assert_eq!(img.reloc_over(at, len), Ok(None), "0x{at:x} {len}");
        }

        // A RELA offset at 3 mod 8.
        img.relocs.insert(0x1023, Some((None, 0x40)));
        for at in [0x1020, 0x1028] {
            assert_eq!(img.reloc_over(at, 8), Err(()), "0x{at:x}");
        }
        assert_eq!(img.reloc_over(0x1030, 8), Ok(None));
        // An aligned one covers its whole word: a 4-byte read of its upper half too.
        img.relocs.insert(0x1038, Some((None, 0x50)));
        assert_eq!(img.reloc_over(0x1038, 8), Ok(Some(&Some((None, 0x50)))));
        assert_eq!(img.reloc_over(0x103c, 4), Err(()));
        assert_eq!(img.reloc_over(0x1038, 4), Err(()));

        // 32-bit: a RELA offset at 2 mod 4 overlaps the words at 0x1000 and 0x1004.
        let mut img = image(4, 0x10);
        img.relocs.insert(0x1002, Some((Some("sym".into()), 0)));
        assert_eq!(img.reloc_over(0x1000, 4), Err(()));
        assert_eq!(img.reloc_over(0x1004, 4), Err(()));
        assert_eq!(img.reloc_over(0x1008, 4), Ok(None));
    }

    fn key(path: &str) -> ImageKey {
        ImageKey {
            path: path.into(),
            dev: 1,
            ino: 2,
            len: 3,
            mtime: (0, 0),
            ctime: (0, 0),
        }
    }

    /// The cache keeps images within a byte budget (#744): the least recently used go
    /// first, and one larger than the whole budget is not kept, though it was parsed.
    #[test]
    fn the_image_cache_keeps_to_its_byte_budget() {
        let mut images = Vec::new();
        let keep = |images: &mut Vec<_>, path: &str, len: usize| {
            keep_image(images, key(path), Arc::new(image(8, len)), 4, 100);
        };
        let paths = |images: &Vec<(ImageKey, Arc<FileImage>)>| -> Vec<String> {
            images.iter().map(|(k, _)| k.path.clone()).collect()
        };
        keep(&mut images, "a", 40);
        keep(&mut images, "b", 40);
        assert_eq!(paths(&images), ["a", "b"]);
        // 40 + 40 + 30 > 100: `a` goes.
        keep(&mut images, "c", 30);
        assert_eq!(paths(&images), ["b", "c"]);
        // Larger than the budget: not kept, and nothing else dropped for it.
        keep(&mut images, "big", 101);
        assert_eq!(paths(&images), ["b", "c"]);
        // A new parse of a kept path replaces it.
        keep(&mut images, "b", 10);
        assert_eq!(paths(&images), ["c", "b"]);
        // Small ones still stop at the count.
        for p in ["d", "e", "f"] {
            keep(&mut images, p, 1);
        }
        assert_eq!(paths(&images), ["b", "d", "e", "f"]);
        // Exactly the budget: everything else goes.
        keep(&mut images, "full", 100);
        assert_eq!(paths(&images), ["full"]);
    }
}
