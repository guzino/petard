// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Decoding of x86_64 system call arguments and results for syscall catchpoints
//! (`catch_syscall`, #480): file descriptors with the path they name, path strings,
//! socket addresses and flag words by name. Buffers a call reads or writes (`read`,
//! `write`, `send*`, `recv*`) are never read: only their address and length are shown.

use serde_json::{json, Map, Value};

/// Longest string read for a path, a socket path or one `argv` element.
pub const MAX_STRING: usize = 256;

/// `argv` elements read for `execve`.
const MAX_ARGV: usize = 16;

/// What decoding reads from the stopped thread: its memory, and the path an fd names.
pub trait Probe {
    fn read(&mut self, addr: u64, len: usize) -> Option<Vec<u8>>;
    fn fd_path(&mut self, fd: i64) -> Option<String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arg {
    /// A file descriptor: its number, and `<name>_path` from `/proc/<tid>/fd/<n>`.
    Fd,
    /// A directory fd of an `*at` call: `AT_FDCWD`, or as `Fd`.
    DirFd,
    /// A NUL-terminated string, read up to `MAX_STRING` bytes.
    Path,
    /// A buffer the call reads or writes: its address only, never its bytes.
    Buf,
    /// A pointer or a value best read in hex.
    Hex,
    /// A 32-bit signed integer (`int`).
    Int,
    /// A 64-bit signed integer (`off_t`, `long`).
    Long,
    /// A size or count (`size_t`).
    Len,
    /// `open` flags with the access mode.
    OpenFlags,
    /// `O_CLOEXEC`, `O_NONBLOCK` and the like, with no access mode (`pipe2`, `dup3`).
    FdFlags,
    /// A file mode, in octal.
    Mode,
    Prot,
    MapFlags,
    CloneFlags,
    Signal,
    /// A `struct sockaddr *`; the index of its length argument.
    Sockaddr(usize),
    Whence,
    Argv,
    FutexOp,
    Domain,
    SockType,
}

use Arg::*;

/// The arguments of the calls decoded by name, in order. A call not listed shows its six
/// raw arguments only.
fn spec(name: &str) -> Option<&'static [(&'static str, Arg)]> {
    Some(match name {
        "read" | "write" => &[("fd", Fd), ("buf", Buf), ("count", Len)],
        "pread64" | "pwrite64" => &[("fd", Fd), ("buf", Buf), ("count", Len), ("offset", Long)],
        "readv" | "writev" => &[("fd", Fd), ("iov", Hex), ("iovcnt", Int)],
        "open" => &[("pathname", Path), ("flags", OpenFlags), ("mode", Mode)],
        "openat" => &[
            ("dirfd", DirFd),
            ("pathname", Path),
            ("flags", OpenFlags),
            ("mode", Mode),
        ],
        "creat" => &[("pathname", Path), ("mode", Mode)],
        "close" | "fsync" | "fdatasync" => &[("fd", Fd)],
        "stat" | "lstat" => &[("pathname", Path), ("statbuf", Hex)],
        "fstat" => &[("fd", Fd), ("statbuf", Hex)],
        "newfstatat" => &[
            ("dirfd", DirFd),
            ("pathname", Path),
            ("statbuf", Hex),
            ("flags", Hex),
        ],
        "statx" => &[
            ("dirfd", DirFd),
            ("pathname", Path),
            ("flags", Hex),
            ("mask", Hex),
            ("statxbuf", Hex),
        ],
        "access" => &[("pathname", Path), ("mode", Int)],
        "faccessat" | "faccessat2" => &[
            ("dirfd", DirFd),
            ("pathname", Path),
            ("mode", Int),
            ("flags", Hex),
        ],
        "lseek" => &[("fd", Fd), ("offset", Long), ("whence", Whence)],
        "mmap" => &[
            ("addr", Hex),
            ("length", Len),
            ("prot", Prot),
            ("flags", MapFlags),
            ("fd", Fd),
            ("offset", Hex),
        ],
        "mprotect" => &[("addr", Hex), ("len", Len), ("prot", Prot)],
        "munmap" => &[("addr", Hex), ("len", Len)],
        "madvise" => &[("addr", Hex), ("len", Len), ("advice", Int)],
        "brk" => &[("addr", Hex)],
        "ioctl" => &[("fd", Fd), ("request", Hex), ("arg", Hex)],
        "fcntl" => &[("fd", Fd), ("cmd", Int), ("arg", Hex)],
        "pipe" => &[("pipefd", Hex)],
        "pipe2" => &[("pipefd", Hex), ("flags", FdFlags)],
        "dup" => &[("oldfd", Fd)],
        "dup2" => &[("oldfd", Fd), ("newfd", Int)],
        "dup3" => &[("oldfd", Fd), ("newfd", Int), ("flags", FdFlags)],
        "socket" => &[("domain", Domain), ("type", SockType), ("protocol", Int)],
        "socketpair" => &[
            ("domain", Domain),
            ("type", SockType),
            ("protocol", Int),
            ("sv", Hex),
        ],
        "connect" | "bind" => &[("sockfd", Fd), ("addr", Sockaddr(2)), ("addrlen", Int)],
        "accept" => &[("sockfd", Fd), ("addr", Hex), ("addrlen", Hex)],
        "accept4" => &[
            ("sockfd", Fd),
            ("addr", Hex),
            ("addrlen", Hex),
            ("flags", FdFlags),
        ],
        "listen" => &[("sockfd", Fd), ("backlog", Int)],
        "shutdown" => &[("sockfd", Fd), ("how", Int)],
        "sendto" => &[
            ("sockfd", Fd),
            ("buf", Buf),
            ("len", Len),
            ("flags", Hex),
            ("dest_addr", Sockaddr(5)),
            ("addrlen", Int),
        ],
        "recvfrom" => &[
            ("sockfd", Fd),
            ("buf", Buf),
            ("len", Len),
            ("flags", Hex),
            ("src_addr", Hex),
            ("addrlen", Hex),
        ],
        "sendmsg" | "recvmsg" => &[("sockfd", Fd), ("msg", Hex), ("flags", Hex)],
        "clone" => &[
            ("flags", CloneFlags),
            ("stack", Hex),
            ("parent_tid", Hex),
            ("child_tid", Hex),
            ("tls", Hex),
        ],
        "clone3" => &[("cl_args", Hex), ("size", Len)],
        "execve" => &[("pathname", Path), ("argv", Argv), ("envp", Hex)],
        "execveat" => &[
            ("dirfd", DirFd),
            ("pathname", Path),
            ("argv", Argv),
            ("envp", Hex),
            ("flags", Hex),
        ],
        "exit" | "exit_group" => &[("status", Int)],
        "kill" => &[("pid", Int), ("sig", Signal)],
        "tkill" => &[("tid", Int), ("sig", Signal)],
        "tgkill" => &[("tgid", Int), ("tid", Int), ("sig", Signal)],
        "wait4" => &[
            ("pid", Int),
            ("wstatus", Hex),
            ("options", Hex),
            ("rusage", Hex),
        ],
        "nanosleep" => &[("req", Hex), ("rem", Hex)],
        "clock_nanosleep" => &[("clockid", Int), ("flags", Int), ("req", Hex), ("rem", Hex)],
        "futex" => &[
            ("uaddr", Hex),
            ("futex_op", FutexOp),
            ("val", Int),
            ("timeout", Hex),
            ("uaddr2", Hex),
            ("val3", Int),
        ],
        "poll" => &[("fds", Hex), ("nfds", Len), ("timeout", Int)],
        "ppoll" => &[
            ("fds", Hex),
            ("nfds", Len),
            ("tmo_p", Hex),
            ("sigmask", Hex),
        ],
        "epoll_wait" => &[
            ("epfd", Fd),
            ("events", Hex),
            ("maxevents", Int),
            ("timeout", Int),
        ],
        "epoll_pwait" => &[
            ("epfd", Fd),
            ("events", Hex),
            ("maxevents", Int),
            ("timeout", Int),
            ("sigmask", Hex),
        ],
        "epoll_ctl" => &[("epfd", Fd), ("op", Int), ("fd", Fd), ("event", Hex)],
        "unlink" | "rmdir" | "chdir" => &[("pathname", Path)],
        "unlinkat" => &[("dirfd", DirFd), ("pathname", Path), ("flags", Hex)],
        "mkdir" | "chmod" => &[("pathname", Path), ("mode", Mode)],
        "mkdirat" | "fchmodat" => &[("dirfd", DirFd), ("pathname", Path), ("mode", Mode)],
        "fchmod" => &[("fd", Fd), ("mode", Mode)],
        "rename" | "symlink" | "link" => &[("oldpath", Path), ("newpath", Path)],
        "renameat" => &[
            ("olddirfd", DirFd),
            ("oldpath", Path),
            ("newdirfd", DirFd),
            ("newpath", Path),
        ],
        "renameat2" => &[
            ("olddirfd", DirFd),
            ("oldpath", Path),
            ("newdirfd", DirFd),
            ("newpath", Path),
            ("flags", Hex),
        ],
        "readlink" => &[("pathname", Path), ("buf", Buf), ("bufsiz", Len)],
        "readlinkat" => &[
            ("dirfd", DirFd),
            ("pathname", Path),
            ("buf", Buf),
            ("bufsiz", Len),
        ],
        "truncate" => &[("pathname", Path), ("length", Long)],
        "ftruncate" => &[("fd", Fd), ("length", Long)],
        "getdents64" => &[("fd", Fd), ("dirp", Buf), ("count", Len)],
        "rt_sigaction" => &[
            ("signum", Signal),
            ("act", Hex),
            ("oldact", Hex),
            ("sigsetsize", Len),
        ],
        "rt_sigprocmask" => &[
            ("how", Int),
            ("set", Hex),
            ("oldset", Hex),
            ("sigsetsize", Len),
        ],
        "memfd_create" => &[("name", Path), ("flags", Hex)],
        "eventfd2" => &[("initval", Int), ("flags", FdFlags)],
        "getrandom" => &[("buf", Buf), ("buflen", Len), ("flags", Hex)],
        "getpid" | "gettid" | "getppid" | "sched_yield" | "fork" | "vfork" => &[],
        _ => return None,
    })
}

