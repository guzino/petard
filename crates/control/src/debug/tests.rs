// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

use super::*;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// #593: the Yama hint only when Yama's rule refuses the attach; every other EPERM
/// names its own cause.
#[test]
fn attach_eperm_names_its_cause() {
    let running = AttachFacts {
        state: Some('S'),
        yama_scope: Some(1),
        uids: Some((1000, 1000)),
        ..AttachFacts::default()
    };
    let why = |f: AttachFacts| explain_attach_eperm(42, &f);
    let yama = why(running.clone());
    assert!(yama.starts_with("ptrace attach 42: EPERM."), "{yama}");
    assert!(
        yama.contains("ptrace_scope=1") && yama.contains("launch"),
        "{yama}"
    );

    let cases = [
        (
            AttachFacts {
                state: Some('Z'),
                ..running.clone()
            },
            "has exited",
        ),
        (
            AttachFacts {
                state: Some('Z'),
                live_threads: 2,
                ..running.clone()
            },
            "leader has exited",
        ),
        (
            AttachFacts {
                state: None,
                ..running.clone()
            },
            "No such process",
        ),
        (
            AttachFacts {
                kernel_thread: true,
                ..running.clone()
            },
            "kernel thread",
        ),
        (
            AttachFacts {
                own_process: true,
                ..running.clone()
            },
            "petard-control itself",
        ),
        (
            AttachFacts {
                tracer: Some(7),
                ..running.clone()
            },
            "already traced by pid 7",
        ),
        (
            AttachFacts {
                descendant: true,
                ..running.clone()
            },
            "not dumpable",
        ),
        (
            AttachFacts {
                cap_sys_ptrace: true,
                ..running.clone()
            },
            "not dumpable",
        ),
        (
            AttachFacts {
                yama_scope: None,
                uids: Some((0, 1000)),
                ..running.clone()
            },
            "uid 0 and petard-control as uid 1000",
        ),
        (
            AttachFacts {
                yama_scope: Some(0),
                ..running.clone()
            },
            "Not refused by Yama (ptrace_scope=0)",
        ),
    ];
    for (facts, says) in cases {
        let err = why(facts.clone());
        assert!(err.contains(says), "{facts:?}: {err}");
        assert!(!err.contains("may only attach"), "{facts:?}: {err}");
    }

    let admin = why(AttachFacts {
        yama_scope: Some(2),
        descendant: true,
        ..running.clone()
    });
    assert!(
        admin.contains("ptrace_scope=2") && admin.contains("CAP_SYS_PTRACE"),
        "{admin}"
    );
    let off = why(AttachFacts {
        yama_scope: Some(3),
        cap_sys_ptrace: true,
        ..running.clone()
    });
    assert!(
        off.contains("ptrace_scope=3") && off.contains("disabled"),
        "{off}"
    );

    let me = std::process::id() as i32;
    let parent = parent_pid(me).expect("ppid");
    assert!(is_descendant_of(me, parent));
    assert!(!is_descendant_of(1, me));
}

