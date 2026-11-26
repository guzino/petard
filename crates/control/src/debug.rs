// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Linux ptrace + /proc session for the target process.

use crate::ir::IrGraph;
use anyhow::{anyhow, bail, Context, Result};
use nix::errno::Errno;
use nix::sys::ptrace;
use nix::sys::signal::Signal;
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{IoSlice, IoSliceMut};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MapEntry {
    pub start: u64,
    pub end: u64,
    pub perms: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StopReason {
    pub kind: String,
    pub signal: Option<String>,
    pub exit_code: Option<i32>,
    pub breakpoint_id: Option<u64>,
}

struct SoftBreakpoint {
    id: u64,
    addr: u64,
    original: u8,
    enabled: bool,
    hit_count: u64,
}

pub struct DebugSession {
    pid: Option<Pid>,
    binary: Option<String>,
    args: Vec<String>,
    breakpoints: HashMap<u64, SoftBreakpoint>,
    next_bp_id: u64,
    /// Soft-BP id whose original byte is restored and RIP sits on the site.
    /// Next continue/step must single-step past before re-planting 0xCC.
    pending_rearm: Option<u64>,
    pub ir: IrGraph,
}

impl DebugSession {
    pub fn new() -> Self {
        Self {
            pid: None,
            binary: None,
            args: Vec::new(),
            breakpoints: HashMap::new(),
            next_bp_id: 1,
            pending_rearm: None,
            ir: IrGraph::new(),
        }
    }

    pub fn launch(&mut self, binary: &str, args: &[String], env: &HashMap<String, String>) -> Result<serde_json::Value> {
        self.ensure_slot_for_new_target()?;
        let bin_path = Path::new(binary);
        if !bin_path.exists() {
            bail!("binary not found: {binary}");
        }

        // Use Command::pre_exec (runs in the child after fork) so we never
        // call fork() directly from the multithreaded tokio runtime.
        let mut cmd = Command::new(binary);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        unsafe {
            cmd.pre_exec(|| {
                ptrace::traceme().map_err(|e| std::io::Error::other(e))?;
                Ok(())
            });
        }
        let child_proc = cmd.spawn().context("spawn target under ptrace")?;
        let child = Pid::from_raw(child_proc.id() as i32);
        // Drop Child without waiting; we own the process via ptrace.
        // Stdio is null so we do not need to drain pipes.
        std::mem::forget(child_proc);

        // First stop is SIGTRAP after traceme / exec.
        let status = wait_for_stop(child).map_err(|e| {
            self.clear_session("launch_wait_failed");
            e
        })?;
        if matches!(status, WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _)) {
            self.note_process_gone(child, &status);
            bail!("target exited during launch: {status:?}");
        }
        ptrace::setoptions(
            child,
            ptrace::Options::PTRACE_O_TRACEEXEC
                | ptrace::Options::PTRACE_O_EXITKILL
                | ptrace::Options::PTRACE_O_TRACESYSGOOD,
        )
        .context("setoptions")?;

        self.pid = Some(child);
        self.binary = Some(binary.to_string());
        self.args = args.to_vec();
        self.breakpoints.clear();
        self.pending_rearm = None;
        let process_id = self.sync_ir_process("stopped");
        let maps = self.maps().map_err(|e| self.escalate_gone(e))?;
        self.sync_ir_maps(&maps, &process_id);
        Ok(serde_json::json!({
            "pid": child.as_raw(),
            "maps": maps,
        }))
    }

    pub fn attach(&mut self, pid: i32) -> Result<serde_json::Value> {
        self.ensure_slot_for_new_target()?;
        let child = Pid::from_raw(pid);
        ptrace::attach(child).context("ptrace attach")?;
        let status = wait_for_stop(child).map_err(|e| {
            let _ = ptrace::detach(child, None);
            e
        })?;
        if matches!(status, WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _)) {
            bail!("target exited during attach: {status:?}");
        }
        ptrace::setoptions(
            child,
            ptrace::Options::PTRACE_O_EXITKILL | ptrace::Options::PTRACE_O_TRACESYSGOOD,
        )
        .ok();
        self.pid = Some(child);
        self.binary = Some(format!("/proc/{pid}/exe"));
        self.args.clear();
        self.breakpoints.clear();
        self.pending_rearm = None;
        self.sync_ir_process("stopped");
        if let Ok(maps) = self.maps() {
            if let Some(process_id) = self.ir.process_node_id() {
                self.sync_ir_maps(&maps, &process_id);
            }
        }
        Ok(serde_json::json!({ "ok": true, "pid": pid }))
    }

    /// Detach from a live target (restores soft-BP bytes) and clear the session.
    pub fn detach(&mut self) -> Result<serde_json::Value> {
        if let Some(pid) = self.pid {
            self.restore_all_originals(pid);
            let _ = ptrace::detach(pid, None);
        }
        self.clear_session("detached");
        Ok(serde_json::json!({ "ok": true }))
    }

    /// Kill (if alive) and clear session so launch/attach can run again.
    pub fn reset(&mut self) -> Result<serde_json::Value> {
        if let Some(pid) = self.pid {
            self.restore_all_originals(pid);
            let _ = nix::sys::signal::kill(pid, Signal::SIGKILL);
            // Reap if possible so we do not leave a zombie.
            let _ = waitpid(pid, Some(WaitPidFlag::WNOHANG));
            let _ = ptrace::detach(pid, None);
        }
        self.clear_session("reset");
        Ok(serde_json::json!({ "ok": true }))
    }

    pub fn stop(&mut self) -> Result<serde_json::Value> {
        let pid = self.require_pid()?;
        match nix::sys::signal::kill(pid, Signal::SIGSTOP) {
            Ok(()) => {}
            Err(Errno::ESRCH) => {
                self.clear_session("gone");
                return Ok(serde_json::json!({ "ok": true, "reset": true, "reason": "ESRCH" }));
            }
            Err(e) => return Err(anyhow!("SIGSTOP: {e}")),
        }
        match wait_for_stop(pid) {
            Ok(status) => {
                if matches!(status, WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _)) {
                    self.note_process_gone(pid, &status);
                    return Ok(serde_json::json!({ "ok": true, "reset": true, "status": format!("{status:?}") }));
                }
                self.sync_ir_process("stopped");
                Ok(serde_json::json!({ "ok": true }))
            }
            Err(e) => {
                if is_esrch_anyhow(&e) || !process_alive(pid) {
                    self.clear_session("gone");
                    Ok(serde_json::json!({ "ok": true, "reset": true, "reason": format!("{e:#}") }))
                } else {
                    Err(e)
                }
            }
        }
    }

    pub fn cont(&mut self) -> Result<serde_json::Value> {
        self.require_live_pid()?;
        // Classic soft-BP: step off the restored site before re-planting int3.
        self.step_past_pending_rearm()?;
        let pid = self.require_live_pid()?;
        self.apply_all_breakpoints().map_err(|e| self.escalate_gone(e))?;
        ptrace::cont(pid, None).map_err(|e| self.escalate_gone(anyhow!("PTRACE_CONT: {e}")))?;
        let reason = self.wait_stop_reason()?;
        Ok(serde_json::json!({ "stop_reason": reason }))
    }

    pub fn step(&mut self) -> Result<serde_json::Value> {
        let pid = self.require_live_pid()?;
        if self.pending_rearm.is_some() {
            // User step while sitting on a hit soft-BP: one instruction, then re-arm.
            self.step_past_pending_rearm()?;
            let reason = StopReason {
                kind: "step".into(),
                signal: Some("SIGTRAP".into()),
                exit_code: None,
                breakpoint_id: None,
            };
            if self.pid.is_some() {
                self.sync_ir_process("stopped");
            }
            return Ok(serde_json::json!({ "stop_reason": reason }));
        }
        // Avoid planting int3 under the current RIP for this single step.
        self.apply_breakpoints_except_rip(pid)
            .map_err(|e| self.escalate_gone(e))?;
        ptrace::step(pid, None).map_err(|e| self.escalate_gone(anyhow!("PTRACE_SINGLESTEP: {e}")))?;
        let reason = self.wait_stop_reason()?;
        Ok(serde_json::json!({ "stop_reason": reason }))
    }

    /// Phase 0 naive step_over: single-step (no call-skip yet).
    pub fn step_over(&mut self) -> Result<serde_json::Value> {
        self.step()
    }

    pub fn read_memory(&mut self, addr: u64, len: usize) -> Result<serde_json::Value> {
        let pid = self.require_live_pid()?;
        if len == 0 || len > 1024 * 1024 {
            bail!("len must be 1..=1048576");
        }
        let mut buf = vec![0u8; len];
        read_proc_mem(pid, addr, &mut buf).map_err(|e| self.escalate_gone(e))?;
        let process_id = self.ir.process_node_id();
        self.ir
            .record_memory_op(addr, len, "read_memory", process_id.as_deref());
        Ok(serde_json::json!({
            "addr": addr,
            "len": len,
            "data_hex": hex::encode(&buf),
        }))
    }

    pub fn write_memory(&mut self, addr: u64, data_hex: &str) -> Result<serde_json::Value> {
        let pid = self.require_live_pid()?;
        let data = hex::decode(data_hex).context("data must be hex")?;
        if data.is_empty() || data.len() > 1024 * 1024 {
            bail!("data length must be 1..=1048576");
        }
        write_proc_mem(pid, addr, &data).map_err(|e| self.escalate_gone(e))?;
        let process_id = self.ir.process_node_id();
        self.ir
            .record_memory_op(addr, data.len(), "write_memory", process_id.as_deref());
        Ok(serde_json::json!({ "ok": true, "addr": addr, "len": data.len() }))
    }

    pub fn get_regs(&mut self) -> Result<serde_json::Value> {
        let pid = self.require_live_pid()?;
        let regs = get_user_regs(pid).map_err(|e| self.escalate_gone(e))?;
        Ok(serde_json::json!({ "regs": regs }))
    }

    pub fn set_regs(&mut self, regs: &serde_json::Value) -> Result<serde_json::Value> {
        let pid = self.require_live_pid()?;
        set_user_regs(pid, regs).map_err(|e| self.escalate_gone(e))?;
        Ok(serde_json::json!({ "ok": true }))
    }

    pub fn set_breakpoint(&mut self, addr: u64) -> Result<serde_json::Value> {
        let pid = self.require_live_pid()?;
        let mut original = [0u8; 1];
        read_proc_mem(pid, addr, &mut original).map_err(|e| self.escalate_gone(e))?;
        // If planting on current RIP, leave original in place until continue
        // plants int3 — actually plant now (stopped); continue will hit then step-past.
        write_proc_mem(pid, addr, &[0xCCu8]).map_err(|e| self.escalate_gone(e))?;
        let id = self.next_bp_id;
        self.next_bp_id += 1;
        self.breakpoints.insert(
            id,
            SoftBreakpoint {
                id,
                addr,
                original: original[0],
                enabled: true,
                hit_count: 0,
            },
        );
        self.sync_ir_breakpoints();
        Ok(serde_json::json!({ "id": id, "addr": addr }))
    }

    pub fn remove_breakpoint(&mut self, id: u64) -> Result<serde_json::Value> {
        let pid = self.require_live_pid()?;
        let bp = self
            .breakpoints
            .remove(&id)
            .ok_or_else(|| anyhow!("unknown breakpoint id {id}"))?;
        if self.pending_rearm == Some(id) {
            self.pending_rearm = None;
        }
        // Always restore original byte when removing.
        write_proc_mem(pid, bp.addr, &[bp.original]).map_err(|e| self.escalate_gone(e))?;
        self.sync_ir_breakpoints();
        Ok(serde_json::json!({ "ok": true }))
    }

    pub fn maps(&mut self) -> Result<Vec<MapEntry>> {
        let pid = self.require_live_pid()?;
        parse_maps(pid.as_raw()).map_err(|e| self.escalate_gone(e))
    }

    pub fn snapshot_ir(&self) -> serde_json::Value {
        serde_json::to_value(&self.ir).unwrap_or_else(|_| serde_json::json!({}))
    }

    /// True when a live debuggee pid is held (may still be gone; prefer detach/reset).
    pub fn has_live_target(&self) -> bool {
        self.pid.is_some()
    }

    fn ensure_slot_for_new_target(&mut self) -> Result<()> {
        if let Some(pid) = self.pid {
            if process_alive(pid) {
                bail!("a target is already attached; call detach or reset first");
            }
            // Stale pid (process gone without a wait path clearing it).
            self.clear_session("dead");
        }
        Ok(())
    }

    fn require_pid(&self) -> Result<Pid> {
        self.pid
            .ok_or_else(|| anyhow!("no target process; call launch or attach first"))
    }

    fn require_live_pid(&mut self) -> Result<Pid> {
        let pid = self.require_pid()?;
        if !process_alive(pid) {
            self.clear_session("gone");
            bail!("target process gone (ESRCH); session reset — call launch or attach");
        }
        Ok(pid)
    }

    fn escalate_gone(&mut self, err: anyhow::Error) -> anyhow::Error {
        if is_esrch_anyhow(&err) {
            if let Some(pid) = self.pid {
                if !process_alive(pid) {
                    self.clear_session("gone");
                    return anyhow!("target process gone (ESRCH); session reset: {err:#}");
                }
            }
        }
        err
    }

    fn clear_session(&mut self, state: &str) {
        if let Some(pid) = self.pid {
            self.ir.set_process(
                pid.as_raw(),
                &self.binary.clone().unwrap_or_default(),
                &self.args,
                state,
                "session_clear",
            );
        }
        // Retire session-scoped runtime attachments; keep historical Process/Module.
        self.ir.clear_session_runtime();
        self.pid = None;
        self.breakpoints.clear();
        self.pending_rearm = None;
        self.next_bp_id = 1;
        self.binary = None;
        self.args.clear();
    }

    fn note_process_gone(&mut self, pid: Pid, status: &WaitStatus) {
        let state = match status {
            WaitStatus::Exited(_, _) => "exited",
            WaitStatus::Signaled(_, _, _) => "signaled",
            _ => "gone",
        };
        let process_id = self.ir.set_process(
            pid.as_raw(),
            &self.binary.clone().unwrap_or_default(),
            &self.args,
            state,
            "process_gone",
        );
        if let WaitStatus::Exited(_, code) = status {
            if let Some(node) = self.ir.nodes.get_mut(&process_id) {
                node.props
                    .insert("exit_code".into(), serde_json::json!(code));
            }
        }
        self.ir.clear_session_runtime();
        self.pid = None;
        self.breakpoints.clear();
        self.pending_rearm = None;
        self.next_bp_id = 1;
        self.binary = None;
        self.args.clear();
    }

    fn sync_ir_process(&mut self, state: &str) -> String {
        let pid = match self.pid {
            Some(p) => p,
            None => return String::new(),
        };
        self.ir.set_process(
            pid.as_raw(),
            &self.binary.clone().unwrap_or_default(),
            &self.args,
            state,
            "sync_process",
        )
    }

    fn sync_ir_breakpoints(&mut self) {
        let process_id = self.ir.process_node_id();
        let bps: Vec<_> = self
            .breakpoints
            .values()
            .map(|b| (b.id, b.addr, b.enabled, b.hit_count))
            .collect();
        self.ir
            .sync_breakpoints(bps.into_iter(), process_id.as_deref());
    }

    fn sync_ir_maps(&mut self, maps: &[MapEntry], process_id: &str) {
        // Phase 1: keep at most 64 MemoryRegion nodes in the IR (full maps via maps tool).
        const IR_MAP_LIMIT: usize = 64;
        let slice: Vec<_> = maps
            .iter()
            .take(IR_MAP_LIMIT)
            .map(|m| (m.start, m.end, m.perms.as_str(), m.path.as_str()))
            .collect();
        self.ir.sync_memory_maps(&slice, process_id);
        if let Some(node) = self.ir.nodes.get_mut(process_id) {
            node.props
                .insert("ir_map_regions".into(), serde_json::json!(slice.len()));
            node.props
                .insert("ir_map_limit".into(), serde_json::json!(IR_MAP_LIMIT));
            node.props
                .insert("maps_total".into(), serde_json::json!(maps.len()));
        }
    }

    fn restore_all_originals(&self, pid: Pid) {
        for bp in self.breakpoints.values() {
            let _ = write_proc_mem(pid, bp.addr, &[bp.original]);
        }
    }

    fn apply_all_breakpoints(&self) -> Result<()> {
        let pid = self.require_pid()?;
        for bp in self.breakpoints.values() {
            if bp.enabled {
                write_proc_mem(pid, bp.addr, &[0xCCu8])?;
            }
        }
        Ok(())
    }

    fn apply_breakpoints_except_rip(&self, pid: Pid) -> Result<()> {
        let regs = get_user_regs(pid)?;
        let rip = regs.get("rip").and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
        for bp in self.breakpoints.values() {
            if !bp.enabled {
                continue;
            }
            if bp.addr == rip {
                // Keep original instruction under RIP for this step.
                write_proc_mem(pid, bp.addr, &[bp.original])?;
            } else {
                write_proc_mem(pid, bp.addr, &[0xCCu8])?;
            }
        }
        Ok(())
    }

    /// If a soft-BP was just hit (original restored, RIP on site), single-step
    /// one instruction then re-plant 0xCC so a following CONT does not re-trap.
    fn step_past_pending_rearm(&mut self) -> Result<()> {
        let Some(bp_id) = self.pending_rearm.take() else {
            return Ok(());
        };
        let pid = self.require_live_pid()?;
        let (addr, original) = {
            let bp = self
                .breakpoints
                .get(&bp_id)
                .ok_or_else(|| anyhow!("pending_rearm id {bp_id} missing"))?;
            (bp.addr, bp.original)
        };
        // Ensure original byte is in place (RIP is at addr).
        write_proc_mem(pid, addr, &[original]).map_err(|e| self.escalate_gone(e))?;
        ptrace::step(pid, None).map_err(|e| self.escalate_gone(anyhow!("step past BP: {e}")))?;
        let status = wait_for_stop(pid).map_err(|e| self.escalate_gone(e))?;
        match status {
            WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _) => {
                self.note_process_gone(pid, &status);
                return Ok(());
            }
            _ => {}
        }
        // Re-arm the soft breakpoint behind the instruction pointer.
        if let Some(bp) = self.breakpoints.get_mut(&bp_id) {
            bp.enabled = true;
            write_proc_mem(pid, bp.addr, &[0xCCu8]).map_err(|e| self.escalate_gone(e))?;
        }
        self.sync_ir_breakpoints();
        Ok(())
    }

    fn wait_stop_reason(&mut self) -> Result<StopReason> {
        let pid = self.require_pid()?;
        let status = wait_for_stop(pid).map_err(|e| self.escalate_gone(e))?;
        match status {
            WaitStatus::Exited(_, code) => {
                self.note_process_gone(pid, &status);
                Ok(StopReason {
                    kind: "exited".into(),
                    signal: None,
                    exit_code: Some(code),
                    breakpoint_id: None,
                })
            }
            WaitStatus::Signaled(_, sig, _) => {
                self.note_process_gone(pid, &status);
                Ok(StopReason {
                    kind: "signaled".into(),
                    signal: Some(format!("{sig:?}")),
                    exit_code: None,
                    breakpoint_id: None,
                })
            }
            WaitStatus::Stopped(_, sig) => {
                let mut breakpoint_id = None;
                if sig == Signal::SIGTRAP {
                    if let Ok(regs) = get_user_regs(pid) {
                        if let Some(rip) = regs.get("rip").and_then(|v| v.as_u64()) {
                            let hit_addr = rip.saturating_sub(1);
                            if let Some((id, bp)) = self
                                .breakpoints
                                .iter_mut()
                                .find(|(_, b)| b.enabled && b.addr == hit_addr)
                                .map(|(id, b)| (*id, b))
                            {
                                bp.hit_count += 1;
                                // Restore original byte and rewind RIP onto the site.
                                write_proc_mem(pid, bp.addr, &[bp.original])?;
                                let mut new_regs = regs.clone();
                                new_regs["rip"] = serde_json::json!(hit_addr);
                                set_user_regs(pid, &new_regs)?;
                                // Do not re-plant yet — mark pending so continue/step
                                // single-steps past before re-arming.
                                self.pending_rearm = Some(id);
                                breakpoint_id = Some(id);
                                self.sync_ir_breakpoints();
                            }
                        }
                    }
                }
                self.sync_ir_process("stopped");
                Ok(StopReason {
                    kind: if breakpoint_id.is_some() {
                        "breakpoint".into()
                    } else {
                        "signal".into()
                    },
                    signal: Some(format!("{sig:?}")),
                    exit_code: None,
                    breakpoint_id,
                })
            }
            other => Ok(StopReason {
                kind: format!("other:{other:?}"),
                signal: None,
                exit_code: None,
                breakpoint_id: None,
            }),
        }
    }
}