/// Calls whose successful result is a new file descriptor: the exit stop names its path.
fn returns_fd(name: &str) -> bool {
    matches!(
        name,
        "open"
            | "openat"
            | "openat2"
            | "creat"
            | "socket"
            | "accept"
            | "accept4"
            | "dup"
            | "dup2"
            | "dup3"
            | "memfd_create"
            | "eventfd2"
            | "epoll_create1"
            | "timerfd_create"
            | "signalfd4"
            | "inotify_init1"
            | "pidfd_open"
    )
}

/// `decoded` of a call's entry: one key per argument of a known call (`<name>_path` for
/// an fd, `<name>_truncated` for a string cut at `MAX_STRING`). `None` for a call this
/// table does not know: its raw `args` say it all.
pub fn decode_args(name: &str, args: &[u64; 6], probe: &mut dyn Probe) -> Option<Value> {
    let spec = spec(name)?;
    let mut out = Map::new();
    for (i, (key, kind)) in spec.iter().enumerate() {
        let v = args[i];
        match *kind {
            Fd => fd_value(&mut out, key, v, probe),
            DirFd if v as i32 == libc::AT_FDCWD => {
                out.insert((*key).into(), json!("AT_FDCWD"));
            }
            DirFd => fd_value(&mut out, key, v, probe),
            Path => {
                match read_cstr(probe, v) {
                    Some((s, cut)) => {
                        out.insert((*key).into(), json!(s));
                        if cut {
                            out.insert(format!("{key}_truncated"), json!(true));
                        }
                    }
                    None if v == 0 => {
                        out.insert((*key).into(), Value::Null);
                    }
                    None => {
                        out.insert((*key).into(), json!(format!("0x{v:x} (unreadable)")));
                    }
                };
            }
            Buf | Hex => {
                out.insert((*key).into(), json!(format!("0x{v:x}")));
            }
            Int => {
                out.insert((*key).into(), json!(v as i32));
            }
            Long => {
                out.insert((*key).into(), json!(v as i64));
            }
            Len => {
                out.insert((*key).into(), json!(v));
            }
            OpenFlags => {
                out.insert((*key).into(), json!(open_flags(v, true)));
            }
            FdFlags => {
                out.insert((*key).into(), json!(open_flags(v, false)));
            }
            Mode => {
                out.insert((*key).into(), json!(format!("0o{:o}", v & 0o7777)));
            }
            Prot => {
                out.insert((*key).into(), json!(prot(v)));
            }
            MapFlags => {
                out.insert((*key).into(), json!(map_flags(v)));
            }
            CloneFlags => {
                out.insert((*key).into(), json!(clone_flags(v)));
            }
            Signal => {
                out.insert((*key).into(), json!(signal(v as i32)));
            }
            Sockaddr(len_at) => {
                let len = (args[len_at] as u32 as usize).min(128);
                let decoded = (v != 0 && len >= 2)
                    .then(|| probe.read(v, len))
                    .flatten()
                    .map(|b| sockaddr(&b));
                out.insert(
                    (*key).into(),
                    decoded.unwrap_or_else(|| json!(format!("0x{v:x}"))),
                );
            }
            Whence => {
                let w = match v as i32 {
                    0 => "SEEK_SET".to_string(),
                    1 => "SEEK_CUR".to_string(),
                    2 => "SEEK_END".to_string(),
                    3 => "SEEK_DATA".to_string(),
                    4 => "SEEK_HOLE".to_string(),
                    other => other.to_string(),
                };
                out.insert((*key).into(), json!(w));
            }
            Argv => {
                let (argv, cut) = read_argv(probe, v);
                out.insert((*key).into(), json!(argv));
                if cut {
                    out.insert(format!("{key}_truncated"), json!(true));
                }
            }
            FutexOp => {
                out.insert((*key).into(), json!(futex_op(v as i32)));
            }
            Domain => {
                out.insert((*key).into(), json!(family(v as u16)));
            }
            SockType => {
                out.insert((*key).into(), json!(sock_type(v as i32)));
            }
        }
    }
    Some(Value::Object(out))
}

