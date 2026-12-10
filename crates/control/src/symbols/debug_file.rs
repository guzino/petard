// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Separate debug files (#433): a stripped binary or distro library keeps its DWARF in
//! another file, found by GNU build-id (`<dir>/.build-id/ab/cdef...debug`) or named by its
//! `.gnu_debuglink` section, in gdb's order:
//!
//! 1. `<dir>/.build-id/<xx>/<rest>.debug` for each debug dir;
//! 2. the debuglink name in the binary's directory, then in `<bindir>/.debug/`, then
//!    `<dir>/<bindir>/<name>` for each debug dir.
//!
//! Debug dirs come from `PETARD_DEBUG_DIRS` (colon list), default
//! `/workspace/.debug:/usr/lib/debug`. A build-id candidate must carry the same build-id; a
//! debuglink candidate must match the CRC32 the binary records (and its build-id, when
//! both have one). A candidate that fails is skipped and the reason kept, so
//! `debug_info_status` can say why. Searches are only made for files without
//! `.debug_info`. Each lookup is kept in a [`FileCache`] by the binary's identity, and is
//! redone when a candidate it looked at appeared, changed or went away, or the debug dirs
//! changed.

use super::*;

/// Debug dirs when `PETARD_DEBUG_DIRS` is unset.
pub const DEFAULT_DEBUG_DIRS: &str = "/workspace/.debug:/usr/lib/debug";

/// Debug dirs set by a test in place of `PETARD_DEBUG_DIRS` (tests run the debugger
/// serially; the environment is shared by every test thread).
#[cfg(test)]
static TEST_DEBUG_DIRS: Mutex<Option<String>> = Mutex::new(None);

/// Puts back the debug dirs a test replaced when it ends.
#[cfg(test)]
pub struct TestDebugDirs;

#[cfg(test)]
impl TestDebugDirs {
    pub fn set(dirs: &str) -> Self {
        *lock(&TEST_DEBUG_DIRS) = Some(dirs.to_string());
        Self
    }
}

#[cfg(test)]
impl Drop for TestDebugDirs {
    fn drop(&mut self) {
        *lock(&TEST_DEBUG_DIRS) = None;
    }
}

/// The absolute directories searched for debug files, in order.
pub fn debug_dirs() -> Vec<String> {
    #[cfg(test)]
    if let Some(dirs) = lock(&TEST_DEBUG_DIRS).clone() {
        return split_dirs(&dirs);
    }
    let raw = std::env::var("PETARD_DEBUG_DIRS").unwrap_or_else(|_| DEFAULT_DEBUG_DIRS.into());
    split_dirs(&raw)
}

fn split_dirs(raw: &str) -> Vec<String> {
    raw.split(':')
        .map(|d| d.trim_end_matches('/'))
        .filter(|d| d.starts_with('/'))
        .map(str::to_string)
        .collect()
}

/// Where a module's DWARF comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebugSource {
    Inline,
    BuildId,
    Debuglink,
    None,
}

impl DebugSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::BuildId => "build-id",
            Self::Debuglink => "debuglink",
            Self::None => "none",
        }
    }
}

/// What `stat` says of a path: `None` when there is no file there.
type PathStamp = Option<(u64, u64, u64, (i64, i64), (i64, i64))>;

fn stamp_of(meta: &fs::Metadata) -> PathStamp {
    Some((
        meta.dev(),
        meta.ino(),
        meta.len(),
        (meta.mtime(), meta.mtime_nsec()),
        (meta.ctime(), meta.ctime_nsec()),
    ))
}

fn path_stamp(path: &str) -> PathStamp {
    fs::metadata(path).ok().as_ref().and_then(stamp_of)
}

/// One path looked at: missing (`stamp` is `None`), rejected (`rejected` says why) or the
/// debug file found.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub path: String,
    pub via: DebugSource,
    stamp: PathStamp,
    pub rejected: Option<String>,
}