#[test]
fn runtime_hints_come_from_symbols_maps_and_path_with_evidence() {
    let map = |perms: &str, path: &str| MapEntry {
        start: 0x1000,
        end: 0x2000,
        perms: perms.into(),
        path: path.into(),
    };
    let syms = |names: &'static str| move |n: &str| names.split_whitespace().any(|s| s == n);

    let (h, ev) = runtime_language_hints("/srv/app", &[], &syms(""), None);
    assert_eq!(h, ["native_or_unknown"]);
    assert_eq!(ev["native_or_unknown"], "no runtime marker matched");

    let (h, ev) =
        runtime_language_hints("/srv/app", &[], &syms("runtime.main runtime.goexit"), None);
    assert_eq!(h, ["go"]);
    assert_eq!(ev["go"], "symbols runtime.main and runtime.goexit");
    let (h, _) = runtime_language_hints("/srv/app", &[], &syms("runtime.main"), None);
    assert_eq!(h, ["native_or_unknown"], "both Go markers are required");
    let real_go = syms("runtime.main runtime.goexit.abi0");
    let (h, ev) = runtime_language_hints("/srv/app", &[], &real_go, None);
    assert_eq!(h, ["go"]);
    assert_eq!(ev["go"], "symbols runtime.main and runtime.goexit.abi0");
    let (h, ev) = runtime_language_hints("/srv/app", &[], &syms(""), Some(".go.buildinfo"));
    assert_eq!(h, ["go"], "a stripped Go binary keeps its sections");
    assert_eq!(ev["go"], "section .go.buildinfo");

    // LuaJIT exports the Lua C API too; it is reported as luajit only.
    let luajit_maps = [map("r-xp", "/usr/lib/libluajit-5.1.so.2"), map("r-xp", "")];
    let (h, ev) = runtime_language_hints(
        "/usr/bin/app",
        &luajit_maps,
        &syms("lua_newstate lj_vm_exit_handler"),
        None,
    );
    assert_eq!(h, ["luajit", "jit_or_anon_executable"]);
    assert_eq!(ev["luajit"], "symbol lj_vm_exit_handler");
    let (h, ev) = runtime_language_hints("/usr/bin/app", &luajit_maps[..1], &syms(""), None);
    assert_eq!(h, ["luajit"]);
    assert_eq!(ev["luajit"], "mapped /usr/lib/libluajit-5.1.so.2");

    let (h, ev) = runtime_language_hints("/opt/lua/lua", &[], &syms("lua_newstate"), None);
    assert_eq!(h, ["lua"]);
    assert_eq!(ev["lua"], "symbol lua_newstate");
    let (h, ev) = runtime_language_hints(
        "/usr/bin/python3",
        &[map("r-xp", "/usr/lib/liblua5.4.so.0")],
        &syms(""),
        None,
    );
    assert_eq!(h, ["python", "lua"]);
    assert_eq!(ev["python"], "binary path");
    assert_eq!(ev["lua"], "mapped /usr/lib/liblua5.4.so.0");
}

#[test]
fn go_buildinfo_version_reads_the_inline_string_header() {
    let header = |flags: u8, version: &[u8]| {
        let mut data = b"\xff Go buildinf:".to_vec();
        data.extend([8, flags]);
        data.resize(32, 0);
        data.push(version.len() as u8);
        data.extend(version);
        data.extend(b"\x00path\tx");
        data
    };
    assert_eq!(
        go_buildinfo_version(&header(2, b"go1.27.4")).as_deref(),
        Some("go1.27.4")
    );
    assert_eq!(
        go_buildinfo_version(&header(0, b"go1.27.4")),
        None,
        "pre-1.18 pointers"
    );
    assert_eq!(go_buildinfo_version(&header(2, b"")), None);
    assert_eq!(
        go_buildinfo_version(b"\xff Go buildinf:"),
        None,
        "truncated"
    );
    assert_eq!(go_buildinfo_version(&[0u8; 64]), None);
}

#[test]
fn condition_check_ignores_live_memory_but_rejects_bad_syntax() {
    // rdi = 0 at plant time: the load must not be attempted against the target.
    let regs = serde_json::json!({ "rdi": 0, "rax": 5, "rdx": 5 });
    compile_condition("*(u16)(rdi+16) != 128", &regs, &mut crate::eval::no_symbols).unwrap();
    compile_condition("rax == rdx", &regs, &mut crate::eval::no_symbols).unwrap();
    let bad = compile_condition("rdi = 2", &regs, &mut crate::eval::no_symbols).unwrap_err();
    assert!(bad.to_string().contains("condition `rdi = 2`"), "{bad}");
    let unknown = compile_condition("rzz == 1", &regs, &mut crate::eval::no_symbols).unwrap_err();
    assert!(
        unknown.to_string().contains("unknown register"),
        "{unknown}"
    );
}

/// Captures are stored (and so echoed and logged) with whitespace collapsed, and their
/// raw text is capped like any expression (#755).
#[test]
fn captures_are_normalized_and_their_raw_text_capped() {
    let padded = format!("*(u64)\t(rdi{}+ 8)", " ".repeat(40_000));
    let caps = check_captures(&[padded, "  rsi \n".into(), "\t".into()], true)
        .unwrap()
        .unwrap();
    assert_eq!(caps.as_ref(), ["*(u64) (rdi + 8)", "rsi"]);
    // Normalized first, so differently padded copies are one capture listed twice.
    let twice = check_captures(&["rdi  + 1".into(), "rdi +\t1".into()], true).unwrap_err();
    assert!(twice.to_string().contains("listed twice"), "{twice}");
    let huge = format!("rdi{}", " ".repeat(1 << 20));
    let err = format!("{:#}", check_captures(&[huge], true).unwrap_err());
    assert!(err.starts_with("capture: expression is"), "{err}");
    assert!(err.contains("over the 65536-byte limit"), "{err}");
    // Unicode whitespace at the edges is trimmed as main's `str::trim` did, so a
    // capture of only that is dropped as empty and the regs check accepts the rest.
    let regs = serde_json::json!({ "rdi": 7, "rsi": 0 });
    for ws in [
        "\u{a0}", "\u{2003}", "\u{b}", "\u{3000}", "\u{85}", "\u{2028}",
    ] {
        let caps = check_captures(&[format!("{ws}rdi{ws}"), ws.to_string()], true)
            .unwrap()
            .unwrap();
        assert_eq!(caps.as_ref(), ["rdi"], "{ws:?}");
        assert_eq!(check_captures(&[ws.to_string()], true).unwrap(), None);
        compile_condition(
            &format!("{ws}rsi == 0{ws}"),
            &regs,
            &mut crate::eval::no_symbols,
        )
        .unwrap();
    }
}