/// What the exit stop of a successful call adds: the path of a new fd (`ret_fd_path`),
/// the two fds a `pipe`/`pipe2`/`socketpair` wrote (`fds`, `fds_paths`), a mapping's
/// address in hex.
pub fn decode_result(
    name: &str,
    args: &[u64; 6],
    ret: i64,
    probe: &mut dyn Probe,
) -> Map<String, Value> {
    let mut out = Map::new();
    if ret < 0 {
        return out;
    }
    if returns_fd(name) {
        if let Some(p) = probe.fd_path(ret) {
            out.insert("ret_fd_path".into(), json!(p));
        }
    }
    let pair_at = match name {
        "pipe" | "pipe2" => Some(args[0]),
        "socketpair" => Some(args[3]),
        _ => None,
    };
    if let Some(bytes) = pair_at.and_then(|at| probe.read(at, 8)) {
        let a = i32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let b = i32::from_ne_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        out.insert("fds".into(), json!([a, b]));
        let paths: Vec<Value> = [a, b]
            .iter()
            .map(|fd| probe.fd_path(*fd as i64).map_or(Value::Null, Value::from))
            .collect();
        out.insert("fds_paths".into(), Value::Array(paths));
    }
    if matches!(name, "mmap" | "mremap" | "brk") {
        out.insert("ret_hex".into(), json!(format!("0x{ret:x}")));
    }
    out
}

