// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Binary identity of every mapped ELF on the IR Module nodes (#453).
//!
//! At launch, attach and exec, and at a stop whose mapped file set changed (a library was
//! loaded), each file-backed mapping's ELF is identified (`crate::binary_id`: build-id,
//! streamed sha256, DWARF producers, cached by file stat) and its Module node synced. The
//! main binary is read through `/proc/<pid>/exe`, so a binary rebuilt at the same path
//! after the launch is never taken for the one running.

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

/// A mapping's file path when it names a regular file that can be opened: absolute, not a
/// device, memfd or deleted file.
fn module_path(r: &memory::MemRegion) -> Option<&str> {
    let p = r.path.as_str();
    (r.inode != 0
        && p.starts_with('/')
        && !p.starts_with("/dev/")
        && !p.starts_with("/memfd:")
        && !p.ends_with(" (deleted)"))
    .then_some(p)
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
        for r in regions {
            let Some(path) = module_path(r) else {
                continue;
            };
            if let Some(m) = records.iter_mut().find(|m| m.path == path) {
                m.ranges.push((r.start, r.end));
                continue;
            }
            if records.len() >= MAX_MODULES {
                continue;
            }
            let main = exe.as_deref() == Some(path);
            let opened = if main {
                fs::File::open(&exe_link)
            } else {
                fs::File::open(path)
            };
            let identified = opened.map_err(|e| format!("{path}: {e}")).and_then(|f| {
                // A library rebuilt at its path since it was mapped is not the mapped one.
                let ino = f.metadata().map_err(|e| e.to_string())?.ino();
                if !main && ino != r.inode {
                    return Err(format!(
                        "{path} was replaced since it was mapped (inode {} -> {ino})",
                        r.inode
                    ));
                }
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
        self.ir.sync_modules(&process_id, &records)
    }
}