fn process_alive(pid: Pid) -> bool {
    Path::new(&format!("/proc/{}/stat", pid.as_raw())).exists()
}

fn is_esrch_anyhow(err: &anyhow::Error) -> bool {
    let s = format!("{err:#}");
    s.contains("ESRCH") || s.contains("No such process") || s.contains("os error 3")
}

fn wait_for_stop(pid: Pid) -> Result<WaitStatus> {
    loop {
        let status = waitpid(pid, Some(WaitPidFlag::empty())).context("waitpid")?;
        match status {
            WaitStatus::StillAlive => continue,
            s => return Ok(s),
        }
    }
}

fn parse_maps(pid: i32) -> Result<Vec<MapEntry>> {
    let text = fs::read_to_string(format!("/proc/{pid}/maps")).context("read maps")?;
    let mut out = Vec::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let range = parts.next().unwrap_or("");
        let perms = parts.next().unwrap_or("").to_string();
        let _offset = parts.next();
        let _dev = parts.next();
        let _inode = parts.next();
        let path = parts.collect::<Vec<_>>().join(" ");
        let mut segs = range.split('-');
        let start = u64::from_str_radix(segs.next().unwrap_or("0"), 16).unwrap_or(0);
        let end = u64::from_str_radix(segs.next().unwrap_or("0"), 16).unwrap_or(0);
        out.push(MapEntry {
            start,
            end,
            perms,
            path,
        });
    }
    Ok(out)
}