fn fd_value(out: &mut Map<String, Value>, key: &str, v: u64, probe: &mut dyn Probe) {
    let fd = v as i32;
    out.insert(key.into(), json!(fd));
    if fd >= 0 {
        if let Some(p) = probe.fd_path(fd as i64) {
            out.insert(format!("{key}_path"), json!(p));
        }
    }
}

/// A NUL-terminated string at `addr`, read up to `MAX_STRING` bytes (a page at a time,
/// so a string that ends just before an unmapped page still reads): the text and
/// whether it was cut. `None` when nothing at `addr` is readable.
pub fn read_cstr(probe: &mut dyn Probe, addr: u64) -> Option<(String, bool)> {
    if addr == 0 {
        return None;
    }
    let mut bytes = Vec::new();
    let mut at = addr;
    while bytes.len() < MAX_STRING {
        let to_page = 4096 - (at % 4096) as usize;
        let want = to_page.min(MAX_STRING - bytes.len());
        let Some(chunk) = probe.read(at, want) else {
            if bytes.is_empty() {
                return None;
            }
            break;
        };
        if let Some(nul) = chunk.iter().position(|&b| b == 0) {
            bytes.extend_from_slice(&chunk[..nul]);
            return Some((String::from_utf8_lossy(&bytes).into_owned(), false));
        }
        bytes.extend_from_slice(&chunk);
        at = at.wrapping_add(want as u64);
    }
    Some((String::from_utf8_lossy(&bytes).into_owned(), true))
}