#[test]
fn sanitizer_defaults_merge_with_caller_and_inherited_options() {
    let env = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    let none = |_: &str| None;
    let (set, warn) = sanitizer_env_defaults(&env(&[]), none);
    assert_eq!(set["ASAN_OPTIONS"], "detect_leaks=0");
    assert_eq!(set["LSAN_OPTIONS"], "detect_leaks=0");
    assert!(warn.is_empty());

    let (set, _) = sanitizer_env_defaults(&env(&[("ASAN_OPTIONS", "abort_on_error=1")]), none);
    assert_eq!(set["ASAN_OPTIONS"], "abort_on_error=1:detect_leaks=0");

    // The caller's env wins over the inherited value; an explicit 0 is left alone.
    let inherited = |k: &str| (k == "ASAN_OPTIONS").then(|| "halt_on_error=0".to_string());
    let (set, _) = sanitizer_env_defaults(&env(&[]), inherited);
    assert_eq!(set["ASAN_OPTIONS"], "halt_on_error=0:detect_leaks=0");
    let (set, _) = sanitizer_env_defaults(
        &env(&[("ASAN_OPTIONS", "detect_leaks=0,verbosity=1")]),
        inherited,
    );
    assert!(!set.contains_key("ASAN_OPTIONS"), "{set:?}");

    // detect_leaks=1 is kept, warned about, and not undone through LSAN_OPTIONS.
    let (set, warn) = sanitizer_env_defaults(&env(&[("ASAN_OPTIONS", "detect_leaks=1")]), none);
    assert!(set.is_empty(), "{set:?}");
    assert_eq!(warn.len(), 1);
    assert!(
        warn[0].contains("LeakSanitizer fails under ptrace"),
        "{warn:?}"
    );
    let (_, warn) = sanitizer_env_defaults(&env(&[("LSAN_OPTIONS", "detect_leaks=true")]), none);
    assert!(warn[0].starts_with("LSAN_OPTIONS"), "{warn:?}");
}

#[test]
fn log_limit_hand_back_does_not_name_the_resumed_breakpoint() {
    assert_eq!(
        auto_resume_cap(MAX_AUTO_HITS - 1, Duration::from_secs(1)),
        None
    );
    assert_eq!(auto_resume_cap(MAX_AUTO_HITS, Duration::ZERO), Some("hits"));
    assert_eq!(auto_resume_cap(1, MAX_AUTO_TIME), Some("time"));
    let reason = StopReason {
        kind: "watchpoint".into(),
        signal: Some("SIGTRAP".into()),
        breakpoint_id: Some(2),
        watch: Some(serde_json::json!({ "old_hex": "00", "new_hex": "01" })),
        ..Default::default()
    };
    let (r, resumed) = hand_back_at_cap(reason);
    assert_eq!(r.kind, "log_limit");
    assert_eq!(r.breakpoint_id, None);
    assert!(r.watch.is_none(), "a capped watchpoint must not look fired");
    assert_eq!(resumed, Some(2));
}