fn read_proc_mem(pid: Pid, addr: u64, buf: &mut [u8]) -> Result<()> {
    let want = buf.len();
    {
        let local = IoSliceMut::new(buf);
        let remote = nix::sys::uio::RemoteIoVec {
            base: addr as usize,
            len: want,
        };
        match nix::sys::uio::process_vm_readv(pid, &mut [local], &[remote]) {
            Ok(n) if n == want => return Ok(()),
            Ok(_) | Err(_) => {}
        }
    }
    let mut offset = 0usize;
    while offset < buf.len() {
        let word = ptrace::read(pid, (addr as usize + offset) as ptrace::AddressType)
            .map_err(|e| anyhow!("ptrace read: {e}"))? as u64;
        let bytes = word.to_ne_bytes();
        let take = (buf.len() - offset).min(8);
        buf[offset..offset + take].copy_from_slice(&bytes[..take]);
        offset += take;
    }
    Ok(())
}

fn write_proc_mem(pid: Pid, addr: u64, data: &[u8]) -> Result<()> {
    let local = IoSlice::new(data);
    let remote = nix::sys::uio::RemoteIoVec {
        base: addr as usize,
        len: data.len(),
    };
    match nix::sys::uio::process_vm_writev(pid, &[local], &[remote]) {
        Ok(n) if n == data.len() => return Ok(()),
        Ok(_) | Err(_) => {}
    }
    let mut offset = 0usize;
    while offset < data.len() {
        let aligned = (addr as usize + offset) & !7;
        let mut word = if aligned == addr as usize + offset && data.len() - offset >= 8 {
            0u64
        } else {
            ptrace::read(pid, aligned as ptrace::AddressType).unwrap_or(0) as u64
        };
        let mut bytes = word.to_ne_bytes();
        while offset < data.len() {
            let bi = (addr as usize + offset) - aligned;
            if bi >= 8 {
                break;
            }
            bytes[bi] = data[offset];
            offset += 1;
        }
        word = u64::from_ne_bytes(bytes);
        unsafe {
            let ret = libc::ptrace(
                libc::PTRACE_POKEDATA,
                pid.as_raw(),
                aligned as *const libc::c_void,
                word as *const libc::c_void,
            );
            if ret == -1 {
                return Err(anyhow!("PTRACE_POKEDATA failed: {}", Errno::last()));
            }
        }
    }
    Ok(())
}