fn read_argv(probe: &mut dyn Probe, at: u64) -> (Vec<Value>, bool) {
    let mut argv = Vec::new();
    if at == 0 {
        return (argv, false);
    }
    for i in 0..=MAX_ARGV {
        let Some(word) = probe.read(at + 8 * i as u64, 8) else {
            return (argv, true);
        };
        let p = u64::from_ne_bytes(word[..8].try_into().unwrap_or_default());
        if p == 0 {
            return (argv, false);
        }
        if i == MAX_ARGV {
            return (argv, true);
        }
        argv.push(match read_cstr(probe, p) {
            Some((s, _)) => json!(s),
            None => Value::Null,
        });
    }
    (argv, false)
}

fn flags_text(v: u64, names: &[(u64, &str)], mut parts: Vec<String>) -> String {
    let mut rest = v;
    for (bit, name) in names {
        if rest & bit == *bit && *bit != 0 {
            parts.push((*name).to_string());
            rest &= !bit;
        }
    }
    if rest != 0 {
        parts.push(format!("0x{rest:x}"));
    }
    if parts.is_empty() {
        "0".into()
    } else {
        parts.join("|")
    }
}

const O_FLAGS: &[(u64, &str)] = &[
    (0o20200000, "O_TMPFILE"),
    (0o4010000, "O_SYNC"),
    (0o100, "O_CREAT"),
    (0o200, "O_EXCL"),
    (0o400, "O_NOCTTY"),
    (0o1000, "O_TRUNC"),
    (0o2000, "O_APPEND"),
    (0o4000, "O_NONBLOCK"),
    (0o10000, "O_DSYNC"),
    (0o20000, "O_ASYNC"),
    (0o40000, "O_DIRECT"),
    (0o100000, "O_LARGEFILE"),
    (0o200000, "O_DIRECTORY"),
    (0o400000, "O_NOFOLLOW"),
    (0o1000000, "O_NOATIME"),
    (0o2000000, "O_CLOEXEC"),
    (0o10000000, "O_PATH"),
];

/// `open` flags by name; `with_mode`: the access mode first (`O_RDONLY` is 0).
pub fn open_flags(v: u64, with_mode: bool) -> String {
    let v = v & 0xffff_ffff;
    if !with_mode {
        return flags_text(v, O_FLAGS, Vec::new());
    }
    let mode = match v & 3 {
        0 => "O_RDONLY",
        1 => "O_WRONLY",
        2 => "O_RDWR",
        _ => "O_ACCMODE",
    };
    flags_text(v & !3, O_FLAGS, vec![mode.to_string()])
}

pub fn prot(v: u64) -> String {
    if v == 0 {
        return "PROT_NONE".into();
    }
    flags_text(
        v,
        &[
            (1, "PROT_READ"),
            (2, "PROT_WRITE"),
            (4, "PROT_EXEC"),
            (0x0100_0000, "PROT_GROWSDOWN"),
            (0x0200_0000, "PROT_GROWSUP"),
        ],
        Vec::new(),
    )
}

pub fn map_flags(v: u64) -> String {
    let kind = match v & 3 {
        1 => "MAP_SHARED",
        2 => "MAP_PRIVATE",
        3 => "MAP_SHARED_VALIDATE",
        _ => "",
    };
    let parts = if kind.is_empty() {
        Vec::new()
    } else {
        vec![kind.to_string()]
    };
    flags_text(
        v & !3,
        &[
            (0x10, "MAP_FIXED"),
            (0x20, "MAP_ANONYMOUS"),
            (0x40, "MAP_32BIT"),
            (0x100, "MAP_GROWSDOWN"),
            (0x800, "MAP_DENYWRITE"),
            (0x1000, "MAP_EXECUTABLE"),
            (0x2000, "MAP_LOCKED"),
            (0x4000, "MAP_NORESERVE"),
            (0x8000, "MAP_POPULATE"),
            (0x10000, "MAP_NONBLOCK"),
            (0x20000, "MAP_STACK"),
            (0x40000, "MAP_HUGETLB"),
            (0x80000, "MAP_SYNC"),
            (0x100000, "MAP_FIXED_NOREPLACE"),
        ],
        parts,
    )
}

