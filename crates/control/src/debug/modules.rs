// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Binary identity of every mapped ELF on the IR Module nodes (#453).
//!
//! At launch, attach and exec, and at a stop whose mapped file set changed (a library was
//! loaded), each file-backed mapping's ELF is identified (`crate::binary_id`: build-id,
//! streamed sha256, DWARF producers, cached by file stat) and its Module node synced. The
//! main binary is always read through `/proc/<pid>/exe`, deleted or not (a binary
//! rebuilt at its path while running, an unlinked copy run with `fexecve`), so another
//! build at the same path is never taken for the one running. Another mapping whose file
//! was deleted or replaced since it was mapped is read through
//! `/proc/<pid>/map_files/<range>` when the kernel lets us (it needs
//! `CAP_CHECKPOINT_RESTORE`); otherwise its identity is unknown, with a note, and never
//! the bytes now at its path.
//!
//! Cost: the mapped-file signature is a hash over the regions the stop already read (no
//! extra `/proc` read), so a stop that maps nothing new identifies nothing.

use std::hash::{Hash, Hasher};
use std::os::unix::fs::MetadataExt;

use super::*;
use crate::ir::{ModuleRecord, NodeKind};

/// At most this many distinct files are identified per process.
const MAX_MODULES: usize = 256;

/// A hash of the file-backed mappings (path, inode, start): equal when no file was mapped
/// or unmapped.
fn module_signature(regions: &[memory::MemRegion]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for r in regions.iter().filter(|r| r.inode != 0) {
        (&r.path, r.inode, r.start).hash(&mut h);
    }
    h.finish()
}

/// A mapping's file path, without the kernel's ` (deleted)` suffix, and whether it had
/// one: absolute and file-backed, not a device.
fn module_path(r: &memory::MemRegion) -> Option<(&str, bool)> {
    let p = r.path.as_str();
    if r.inode == 0 || !p.starts_with('/') || p.starts_with("/dev/") {
        return None;
    }
    Some(match p.strip_suffix(" (deleted)") {
        Some(p) => (p, true),
        None => (p, false),
    })
}

impl DebugSession {
    /// Read `pid`'s maps (through a live thread) and sync its modules now.
    pub(super) fn sync_modules_now(&mut self, pid: i32) -> Option<Value> {
        let via = self
            .targets
            .get(&pid)
            .map_or(pid, |s| s.mem_task().as_raw());
        let regions = memory::read_regions(via).ok()?;
        self.sync_modules(pid, &regions, true)
    }

    /// Identify the ELFs `pid` maps and sync their IR Module nodes. Unless `force`, does
    /// nothing when the mapped file set is the one synced last. Returns the main binary's
    /// change when another build of its path was current (`IrGraph::sync_modules`).
    pub(super) fn sync_modules(
        &mut self,
        pid: i32,
        regions: &[memory::MemRegion],
        force: bool,
    ) -> Option<Value> {
        let sig = module_signature(regions);
        if !force && self.module_sigs.get(&pid) == Some(&sig) {
            return None;
        }
        let process_id = IrGraph::stable_id(NodeKind::Process, &pid.to_string());
        if !self.ir.nodes.contains_key(&process_id) {
            return None;
        }
        self.module_sigs.insert(pid, sig);
        let via = self
            .targets
            .get(&pid)
            .map_or(pid, |s| s.mem_task().as_raw());
        let exe_link = format!("/proc/{via}/exe");
        let exe = fs::read_link(&exe_link).ok().map(|p| {
            p.to_string_lossy()
                .trim_end_matches(" (deleted)")
                .to_string()
        });
        let mut records: Vec<ModuleRecord> = Vec::new();
        // The mapped file of each record: its maps path as written and inode.
        let mut files: Vec<(&str, u64)> = Vec::new();
        let mut truncated: Vec<(&str, u64)> = Vec::new();
        for r in regions {
            let Some((path, deleted)) = module_path(r) else {
                continue;
            };
            let file = (r.path.as_str(), r.inode);
            if let Some(i) = files.iter().position(|f| *f == file) {
                records[i].ranges.push((r.start, r.end));
                continue;
            }
            if records.len() >= MAX_MODULES {
                if !truncated.contains(&file) {
                    truncated.push(file);
                }
                continue;
            }
            files.push(file);
            let main = exe.as_deref() == Some(path);
            let map_file = || {
                let at = format!("/proc/{via}/map_files/{:x}-{:x}", r.start, r.end);
                fs::File::open(at).map_err(|e| {
                    format!(
                        "{path} was {} since it was mapped and its mapping could not be \
                         opened through /proc/<pid>/map_files ({e}): identity unknown",
                        if deleted { "deleted" } else { "replaced" }
                    )
                })
            };
            let opened = if main {
                // Deleted or not: the running executable itself.
                fs::File::open(&exe_link).map_err(|e| format!("{exe_link}: {e}"))
            } else if deleted {
                map_file()
            } else {
                fs::File::open(path).map_err(|e| format!("{path}: {e}"))
            };
            let identified = opened.and_then(|f| {
                // A library rebuilt at its path since it was mapped is not the mapped one:
                // read the mapped one, or say it is unknown.
                let ino = f.metadata().map_err(|e| e.to_string())?.ino();
                let f = if !main && ino != r.inode {
                    map_file()?
                } else {
                    f
                };
                self.binary_ids.identify(&f)
            });
            let (identity, error) = match identified {
                Ok(i) => (Some(i), None),
                Err(e) => (None, Some(e)),
            };
            records.push(ModuleRecord {
                path: path.to_string(),
                main,
                identity,
                error,
                ranges: vec![(r.start, r.end)],
            });
        }
        // The main module first, so a change of it is reported before its libraries.
        records.sort_by_key(|m| !m.main);
        self.ir
            .set_modules_truncated(&process_id, truncated.len(), MAX_MODULES);
        self.ir.sync_modules(&process_id, &records)
    }
}