fn get_user_regs(pid: Pid) -> Result<serde_json::Value> {
    let mut regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
    let iov = libc::iovec {
        iov_base: &mut regs as *mut _ as *mut libc::c_void,
        iov_len: std::mem::size_of_val(&regs),
    };
    let ret = unsafe {
        libc::ptrace(
            libc::PTRACE_GETREGSET,
            pid.as_raw(),
            libc::NT_PRSTATUS as *const libc::c_void,
            &iov as *const _ as *const libc::c_void,
        )
    };
    if ret == -1 {
        let ret2 = unsafe {
            libc::ptrace(
                libc::PTRACE_GETREGS,
                pid.as_raw(),
                std::ptr::null::<libc::c_void>(),
                &mut regs as *mut _ as *mut libc::c_void,
            )
        };
        if ret2 == -1 {
            return Err(anyhow!("get regs failed: {}", Errno::last()));
        }
    }
    Ok(serde_json::json!({
        "r15": regs.r15,
        "r14": regs.r14,
        "r13": regs.r13,
        "r12": regs.r12,
        "rbp": regs.rbp,
        "rbx": regs.rbx,
        "r11": regs.r11,
        "r10": regs.r10,
        "r9": regs.r9,
        "r8": regs.r8,
        "rax": regs.rax,
        "rcx": regs.rcx,
        "rdx": regs.rdx,
        "rsi": regs.rsi,
        "rdi": regs.rdi,
        "orig_rax": regs.orig_rax,
        "rip": regs.rip,
        "cs": regs.cs,
        "eflags": regs.eflags,
        "rsp": regs.rsp,
        "ss": regs.ss,
        "fs_base": regs.fs_base,
        "gs_base": regs.gs_base,
        "ds": regs.ds,
        "es": regs.es,
        "fs": regs.fs,
        "gs": regs.gs,
    }))
}