pub fn clone_flags(v: u64) -> String {
    let exit_signal = (v & 0xff) as i32;
    let parts = if exit_signal != 0 {
        vec![signal(exit_signal)]
    } else {
        Vec::new()
    };
    flags_text(
        v & !0xff,
        &[
            (0x100, "CLONE_VM"),
            (0x200, "CLONE_FS"),
            (0x400, "CLONE_FILES"),
            (0x800, "CLONE_SIGHAND"),
            (0x1000, "CLONE_PIDFD"),
            (0x2000, "CLONE_PTRACE"),
            (0x4000, "CLONE_VFORK"),
            (0x8000, "CLONE_PARENT"),
            (0x10000, "CLONE_THREAD"),
            (0x20000, "CLONE_NEWNS"),
            (0x40000, "CLONE_SYSVSEM"),
            (0x80000, "CLONE_SETTLS"),
            (0x100000, "CLONE_PARENT_SETTID"),
            (0x200000, "CLONE_CHILD_CLEARTID"),
            (0x400000, "CLONE_DETACHED"),
            (0x800000, "CLONE_UNTRACED"),
            (0x1000000, "CLONE_CHILD_SETTID"),
            (0x2000000, "CLONE_NEWCGROUP"),
            (0x4000000, "CLONE_NEWUTS"),
            (0x8000000, "CLONE_NEWIPC"),
            (0x10000000, "CLONE_NEWUSER"),
            (0x20000000, "CLONE_NEWPID"),
            (0x40000000, "CLONE_NEWNET"),
            (0x80000000, "CLONE_IO"),
        ],
        parts,
    )
}

fn signal(n: i32) -> String {
    if n == 0 {
        return "0".into();
    }
    crate::siginfo::signal_name(n)
}

fn futex_op(v: i32) -> String {
    const OPS: [&str; 14] = [
        "FUTEX_WAIT",
        "FUTEX_WAKE",
        "FUTEX_FD",
        "FUTEX_REQUEUE",
        "FUTEX_CMP_REQUEUE",
        "FUTEX_WAKE_OP",
        "FUTEX_LOCK_PI",
        "FUTEX_UNLOCK_PI",
        "FUTEX_TRYLOCK_PI",
        "FUTEX_WAIT_BITSET",
        "FUTEX_WAKE_BITSET",
        "FUTEX_WAIT_REQUEUE_PI",
        "FUTEX_CMP_REQUEUE_PI",
        "FUTEX_LOCK_PI2",
    ];
    let cmd = (v & 0x7f) as usize;
    let mut s = OPS
        .get(cmd)
        .map_or_else(|| format!("op {cmd}"), |o| (*o).to_string());
    if v & 128 != 0 {
        s.push_str("_PRIVATE");
    }
    if v & 256 != 0 {
        s.push_str("|FUTEX_CLOCK_REALTIME");
    }
    s
}

fn family(f: u16) -> String {
    match f {
        0 => "AF_UNSPEC".into(),
        1 => "AF_UNIX".into(),
        2 => "AF_INET".into(),
        10 => "AF_INET6".into(),
        16 => "AF_NETLINK".into(),
        17 => "AF_PACKET".into(),
        other => format!("family {other}"),
    }
}

fn sock_type(v: i32) -> String {
    let kind = match v & 0xf {
        1 => "SOCK_STREAM".to_string(),
        2 => "SOCK_DGRAM".to_string(),
        3 => "SOCK_RAW".to_string(),
        5 => "SOCK_SEQPACKET".to_string(),
        other => format!("type {other}"),
    };
    flags_text(
        (v & !0xf) as u32 as u64,
        &[(0o4000, "SOCK_NONBLOCK"), (0o2000000, "SOCK_CLOEXEC")],
        vec![kind],
    )
}

/// `{family, addr}` of a socket address: `ip:port`, `[ip6]:port`, a Unix socket's path
/// (`@name` for an abstract one).
pub fn sockaddr(b: &[u8]) -> Value {
    if b.len() < 2 {
        return Value::Null;
    }
    let fam = u16::from_ne_bytes([b[0], b[1]]);
    let port = |b: &[u8]| u16::from_be_bytes([b[2], b[3]]);
    let addr = match fam {
        2 if b.len() >= 8 => Some(format!(
            "{}:{}",
            std::net::Ipv4Addr::new(b[4], b[5], b[6], b[7]),
            port(b)
        )),
        10 if b.len() >= 24 => {
            let mut a = [0u8; 16];
            a.copy_from_slice(&b[8..24]);
            Some(format!("[{}]:{}", std::net::Ipv6Addr::from(a), port(b)))
        }
        1 => {
            let path = &b[2..];
            Some(match path.first() {
                None => "(unnamed)".to_string(),
                Some(0) => {
                    let name = &path[1..];
                    format!("@{}", String::from_utf8_lossy(name).trim_end_matches('\0'))
                }
                Some(_) => {
                    let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
                    String::from_utf8_lossy(&path[..end]).into_owned()
                }
            })
        }
        _ => None,
    };
    let mut out = json!({ "family": family(fam) });
    if let Some(a) = addr {
        out["addr"] = json!(a);
    }
    out
}

