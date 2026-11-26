// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Linux ptrace + /proc session for the target process.

use crate::ir::{BreakpointNode, IrGraph, MemoryNote, ProcessNode};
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
            ir: IrGraph::new(),
        }
    }

    pub fn launch(&mut self, binary: &str, args: &[String], env: &HashMap<String, String>) -> Result<serde_json::Value> {
        if self.pid.is_some() {
            bail!("a target is already attached; stop it first");
        }
        let bin_path = Path::new(binary);
        if !bin_path.exists() {
            bail!("binary not found: {binary}");
        }

        // Use Command::pre_exec (runs in the child after fork) so we never
        // call fork() directly from the multithreaded tokio runtime.
        let mut cmd = Command::new(binary);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        unsafe {
            cmd.pre_exec(|| {
                ptrace::traceme().map_err(|e| std::io::Error::other(e))?;
                Ok(())
            });
        }
        let child_proc = cmd.spawn().context("spawn target under ptrace")?;
        let child = Pid::from_raw(child_proc.id() as i32);
        // Keep the Child handle alive only long enough; we own via ptrace.
        std::mem::forget(child_proc);

        // First stop is SIGTRAP after traceme / exec.
        let _ = wait_for_stop(child)?;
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
        self.sync_ir_process("stopped");
        let maps = self.maps()?;
        Ok(serde_json::json!({
            "pid": child.as_raw(),
            "maps": maps,
        }))
    }

    pub fn attach(&mut self, pid: i32) -> Result<serde_json::Value> {
        if self.pid.is_some() {
            bail!("a target is already attached; stop it first");
        }
        let child = Pid::from_raw(pid);
        ptrace::attach(child).context("ptrace attach")?;
        let _ = wait_for_stop(child)?;
        ptrace::setoptions(
            child,
            ptrace::Options::PTRACE_O_EXITKILL | ptrace::Options::PTRACE_O_TRACESYSGOOD,
        )
        .ok();
        self.pid = Some(child);
        self.binary = Some(format!("/proc/{pid}/exe"));
        self.args.clear();
        self.sync_ir_process("stopped");
        Ok(serde_json::json!({ "ok": true, "pid": pid }))
    }

    pub fn stop(&mut self) -> Result<serde_json::Value> {
        let pid = self.require_pid()?;
        nix::sys::signal::kill(pid, Signal::SIGSTOP).context("SIGSTOP")?;
        let _ = wait_for_stop(pid)?;
        self.sync_ir_process("stopped");
        Ok(serde_json::json!({ "ok": true }))
    }

    pub fn cont(&mut self) -> Result<serde_json::Value> {
        let pid = self.require_pid()?;
        // Re-arm breakpoints (write 0xCC) before continue.
        self.apply_all_breakpoints()?;
        ptrace::cont(pid, None).context("PTRACE_CONT")?;
        let reason = self.wait_stop_reason()?;
        Ok(serde_json::json!({ "stop_reason": reason }))
    }

    pub fn step(&mut self) -> Result<serde_json::Value> {
        let pid = self.require_pid()?;
        ptrace::step(pid, None).context("PTRACE_SINGLESTEP")?;
        let reason = self.wait_stop_reason()?;
        Ok(serde_json::json!({ "stop_reason": reason }))
    }

    /// Phase 0 naive step_over: single-step (no call-skip yet).
    pub fn step_over(&mut self) -> Result<serde_json::Value> {
        self.step()
    }

    pub fn read_memory(&mut self, addr: u64, len: usize) -> Result<serde_json::Value> {
        let pid = self.require_pid()?;
        if len == 0 || len > 1024 * 1024 {
            bail!("len must be 1..=1048576");
        }
        let mut buf = vec![0u8; len];
        read_proc_mem(pid, addr, &mut buf)?;
        self.ir.memory_notes.push(MemoryNote {
            addr,
            len,
            note: "read_memory".into(),
        });
        self.ir.touch();
        Ok(serde_json::json!({
            "addr": addr,
            "len": len,
            "data_hex": hex::encode(&buf),
        }))
    }

    pub fn write_memory(&mut self, addr: u64, data_hex: &str) -> Result<serde_json::Value> {
        let pid = self.require_pid()?;
        let data = hex::decode(data_hex).context("data must be hex")?;
        if data.is_empty() || data.len() > 1024 * 1024 {
            bail!("data length must be 1..=1048576");
        }
        write_proc_mem(pid, addr, &data)?;
        self.ir.memory_notes.push(MemoryNote {
            addr,
            len: data.len(),
            note: "write_memory".into(),
        });
        self.ir.touch();
        Ok(serde_json::json!({ "ok": true, "addr": addr, "len": data.len() }))
    }

    pub fn get_regs(&self) -> Result<serde_json::Value> {
        let pid = self.require_pid()?;
        let regs = get_user_regs(pid)?;
        Ok(serde_json::json!({ "regs": regs }))
    }

    pub fn set_regs(&self, regs: &serde_json::Value) -> Result<serde_json::Value> {
        let pid = self.require_pid()?;
        set_user_regs(pid, regs)?;
        Ok(serde_json::json!({ "ok": true }))
    }

    pub fn set_breakpoint(&mut self, addr: u64) -> Result<serde_json::Value> {
        let pid = self.require_pid()?;
        let mut original = [0u8; 1];
        read_proc_mem(pid, addr, &mut original)?;
        write_proc_mem(pid, addr, &[0xCCu8])?;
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
        let pid = self.require_pid()?;
        let bp = self
            .breakpoints
            .remove(&id)
            .ok_or_else(|| anyhow!("unknown breakpoint id {id}"))?;
        if bp.enabled {
            write_proc_mem(pid, bp.addr, &[bp.original])?;
        }
        self.sync_ir_breakpoints();
        Ok(serde_json::json!({ "ok": true }))
    }

    pub fn maps(&self) -> Result<Vec<MapEntry>> {
        let pid = self.require_pid()?;
        parse_maps(pid.as_raw())
    }

    pub fn snapshot_ir(&self) -> serde_json::Value {
        serde_json::to_value(&self.ir).unwrap_or_else(|_| serde_json::json!({}))
    }

    fn require_pid(&self) -> Result<Pid> {
        self.pid.ok_or_else(|| anyhow!("no target process; call launch or attach first"))
    }

    fn sync_ir_process(&mut self, state: &str) {
        if let Some(pid) = self.pid {
            self.ir.process = Some(ProcessNode {
                pid: pid.as_raw(),
                binary: self.binary.clone().unwrap_or_default(),
                args: self.args.clone(),
                state: state.to_string(),
            });
            self.ir.touch();
        }
    }

    fn sync_ir_breakpoints(&mut self) {
        self.ir.breakpoints = self
            .breakpoints
            .values()
            .map(|b| BreakpointNode {
                id: b.id,
                addr: b.addr,
                enabled: b.enabled,
                hit_count: b.hit_count,
            })
            .collect();
        self.ir.touch();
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

    fn wait_stop_reason(&mut self) -> Result<StopReason> {
        let pid = self.require_pid()?;
        let status = wait_for_stop(pid)?;
        match status {
            WaitStatus::Exited(_, code) => {
                self.pid = None;
                self.sync_ir_process("exited");
                Ok(StopReason {
                    kind: "exited".into(),
                    signal: None,
                    exit_code: Some(code),
                    breakpoint_id: None,
                })
            }
            WaitStatus::Signaled(_, sig, _) => {
                self.pid = None;
                self.sync_ir_process("signaled");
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
                    // Check if RIP-1 matches a soft breakpoint.
                    if let Ok(regs) = get_user_regs(pid) {
                        if let Some(rip) = regs.get("rip").and_then(|v| v.as_u64()) {
                            let hit_addr = rip.saturating_sub(1);
                            if let Some((id, bp)) = self
                                .breakpoints
                                .iter_mut()
                                .find(|(_, b)| b.addr == hit_addr)
                                .map(|(id, b)| (*id, b))
                            {
                                bp.hit_count += 1;
                                // Restore original byte and rewind RIP.
                                write_proc_mem(pid, bp.addr, &[bp.original])?;
                                let mut new_regs = regs.clone();
                                new_regs["rip"] = serde_json::json!(hit_addr);
                                set_user_regs(pid, &new_regs)?;
                                // Re-plant after next continue via apply_all_breakpoints.
                                // Keep enabled so continue re-arms.
                                write_proc_mem(pid, bp.addr, &[bp.original])?;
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
    // Prefer process_vm_readv; fall back to PEEKDATA.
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
    // Fallback word-wise.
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
        // POKEDATA via ptrace::write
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
        // Fallback GETREGS (x86_64).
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
    // Load current first so partial updates work.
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