/// The outcome of one search for a binary's debug file.
#[derive(Debug)]
pub struct DebugLookup {
    dirs: Vec<String>,
    build_id: Option<Vec<u8>>,
    debuglink: Option<(String, u32)>,
    /// Every candidate looked at, in order, up to and including the one found.
    tried: Vec<Candidate>,
    found: Option<usize>,
}

/// The debug file found for a binary, read and checked.
pub struct DebugFile {
    pub path: String,
    pub via: DebugSource,
    pub data: Vec<u8>,
    pub meta: fs::Metadata,
    /// Whether the bytes are known to be the ones `meta` describes (#629).
    pub unchanged: bool,
}

/// Lookups by the binary's identity. More than the derived-index caches keep: a process
/// maps tens of libraries, and a lookup is small.
static DEBUG_LOOKUPS: FileCache<DebugLookup> = FileCache::with_capacity(64);

impl DebugLookup {
    pub fn found(&self) -> Option<&Candidate> {
        self.found.map(|i| &self.tried[i])
    }

    pub fn rejected(&self) -> impl Iterator<Item = &Candidate> {
        self.tried.iter().filter(|c| c.rejected.is_some())
    }

    /// Whether a new search would look at the same files and find them unchanged.
    pub fn still_current(&self) -> bool {
        self.dirs == debug_dirs() && self.tried.iter().all(|c| path_stamp(&c.path) == c.stamp)
    }

    /// Why there is no DWARF to read, for a file whose own `section` is missing:
    /// what was searched and rejected, and where a debug file would be found.
    pub fn missing_reason(&self, section: &str) -> String {
        let mut why = match &self.debuglink {
            Some((name, _)) => format!(
                "no {section} section; its debug info is in `{name}` (.gnu_debuglink), \
                 which was not found"
            ),
            None => format!("no {section} section (stripped or built without -g)"),
        };
        let rejected: Vec<String> = self
            .rejected()
            .map(|c| format!("{}: {}", c.path, c.rejected.as_deref().unwrap_or_default()))
            .collect();
        if !rejected.is_empty() {
            why.push_str(&format!("; rejected {}", capped_list(&rejected, "; ")));
        }
        if let Some(at) = self.build_id_path() {
            why.push_str(&format!(
                "; install its distro debug package or put its debug file at {at}"
            ));
        }
        why
    }

    /// Where a debug file for this build-id goes under the first debug dir.
    pub fn build_id_path(&self) -> Option<String> {
        let id = self.build_id.as_deref()?;
        let dir = self.dirs.first()?;
        build_id_candidate(dir, id)
    }
}

fn build_id_candidate(dir: &str, id: &[u8]) -> Option<String> {
    if id.len() < 2 {
        return None;
    }
    let hex = hex::encode(id);
    Some(format!("{dir}/.build-id/{}/{}.debug", &hex[..2], &hex[2..]))
}

/// The candidates for a binary at `path`, in gdb's order.
fn candidates(
    path: &str,
    dirs: &[String],
    build_id: Option<&[u8]>,
    debuglink: Option<&str>,
) -> Vec<(String, DebugSource)> {
    let mut out = Vec::new();
    if let Some(id) = build_id {
        for dir in dirs {
            if let Some(c) = build_id_candidate(dir, id) {
                out.push((c, DebugSource::BuildId));
            }
        }
    }
    let plain = |n: &str| !n.is_empty() && !n.contains('/') && n != "." && n != "..";
    if let Some(name) = debuglink.filter(|n| plain(n)) {
        let bindir = Path::new(path)
            .parent()
            .map(|p| p.to_string_lossy().trim_end_matches('/').to_string())
            .unwrap_or_default();
        out.push((format!("{bindir}/{name}"), DebugSource::Debuglink));
        out.push((format!("{bindir}/.debug/{name}"), DebugSource::Debuglink));
        for dir in dirs {
            out.push((format!("{dir}{bindir}/{name}"), DebugSource::Debuglink));
        }
    }
    let mut seen = HashSet::new();
    out.retain(|(p, _)| seen.insert(p.clone()));
    out
}