/// Name of the error a call returned (`ret` = -errno), the kernel's restart codes
/// included: a tracer sees those at the exit stop of a call a signal interrupted.
pub fn errno_name(errno: i64) -> Option<String> {
    let name = match errno {
        512 => "ERESTARTSYS",
        513 => "ERESTARTNOINTR",
        514 => "ERESTARTNOHAND",
        515 => "ENOIOCTLCMD",
        516 => "ERESTART_RESTARTBLOCK",
        e if (1..512).contains(&e) => {
            let n = nix::errno::Errno::from_raw(e as i32);
            if n == nix::errno::Errno::UnknownErrno {
                return None;
            }
            return Some(format!("{n:?}"));
        }
        _ => return None,
    };
    Some(name.into())
}

/// A restart code: the call was interrupted by a signal and the kernel runs it again
/// (or, for `ERESTART_RESTARTBLOCK`, `restart_syscall`) unless the handler says not to.
pub fn is_restart_code(errno: i64) -> bool {
    (512..=516).contains(&errno) && errno != 515
}

/// The digest of a logged call for `hit_summary`: the call, its main operand (a path,
/// an fd's path, a socket address) and on exit its outcome, e.g. `openat
/// "/etc/hosts" -> ENOENT`. Never buffer contents.
pub fn digest(name: &str, decoded: Option<&Value>, outcome: Option<&str>) -> String {
    let mut s = name.to_string();
    if let Some(d) = decoded.and_then(Value::as_object) {
        let main = ["pathname", "oldpath", "name"]
            .iter()
            .find_map(|k| d.get(*k).and_then(Value::as_str).map(|p| format!("{p:?}")))
            .or_else(|| {
                ["addr", "dest_addr"]
                    .iter()
                    .find_map(|k| {
                        d.get(*k)
                            .and_then(|a| a.get("addr"))
                            .and_then(Value::as_str)
                    })
                    .map(str::to_string)
            })
            .or_else(|| {
                d.iter()
                    .find(|(k, _)| k.ends_with("_path"))
                    .and_then(|(_, v)| v.as_str())
                    .map(str::to_string)
            });
        if let Some(m) = main {
            s.push(' ');
            s.push_str(&truncate(&m, 120));
        }
    }
    if let Some(o) = outcome {
        s.push_str(" -> ");
        s.push_str(o);
    }
    s
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        mem: Vec<(u64, Vec<u8>)>,
    }

    impl Probe for Fake {
        fn read(&mut self, addr: u64, len: usize) -> Option<Vec<u8>> {
            for (base, bytes) in &self.mem {
                if addr >= *base && addr + len as u64 <= base + bytes.len() as u64 {
                    let off = (addr - base) as usize;
                    return Some(bytes[off..off + len].to_vec());
                }
            }
            None
        }
        fn fd_path(&mut self, fd: i64) -> Option<String> {
            (fd == 7).then(|| "pipe:[42]".to_string())
        }
    }

    #[test]
    fn flags_are_named_with_the_rest_in_hex() {
        assert_eq!(open_flags(0, true), "O_RDONLY");
        assert_eq!(
            open_flags(
                (libc::O_WRONLY | libc::O_CREAT | libc::O_CLOEXEC) as u64,
                true
            ),
            "O_WRONLY|O_CREAT|O_CLOEXEC"
        );
        assert_eq!(open_flags(libc::O_CLOEXEC as u64, false), "O_CLOEXEC");
        assert_eq!(open_flags(0, false), "0");
        assert_eq!(prot(5), "PROT_READ|PROT_EXEC");
        assert_eq!(prot(0), "PROT_NONE");
        assert_eq!(map_flags(0x22), "MAP_PRIVATE|MAP_ANONYMOUS");
        assert_eq!(
            clone_flags(0x3d0f00),
            "CLONE_VM|CLONE_FS|CLONE_FILES|CLONE_SIGHAND|CLONE_THREAD|CLONE_SYSVSEM|CLONE_SETTLS|CLONE_PARENT_SETTID|CLONE_CHILD_CLEARTID"
        );
        assert_eq!(clone_flags(0x11), "SIGCHLD");
        assert_eq!(futex_op(128), "FUTEX_WAIT_PRIVATE");
        assert_eq!(sock_type(1 | 0o2000000), "SOCK_STREAM|SOCK_CLOEXEC");
        assert_eq!(prot(0x1000_0000), "0x10000000");
    }

    #[test]
    fn errno_names_include_the_restart_codes() {
        assert_eq!(errno_name(32).as_deref(), Some("EPIPE"));
        assert_eq!(errno_name(2).as_deref(), Some("ENOENT"));
        assert_eq!(errno_name(512).as_deref(), Some("ERESTARTSYS"));
        assert_eq!(errno_name(516).as_deref(), Some("ERESTART_RESTARTBLOCK"));
        assert!(errno_name(4000).is_none());
        assert!(is_restart_code(512) && !is_restart_code(515) && !is_restart_code(4));
    }

    #[test]
    fn socket_addresses_decode() {
        let mut v4 = vec![2u8, 0, 0x1f, 0x90, 127, 0, 0, 1];
        v4.extend([0u8; 8]);
        assert_eq!(sockaddr(&v4)["addr"], "127.0.0.1:8080");
        let mut un = vec![1u8, 0];
        un.extend(b"/run/x.sock\0junk");
        assert_eq!(sockaddr(&un)["addr"], "/run/x.sock");
        let mut abs = vec![1u8, 0, 0];
        abs.extend(b"petard");
        assert_eq!(sockaddr(&abs)["addr"], "@petard");
        let mut v6 = vec![10u8, 0, 0, 80, 0, 0, 0, 0];
        v6.extend([0u8; 15]);
        v6.push(1);
        assert_eq!(sockaddr(&v6)["addr"], "[::1]:80");
    }

    #[test]
    fn arguments_decode_by_name_without_reading_buffers() {
        let mut path = b"/etc/hostname\0".to_vec();
        path.resize(64, 0xAA);
        let mut fake = Fake {
            // Up to its page's end: a string read stops at the page.
            mem: vec![(0x1fc0, path), (0x5000, b"SECRET".to_vec())],
        };
        let d = decode_args("write", &[7, 0x5000, 6, 0, 0, 0], &mut fake).unwrap();
        assert_eq!(d["fd"], 7);
        assert_eq!(d["fd_path"], "pipe:[42]");
        assert_eq!(d["buf"], "0x5000");
        assert_eq!(d["count"], 6);
        assert!(!d.to_string().contains("SECRET"), "{d}");
        let d = decode_args(
            "openat",
            &[(-100i64) as u64, 0x1fc0, libc::O_RDONLY as u64, 0, 0, 0],
            &mut fake,
        )
        .unwrap();
        assert_eq!(d["dirfd"], "AT_FDCWD");
        assert_eq!(d["pathname"], "/etc/hostname");
        assert_eq!(d["flags"], "O_RDONLY");
        assert!(decode_args("io_uring_enter", &[0; 6], &mut fake).is_none());
        assert_eq!(
            digest("openat", Some(&d), Some("ENOENT")),
            "openat \"/etc/hostname\" -> ENOENT"
        );
        let r = decode_result("openat", &[0; 6], 7, &mut fake);
        assert_eq!(r["ret_fd_path"], "pipe:[42]");
    }

    #[test]
    fn strings_stop_at_the_cap_and_at_unreadable_pages() {
        // 300 bytes with no NUL: cut at MAX_STRING.
        let mut fake = Fake {
            mem: vec![(0x2000, vec![b'a'; 300])],
        };
        let (s, cut) = read_cstr(&mut fake, 0x2000).unwrap();
        assert_eq!(s.len(), MAX_STRING);
        assert!(cut);
        // Ends at a page whose next page is unmapped: what was read is kept, cut.
        let mut fake = Fake {
            mem: vec![(0x2ff0, vec![b'b'; 16])],
        };
        let (s, cut) = read_cstr(&mut fake, 0x2ff0).unwrap();
        assert_eq!((s.len(), cut), (16, true));
        assert!(read_cstr(&mut fake, 0x9000).is_none());
    }
}