/// `std::thread::sleep` panics when `clock_nanosleep` fails with anything but EINTR, and
/// the ptrace profile answers unknown syscalls with EPERM.
#[test]
fn ptrace_seccomp_profile_allows_std_sleep() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../seccomp/ptrace.json");
    let profile: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    let allowed: Vec<&str> = profile["syscalls"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|rule| rule["action"] == "SCMP_ACT_ALLOW")
        .flat_map(|rule| rule["names"].as_array().unwrap().iter())
        .filter_map(Value::as_str)
        .collect();
    // splice: GNU grep drains piped input with it when stdout is /dev/null, so
    // autoconf's `... | $EGREP pat >/dev/null` checks failed with EPERM.
    // setsid: a terminal command runs as its own session with the pty as its
    // controlling terminal; without it every terminal command failed to spawn.
    for syscall in [
        "nanosleep",
        "clock_nanosleep",
        "wait4",
        "kill",
        "splice",
        "setsid",
    ] {
        assert!(
            allowed.contains(&syscall),
            "{syscall} missing from ptrace.json"
        );
    }
}

/// Targets are ordinary programs: POSIX timers, sigwait, SysV/POSIX IPC, thread
/// pinning, memfd, inotify, signalfd and their own seccomp filters must not fail
/// with an EPERM the sandbox caused. Namespaces stay closed: `clone` is allowed
/// only without namespace flags (Docker's mask) and `clone3`, whose flags seccomp
/// cannot read, returns ENOSYS so glibc falls back to `clone`.
#[test]
fn ptrace_seccomp_profile_runs_ordinary_targets_and_blocks_namespaces() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../seccomp/ptrace.json");
    let profile: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    let rules = profile["syscalls"].as_array().unwrap();
    let unconditional: Vec<&str> = rules
        .iter()
        .filter(|r| r["action"] == "SCMP_ACT_ALLOW" && r.get("args").is_none())
        .flat_map(|r| r["names"].as_array().unwrap().iter())
        .filter_map(Value::as_str)
        .collect();
    for syscall in [
        "timer_create",
        "setitimer",
        "rt_sigtimedwait",
        "getrusage",
        "times",
        "msync",
        "shmget",
        "semget",
        "mq_open",
        "sched_setaffinity",
        "memfd_create",
        "membarrier",
        "seccomp",
        "pidfd_open",
        "signalfd4",
        "inotify_init1",
        "close_range",
        "shutdown",
        "readv",
        "preadv2",
        "fsetxattr",
        "mbind",
        "pkey_mprotect",
    ] {
        assert!(
            unconditional.contains(&syscall),
            "{syscall} missing from ptrace.json"
        );
    }
    for blocked in [
        "clone",
        "clone3",
        "unshare",
        "setns",
        "mount",
        "personality",
    ] {
        assert!(
            !unconditional.contains(&blocked),
            "{blocked} must not be allowed unconditionally"
        );
    }
    let rule = |name: &'static str| -> Vec<&Value> {
        rules
            .iter()
            .filter(|r| r["names"].as_array().unwrap().iter().any(|n| n == name))
            .collect()
    };
    let clone = rule("clone");
    assert_eq!(clone.len(), 1);
    assert_eq!(clone[0]["args"][0]["op"], "SCMP_CMP_MASKED_EQ");
    let ns_flags = libc::CLONE_NEWNS
        | libc::CLONE_NEWCGROUP
        | libc::CLONE_NEWUTS
        | libc::CLONE_NEWIPC
        | libc::CLONE_NEWUSER
        | libc::CLONE_NEWPID
        | libc::CLONE_NEWNET;
    assert_eq!(clone[0]["args"][0]["value"], ns_flags as u64);
    assert_eq!(clone[0]["args"][0]["valueTwo"], 0);
    let clone3 = rule("clone3");
    assert_eq!(clone3.len(), 1);
    assert_eq!(clone3[0]["action"], "SCMP_ACT_ERRNO");
    assert_eq!(clone3[0]["errnoRet"], libc::ENOSYS);
    // ASLR off for reproducible launches (`setarch -R`, gdb's disable-randomization).
    let personality: Vec<u64> = rule("personality")
        .iter()
        .map(|r| r["args"][0]["value"].as_u64().unwrap())
        .collect();
    assert!(personality.contains(&(libc::ADDR_NO_RANDOMIZE as u64)));
    assert!(personality.contains(&0xffff_ffff), "query form");
}