/// Why `data` (a candidate reached `via`) is not the debug file of a binary with
/// `build_id` and `debuglink`, or `None` when it is.
fn mismatch(
    data: &[u8],
    via: DebugSource,
    build_id: Option<&[u8]>,
    debuglink: Option<&(String, u32)>,
) -> Option<String> {
    let file = match object::File::parse(data) {
        Ok(f) => f,
        Err(e) => return Some(format!("not a readable ELF file ({e})")),
    };
    if file.section_by_name(".debug_info").is_none() {
        return Some("has no .debug_info section".into());
    }
    let theirs = file.build_id().ok().flatten();
    if via == DebugSource::Debuglink {
        let want = debuglink.map_or(0, |(_, crc)| *crc);
        let got = crc32fast::hash(data);
        if got != want {
            return Some(format!(
                "CRC32 0x{got:08x} does not match the 0x{want:08x} .gnu_debuglink records"
            ));
        }
    }
    match (build_id, theirs) {
        (Some(ours), Some(theirs)) if ours != theirs => Some(format!(
            "build-id {} does not match the binary's {}",
            hex::encode(theirs),
            hex::encode(ours)
        )),
        (Some(_), None) if via == DebugSource::BuildId => Some("has no build-id note".into()),
        _ => None,
    }
}

/// Reads a candidate whole, within the ELF size limit.
fn read_candidate(path: &str, started: SystemTime) -> Result<(Vec<u8>, fs::Metadata, bool)> {
    let mut handle = fs::File::open(path)?;
    let meta = handle.metadata()?;
    if !meta.is_file() {
        bail!("not a regular file");
    }
    if meta.len() > MAX_ELF_BYTES {
        bail!("over the {MAX_ELF_BYTES}-byte limit for ELF files");
    }
    let (data, unchanged) = read_unchanged(&mut handle, path, &meta, started)?;
    Ok((data, meta, unchanged))
}

/// Searches every candidate in order; the first that checks out wins.
fn search(path: &str, file: &object::File<'_>) -> (DebugLookup, Option<DebugFile>) {
    let started = SystemTime::now();
    let build_id = file.build_id().ok().flatten().map(<[u8]>::to_vec);
    let debuglink = file
        .gnu_debuglink()
        .ok()
        .flatten()
        .map(|(name, crc)| (String::from_utf8_lossy(name).into_owned(), crc));
    let own = path_stamp(path);
    let mut lookup = DebugLookup {
        dirs: debug_dirs(),
        build_id,
        debuglink,
        tried: Vec::new(),
        found: None,
    };
    let list = candidates(
        path,
        &lookup.dirs,
        lookup.build_id.as_deref(),
        lookup.debuglink.as_ref().map(|(n, _)| n.as_str()),
    );
    for (candidate, via) in list {
        let stamp = path_stamp(&candidate);
        let mut tried = Candidate {
            path: candidate.clone(),
            via,
            stamp,
            rejected: None,
        };
        if stamp.is_none() {
            lookup.tried.push(tried);
            continue;
        }
        let same_inode =
            |a: PathStamp, b: PathStamp| a.zip(b).is_some_and(|(a, b)| (a.0, a.1) == (b.0, b.1));
        if same_inode(stamp, own) {
            tried.rejected = Some("is the binary itself".into());
            lookup.tried.push(tried);
            continue;
        }
        let read = read_candidate(&candidate, started).map_err(|e| format!("unreadable: {e:#}"));
        let checked = read.and_then(|(data, meta, unchanged)| {
            match mismatch(
                &data,
                via,
                lookup.build_id.as_deref(),
                lookup.debuglink.as_ref(),
            ) {
                Some(why) => Err(why),
                None => Ok((data, meta, unchanged)),
            }
        });
        match checked {
            Ok((data, meta, unchanged)) => {
                // The stamp of the bytes checked, so a change after this read shows.
                tried.stamp = stamp_of(&meta);
                lookup.tried.push(tried);
                lookup.found = Some(lookup.tried.len() - 1);
                let found = DebugFile {
                    path: candidate,
                    via,
                    data,
                    meta,
                    unchanged,
                };
                return (lookup, Some(found));
            }
            Err(why) => {
                tracing::debug!("{path}: debug file candidate {candidate} rejected: {why}");
                tried.rejected = Some(why);
                lookup.tried.push(tried);
            }
        }
    }
    (lookup, None)
}