fn set_user_regs(pid: Pid, regs_json: &serde_json::Value) -> Result<()> {
    let mut regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
    let current = get_user_regs(pid)?;
    macro_rules! set_reg {
        ($field:ident) => {
            regs.$field = regs_json
                .get(stringify!($field))
                .and_then(|v| v.as_u64())
                .or_else(|| current.get(stringify!($field)).and_then(|v| v.as_u64()))
                .unwrap_or(0);
        };
    }
    set_reg!(r15);
    set_reg!(r14);
    set_reg!(r13);
    set_reg!(r12);
    set_reg!(rbp);
    set_reg!(rbx);
    set_reg!(r11);
    set_reg!(r10);
    set_reg!(r9);
    set_reg!(r8);
    set_reg!(rax);
    set_reg!(rcx);
    set_reg!(rdx);
    set_reg!(rsi);
    set_reg!(rdi);
    set_reg!(orig_rax);
    set_reg!(rip);
    set_reg!(cs);
    set_reg!(eflags);
    set_reg!(rsp);
    set_reg!(ss);
    set_reg!(fs_base);
    set_reg!(gs_base);
    set_reg!(ds);
    set_reg!(es);
    set_reg!(fs);
    set_reg!(gs);

    let iov = libc::iovec {
        iov_base: &regs as *const _ as *mut libc::c_void,
        iov_len: std::mem::size_of_val(&regs),
    };
    let ret = unsafe {
        libc::ptrace(
            libc::PTRACE_SETREGSET,
            pid.as_raw(),
            libc::NT_PRSTATUS as *const libc::c_void,
            &iov as *const _ as *const libc::c_void,
        )
    };
    if ret == -1 {
        let ret2 = unsafe {
            libc::ptrace(
                libc::PTRACE_SETREGS,
                pid.as_raw(),
                std::ptr::null::<libc::c_void>(),
                &regs as *const _ as *const libc::c_void,
            )
        };
        if ret2 == -1 {
            return Err(anyhow!("set regs failed: {}", Errno::last()));
        }
    }
    Ok(())
}