/// The legacy exec SIGTRAP is told apart from a program's own `kill(getpid(),
/// SIGTRAP)`, whose siginfo is the same (#588): only the exec trap sits on the new
/// image's first instruction.
#[test]
fn a_self_sent_sigtrap_is_not_taken_for_the_exec_trap() {
    let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
    // The tracer is the thread that forks: wait and inspect from that thread.
    std::thread::spawn(|| {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "kill -TRAP $$; exit 0"]);
        // SAFETY: only async-signal-safe ptrace(PTRACE_TRACEME) in the child.
        unsafe {
            cmd.pre_exec(|| ptrace::traceme().map_err(std::io::Error::other));
        }
        let mut child = cmd.spawn().expect("spawn sh");
        let pid = Pid::from_raw(child.id() as i32);
        // No options set: the exec reports the legacy SIGTRAP.
        let first = waitpid(pid, Some(WaitPidFlag::__WALL)).unwrap();
        assert_eq!(first, WaitStatus::Stopped(pid, Signal::SIGTRAP));
        let exec_trap = is_legacy_exec_trap(pid);
        signals::cont(pid, None).unwrap();
        let second = waitpid(pid, Some(WaitPidFlag::__WALL)).unwrap();
        let self_sent = matches!(second, WaitStatus::Stopped(_, Signal::SIGTRAP)).then(|| {
            let si = ptrace::getsiginfo(pid).map(SigInfo::from).unwrap();
            (
                si.code(),
                si.sender().map(|s| s.0),
                is_legacy_exec_trap(pid),
            )
        });
        let _ = child.kill();
        let _ = child.wait();
        assert!(exec_trap, "the exec SIGTRAP");
        // Same siginfo as the exec trap, but not one.
        assert_eq!(
            self_sent,
            Some((libc::SI_USER, Some(pid.as_raw()), false)),
            "{second:?}"
        );
    })
    .join()
    .unwrap();
}

/// The profile allows only exact personas, so a tracer thread with `PER_LINUX32`
/// (0x8) cannot add `ADDR_NO_RANDOMIZE`: the launch still runs and says why.
#[test]
fn refused_personality_is_reported_and_the_launch_goes_on() {
    let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
    let seccomp_filtered = fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .any(|l| l.split_whitespace().collect::<Vec<_>>() == ["Seccomp:", "2"]);
    // Persona is per thread: only this thread's children inherit it.
    let result = std::thread::spawn(|| {
        const PER_LINUX32: libc::c_ulong = 0x8;
        // SAFETY: changes this short-lived thread's own persona.
        assert_ne!(unsafe { libc::personality(PER_LINUX32) }, -1);
        let mut s = DebugSession::new();
        let out = s
            .launch(
                "/bin/true",
                &[],
                &HashMap::new(),
                None,
                false,
                StopAtExit::Process,
                SanitizerMode::Auto,
            )
            .expect("launch goes on");
        let _ = s.reset();
        out
    })
    .join()
    .unwrap();
    if seccomp_filtered {
        assert_eq!(result["aslr_disabled"], false, "{result}");
        assert_eq!(result["personality"], "0x8", "{result}");
        let err = result["aslr_error"].as_str().unwrap_or_default();
        assert!(
            err.contains("personality(0x40008) refused for inherited persona 0x8: EPERM"),
            "{result}"
        );
        assert_eq!(result["warnings"][0], err, "{result}");
    } else {
        assert_eq!(result["aslr_disabled"], true, "{result}");
        assert_eq!(result["personality"], "0x40008", "{result}");
    }
}

/// Owns a `DebugSession` on one thread: Linux only accepts ptrace requests
/// from the tracer thread, while interrupts may come from anywhere.
pub(crate) struct Owner {
    pub pid: i32,
    pub gate: Arc<InterruptGate>,
    cmd: mpsc::Sender<&'static str>,
    reply: mpsc::Receiver<Result<serde_json::Value>>,
}

impl Owner {
    pub(crate) fn busy_loop() -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<&'static str>();
        let (reply_tx, reply_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut s = DebugSession::new();
            let args = ["-c".to_string(), "while :; do :; done".to_string()];
            let pid = s
                .launch(
                    "/bin/sh",
                    &args,
                    &HashMap::new(),
                    None,
                    false,
                    StopAtExit::Process,
                    SanitizerMode::Auto,
                )
                .expect("launch")["pid"]
                .as_i64()
                .unwrap() as i32;
            ready_tx.send((pid, s.interrupt_gate())).unwrap();
            for cmd in cmd_rx {
                let out = match cmd {
                    "cont" => s.cont(None),
                    "step" => s.step_with(None),
                    "reset" => s.reset(),
                    _ => unreachable!(),
                };
                if reply_tx.send(out).is_err() {
                    break;
                }
            }
            let _ = s.reset();
        });
        let (pid, gate) = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("launched");
        Self {
            pid,
            gate,
            cmd: cmd_tx,
            reply: reply_rx,
        }
    }

    pub(crate) fn send(&self, cmd: &'static str) {
        self.cmd.send(cmd).unwrap();
    }

    pub(crate) fn wait(&self, within: Duration) -> serde_json::Value {
        self.reply
            .recv_timeout(within)
            .expect("owner replied in time")
            .expect("debug op ok")
    }

    pub(crate) fn still_busy(&self) -> bool {
        matches!(self.reply.try_recv(), Err(mpsc::TryRecvError::Empty))
    }
}