/// The separate debug file of the binary at `path` (parsed as `file`, with no
/// `.debug_info` of its own), read and checked, with the lookup that found it or why
/// there is none. `meta` (the binary's, when its bytes are known to be the ones read)
/// keys the cached lookup.
pub fn separate_debug_file(
    path: &str,
    meta: Option<&fs::Metadata>,
    file: &object::File<'_>,
) -> (Arc<DebugLookup>, Option<DebugFile>) {
    let Some(meta) = meta else {
        let (lookup, found) = search(path, file);
        return (Arc::new(lookup), found);
    };
    let id = DwarfFileId::new(path, meta, file.build_id().ok().flatten());
    let mut searched: Option<DebugFile> = None;
    let mut fresh = false;
    let lookup = DEBUG_LOOKUPS.get_checked_or_build(&id, DebugLookup::still_current, || {
        fresh = true;
        let (lookup, found) = search(path, file);
        searched = found;
        lookup
    });
    if fresh {
        return (lookup, searched);
    }
    let Some(found) = lookup.found() else {
        return (lookup, None);
    };
    // Found before: read it again and check the bytes read, which may not be the bytes
    // checked then.
    let reread = read_candidate(&found.path, SystemTime::now())
        .ok()
        .filter(|(data, ..)| {
            mismatch(
                data,
                found.via,
                lookup.build_id.as_deref(),
                lookup.debuglink.as_ref(),
            )
            .is_none()
        });
    match reread {
        Some((data, meta, unchanged)) => {
            let found = DebugFile {
                path: found.path.clone(),
                via: found.via,
                data,
                meta,
                unchanged,
            };
            (lookup, Some(found))
        }
        None => {
            let (lookup, found) = search(path, file);
            (Arc::new(lookup), found)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_follow_gdbs_order() {
        let dirs = vec![
            "/workspace/.debug".to_string(),
            "/usr/lib/debug".to_string(),
        ];
        let got = candidates(
            "/usr/lib/x86_64-linux-gnu/libc.so.6",
            &dirs,
            Some(&[0xab, 0xcd, 0xef]),
            Some("libc.so.6.debug"),
        );
        let paths: Vec<&str> = got.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            [
                "/workspace/.debug/.build-id/ab/cdef.debug",
                "/usr/lib/debug/.build-id/ab/cdef.debug",
                "/usr/lib/x86_64-linux-gnu/libc.so.6.debug",
                "/usr/lib/x86_64-linux-gnu/.debug/libc.so.6.debug",
                "/workspace/.debug/usr/lib/x86_64-linux-gnu/libc.so.6.debug",
                "/usr/lib/debug/usr/lib/x86_64-linux-gnu/libc.so.6.debug",
            ]
        );
        assert_eq!(got[0].1, DebugSource::BuildId);
        assert_eq!(got[2].1, DebugSource::Debuglink);
        // A debuglink that names a path is not followed; a one-byte build-id has no path.
        assert!(candidates("/p/prog", &dirs, Some(&[1]), Some("../etc/x")).is_empty());
    }

    #[test]
    fn debug_dirs_keep_absolute_paths_only() {
        assert_eq!(
            split_dirs("/a/:rel::/b"),
            ["/a".to_string(), "/b".to_string()]
        );
    }
}