pub(crate) fn proc_state(pid: i32) -> Option<char> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?.1.trim_start().chars().next()
}

fn kind(v: &serde_json::Value) -> &str {
    v["stop_reason"]["kind"].as_str().unwrap_or("")
}

/// How long an interrupt may take in the normal test: generous, as the busy-looping
/// target and this test share 4 vCPUs with the whole parallel suite on CI (#885). The
/// SIGSTOP itself reaches the target in well under a millisecond; what the reply waits
/// for is the tracer's stop report (#892), which takes tens of milliseconds for the
/// first stop of a session (reading the target's modules) and stretches with the load.
/// A real hang still fails: an interrupt that never stops the target times out in
/// `Owner::wait`.
pub(crate) const INTERRUPT_BOUND: Duration = Duration::from_secs(3);

/// How long an interrupt may take on an idle machine (about 17 ms when measured):
/// `interrupt_latency_is_tight_on_an_idle_machine`, run on a 16-core Linux machine.
const INTERRUPT_BOUND_IDLE: Duration = Duration::from_millis(300);

#[test]
fn interrupt_stops_runaway_continue_and_resume_has_no_stray_stop() {
    interrupt_and_resume(INTERRUPT_BOUND);
}

/// The same with the tight latency bound (#885). Ignored: wall-clock latency is only
/// meaningful without other tests competing for the CPUs. On an idle Linux machine:
/// `cargo test -p petard-control -- --ignored --test-threads=1 interrupt_latency`.
#[test]
#[ignore = "latency check: run alone on an idle machine (#885)"]
fn interrupt_latency_is_tight_on_an_idle_machine() {
    for _ in 0..5 {
        interrupt_and_resume(INTERRUPT_BOUND_IDLE);
    }
}

/// Interrupt stops a runaway `continue` within `bound`, and the resume after it has no
/// stray stop; a second interrupt stops it again within `bound`.
fn interrupt_and_resume(bound: Duration) {
    // Room past `bound`, so a slow stop fails on the bound with its latency said.
    let wait = bound + Duration::from_secs(2);
    let o = Owner::busy_loop();
    o.send("cont");
    std::thread::sleep(Duration::from_millis(150));
    assert!(o.still_busy(), "busy loop must not stop on its own");
    assert_eq!(o.gate.running_pid(), Some(o.pid));

    let t0 = Instant::now();
    let out = o.gate.interrupt().unwrap();
    assert_eq!(
        out,
        Interrupted {
            pid: Some(o.pid),
            was_running: true
        }
    );
    let stopped = o.wait(wait);
    let latency = t0.elapsed();
    eprintln!("interrupt latency: {latency:?}");
    assert!(
        latency < bound,
        "interrupt took {latency:?}, over {bound:?}"
    );
    assert_eq!(kind(&stopped), "interrupted");
    assert_eq!(stopped["stop_reason"]["signal"], "SIGSTOP");
    assert_eq!(o.gate.running_pid(), None);
    assert_eq!(proc_state(o.pid), Some('t'), "tracee held in ptrace stop");
    assert_eq!(
        o.gate.interrupt().unwrap(),
        Interrupted {
            pid: None,
            was_running: false
        },
        "nothing to interrupt while stopped"
    );

    o.send("cont");
    std::thread::sleep(Duration::from_millis(300));
    assert!(o.still_busy(), "resume must not stop on a stray SIGSTOP");
    assert_eq!(proc_state(o.pid), Some('R'));
    let t1 = Instant::now();
    assert!(o.gate.interrupt().unwrap().was_running);
    assert_eq!(kind(&o.wait(wait)), "interrupted");
    let latency = t1.elapsed();
    assert!(
        latency < bound,
        "second interrupt took {latency:?}, over {bound:?}"
    );

    o.send("reset");
    let reset = o.wait(Duration::from_secs(3));
    assert_eq!(reset["killed"], serde_json::json!([o.pid]));
    assert!(
        !Path::new(&format!("/proc/{}", o.pid)).exists(),
        "reset must kill and reap (no zombie)"
    );
}

#[test]
fn stale_sigstop_from_raced_interrupt_is_swallowed_on_resume() {
    let o = Owner::busy_loop();
    // Replay the race: the interrupt lands just after the target stopped on
    // its own, so its SIGSTOP is still queued when `cont` returns.
    o.gate.enter(o.pid);
    assert!(o.gate.interrupt().unwrap().was_running);
    o.gate.leave(o.pid);

    o.send("cont");
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        o.still_busy(),
        "the stale SIGSTOP must be swallowed, not reported"
    );
    assert_eq!(proc_state(o.pid), Some('R'));
    assert!(o.gate.interrupt().unwrap().was_running);
    assert_eq!(kind(&o.wait(Duration::from_secs(2))), "interrupted");

    // A stale stop must not be mistaken for a single-step result either.
    o.gate.enter(o.pid);
    assert!(o.gate.interrupt().unwrap().was_running);
    o.gate.leave(o.pid);
    o.send("step");
    let stepped = o.wait(Duration::from_secs(2));
    assert_eq!(stepped["stop_reason"]["signal"], "SIGTRAP");
    // The step's own trap: a step (#636), not a signal.
    assert_eq!(kind(&stepped), "step");

    o.send("reset");
    o.wait(Duration::from_secs(3));
}

#[test]
fn dr7_encodes_watch_condition_and_length_per_slot() {
    assert_eq!(dr7_rw_len(None).unwrap(), 0);
    // Write = 01, len 4 = 11: nibble 0b1101 at bit 16 + 4 * slot.
    let w4 = dr7_rw_len(Some((WatchRw::Write, 4))).unwrap();
    assert_eq!(w4, 0b1101);
    assert_eq!(dr7_with_slot(0, 1, w4), (1 << 2) | (0b1101 << 20));
    // Read/write = 11, len 8 = 10.
    assert_eq!(dr7_rw_len(Some((WatchRw::ReadWrite, 8))).unwrap(), 0b1011);
    // Re-programming a slot replaces its nibble and keeps other slots.
    let both = dr7_with_slot(dr7_with_slot(0, 0, 0b1111), 1, 0);
    assert_eq!(dr7_with_slot(both, 0, 0b0001), 0b0101 | (0b0001 << 16));
    assert!(dr7_rw_len(Some((WatchRw::Write, 3))).is_err());
}

/// An unflagged execute breakpoint hit is taken only when the thread's DR7 arms one of
/// the site's slots (#646): a slot masked for a step-off, or never installed in this
/// thread, would not fault on resume.
#[test]
fn unflagged_hw_exec_hit_needs_the_slot_armed_in_dr7() {
    // Slots 1 and 3 hold execute breakpoints on the site: enable bits L/G 1 and 3.
    let site = (0b11 << 2) | (0b11 << 6);
    let slot1 = dr7_with_slot(0, 1, 0);
    let slot3 = dr7_with_slot(0, 3, 0);
    let watch0 = dr7_with_slot(0, 0, dr7_rw_len(Some((WatchRw::Write, 8))).unwrap());
    assert!(hw_exec_armed(slot1, site));
    assert!(hw_exec_armed(slot3 | watch0, site));
    // Only another slot armed (the watch), slot 1 masked for a step-off, or nothing.
    assert!(!hw_exec_armed(watch0, site));
    assert!(!hw_exec_armed(slot1 & !(0b11 << 2), site));
    assert!(!hw_exec_armed(0, site));
    // No execute breakpoint on the site at all.
    assert!(!hw_exec_armed(slot1 | slot3, 0));
}

/// A register write that moves rip drops a stale RF (#646), unless the write sets or
/// clears RF itself; one that keeps rip keeps whatever EFLAGS it writes.
#[test]
fn moving_rip_clears_a_stale_rf() {
    let rf = EFLAGS_RF;
    let base = 0x246;
    let at = |rip: u64, eflags: u64| serde_json::json!({ "rip": rip, "eflags": eflags });
    // RF set for the instruction at 0x1000: kept there, dropped at 0x2000.
    assert_eq!(
        moved_rip_eflags(&at(0x1000, base | rf), 0x1000, base | rf),
        base | rf
    );
    assert_eq!(
        moved_rip_eflags(&at(0x1000, base | rf), 0x2000, base | rf),
        base
    );
    // The write sets RF on purpose at the new rip, or puts back an earlier RF.
    assert_eq!(
        moved_rip_eflags(&at(0x1000, base), 0x2000, base | rf),
        base | rf
    );
    // Without RF nothing changes; other flags are kept either way.
    assert_eq!(moved_rip_eflags(&at(0x1000, base), 0x2000, base), base);
    assert_eq!(
        moved_rip_eflags(&at(0x1000, base | rf), 0x2000, 0x202 | rf),
        0x202
    );
}

/// #681: `set_regs` values are integers (negative ones as two's complement) or
/// `"0x..."` strings of at most 64 bits; anything else is an error naming the register.
#[test]
fn reg_value_takes_integers_and_hex_and_names_the_register_otherwise() {
    use serde_json::json;
    let ok = |v: Value| reg_value("rax", &v).unwrap_or_else(|e| panic!("{v}: {e:#}"));
    assert_eq!(ok(json!(0)), 0);
    assert_eq!(ok(json!(u64::MAX)), u64::MAX);
    assert_eq!(ok(json!(-1)), u64::MAX);
    assert_eq!(ok(json!(i64::MIN)), 1 << 63);
    assert_eq!(ok(json!("0x206100000000")), 0x2061_0000_0000);
    assert_eq!(ok(json!("0XabCDef")), 0xab_cdef);
    assert_eq!(ok(json!("0xffffffffffffffff")), u64::MAX);
    assert_eq!(ok(json!("0x00000000000000000001")), 1);
    let bad = [
        json!("12"),
        json!("0x"),
        json!("0x+1"),
        json!("0x1_0"),
        json!(" 0x10"),
        json!("0xg"),
        json!("0x10000000000000000"),
        json!(1.5),
        json!(1.0),
        json!(1.8446744073709552e19),
        json!(true),
        Value::Null,
        json!([1]),
    ];
    for v in bad {
        let err = reg_value("rax", &v).expect_err(&v.to_string());
        assert!(format!("{err:#}").contains("register rax"), "{v}: {err:#}");
    }
}

#[test]
fn gate_bookkeeping_without_a_process() {
    let g = InterruptGate::default();
    assert_eq!(
        g.on_stop(7, true),
        StopDisposition::Normal,
        "external SIGSTOP"
    );
    {
        let mut inner = g.lock();
        inner.running = Some(7);
        inner.pending = 2;
    }
    assert_eq!(g.on_stop(7, true), StopDisposition::Interrupted);
    assert_eq!(
        g.lock().stale.get(&7),
        Some(&1),
        "double interrupt leaves one stale"
    );
    assert_eq!(g.on_stop(7, false), StopDisposition::Normal);
    assert_eq!(g.on_stop(7, true), StopDisposition::Stale);
    assert_eq!(g.on_stop(7, true), StopDisposition::Normal);
    g.lock().stale.insert(7, 3);
    g.forget(7);
    assert!(g.lock().stale.is_empty());
}

/// #707: a pass-through signal the program ignores (`SIG_IGN`, or no handler and ignored
/// by default) changes nothing when delivered; one with a handler, or a default action
/// other than ignoring, does.
#[test]
fn ignored_by_program_reads_sigign_and_sigcgt() {
    let status = |ign: u64, cgt: u64| {
        format!("SigBlk:\t0000000000000000\nSigIgn:\t{ign:016x}\nSigCgt:\t{cgt:016x}\n")
    };
    let bit = |s: Signal| s.mask_bit();
    // SIGCHLD and SIGWINCH with no handler: ignored by default.
    assert!(ignored_in(&status(0, 0), Signal::SIGCHLD));
    assert!(ignored_in(&status(0, 0), Signal::SIGWINCH));
    // A handler for it: delivered to the handler.
    assert!(!ignored_in(
        &status(0, bit(Signal::SIGCHLD)),
        Signal::SIGCHLD
    ));
    // SIGUSR1 with no handler terminates; with SIG_IGN it is ignored.
    assert!(!ignored_in(&status(0, 0), Signal::SIGUSR1));
    assert!(ignored_in(
        &status(bit(Signal::SIGUSR1), 0),
        Signal::SIGUSR1
    ));
    assert!(!ignored_in(
        &status(0, bit(Signal::SIGUSR1)),
        Signal::SIGUSR1
    ));
    // Unreadable status: never taken as ignored.
    assert!(!ignored_in("", Signal::SIGCHLD));
}
