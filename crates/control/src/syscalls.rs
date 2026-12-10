// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! x86_64 Linux syscall names (from `asm/unistd_64.h`), a small i386 table, and the
//! decoding of the syscall a stopped thread was blocked in.

/// `(nr, name)` sorted by number; 335..=423 are unused on x86_64.
const SYSCALL_NAMES: &[(u64, &str)] = &[
    (0, "read"),
    (1, "write"),
    (2, "open"),
    (3, "close"),
    (4, "stat"),
    (5, "fstat"),
    (6, "lstat"),
    (7, "poll"),
    (8, "lseek"),
    (9, "mmap"),
    (10, "mprotect"),
    (11, "munmap"),
    (12, "brk"),
    (13, "rt_sigaction"),
    (14, "rt_sigprocmask"),
    (15, "rt_sigreturn"),
    (16, "ioctl"),
    (17, "pread64"),
    (18, "pwrite64"),
    (19, "readv"),
    (20, "writev"),
    (21, "access"),
    (22, "pipe"),
    (23, "select"),
    (24, "sched_yield"),
    (25, "mremap"),
    (26, "msync"),
    (27, "mincore"),
    (28, "madvise"),
    (29, "shmget"),
    (30, "shmat"),
    (31, "shmctl"),
    (32, "dup"),
    (33, "dup2"),
    (34, "pause"),
    (35, "nanosleep"),
    (36, "getitimer"),
    (37, "alarm"),
    (38, "setitimer"),
    (39, "getpid"),
    (40, "sendfile"),
    (41, "socket"),
    (42, "connect"),
    (43, "accept"),
    (44, "sendto"),
    (45, "recvfrom"),
    (46, "sendmsg"),
    (47, "recvmsg"),
    (48, "shutdown"),
    (49, "bind"),
    (50, "listen"),
    (51, "getsockname"),
    (52, "getpeername"),
    (53, "socketpair"),
    (54, "setsockopt"),
    (55, "getsockopt"),
    (56, "clone"),
    (57, "fork"),
    (58, "vfork"),
    (59, "execve"),
    (60, "exit"),
    (61, "wait4"),
    (62, "kill"),
    (63, "uname"),
    (64, "semget"),
    (65, "semop"),
    (66, "semctl"),
    (67, "shmdt"),
    (68, "msgget"),
    (69, "msgsnd"),
    (70, "msgrcv"),
    (71, "msgctl"),
    (72, "fcntl"),
    (73, "flock"),
    (74, "fsync"),
    (75, "fdatasync"),
    (76, "truncate"),
    (77, "ftruncate"),
    (78, "getdents"),
    (79, "getcwd"),
    (80, "chdir"),
    (81, "fchdir"),
    (82, "rename"),
    (83, "mkdir"),
    (84, "rmdir"),
    (85, "creat"),
    (86, "link"),
    (87, "unlink"),
    (88, "symlink"),
    (89, "readlink"),
    (90, "chmod"),
    (91, "fchmod"),
    (92, "chown"),
    (93, "fchown"),
    (94, "lchown"),
    (95, "umask"),
    (96, "gettimeofday"),
    (97, "getrlimit"),
    (98, "getrusage"),
    (99, "sysinfo"),
    (100, "times"),
    (101, "ptrace"),
    (102, "getuid"),
    (103, "syslog"),
    (104, "getgid"),
    (105, "setuid"),
    (106, "setgid"),
    (107, "geteuid"),
    (108, "getegid"),
    (109, "setpgid"),
    (110, "getppid"),
    (111, "getpgrp"),
    (112, "setsid"),
    (113, "setreuid"),
    (114, "setregid"),
    (115, "getgroups"),
    (116, "setgroups"),
    (117, "setresuid"),
    (118, "getresuid"),
    (119, "setresgid"),
    (120, "getresgid"),
    (121, "getpgid"),
    (122, "setfsuid"),
    (123, "setfsgid"),
    (124, "getsid"),
    (125, "capget"),
    (126, "capset"),
    (127, "rt_sigpending"),
    (128, "rt_sigtimedwait"),
    (129, "rt_sigqueueinfo"),
    (130, "rt_sigsuspend"),
    (131, "sigaltstack"),
    (132, "utime"),
    (133, "mknod"),
    (134, "uselib"),
    (135, "personality"),
    (136, "ustat"),
    (137, "statfs"),
    (138, "fstatfs"),
    (139, "sysfs"),
    (140, "getpriority"),
    (141, "setpriority"),
    (142, "sched_setparam"),
    (143, "sched_getparam"),
    (144, "sched_setscheduler"),
    (145, "sched_getscheduler"),
    (146, "sched_get_priority_max"),
    (147, "sched_get_priority_min"),
    (148, "sched_rr_get_interval"),
    (149, "mlock"),
    (150, "munlock"),
    (151, "mlockall"),
    (152, "munlockall"),
    (153, "vhangup"),
    (154, "modify_ldt"),
    (155, "pivot_root"),
    (156, "_sysctl"),
    (157, "prctl"),
    (158, "arch_prctl"),
    (159, "adjtimex"),
    (160, "setrlimit"),
    (161, "chroot"),
    (162, "sync"),
    (163, "acct"),
    (164, "settimeofday"),
    (165, "mount"),
    (166, "umount2"),
    (167, "swapon"),
    (168, "swapoff"),
    (169, "reboot"),
    (170, "sethostname"),
    (171, "setdomainname"),
    (172, "iopl"),
    (173, "ioperm"),
    (174, "create_module"),
    (175, "init_module"),
    (176, "delete_module"),
    (177, "get_kernel_syms"),
    (178, "query_module"),
    (179, "quotactl"),
    (180, "nfsservctl"),
    (181, "getpmsg"),
    (182, "putpmsg"),
    (183, "afs_syscall"),
    (184, "tuxcall"),
    (185, "security"),
    (186, "gettid"),
    (187, "readahead"),
    (188, "setxattr"),
    (189, "lsetxattr"),
    (190, "fsetxattr"),
    (191, "getxattr"),
    (192, "lgetxattr"),
    (193, "fgetxattr"),
    (194, "listxattr"),
    (195, "llistxattr"),
    (196, "flistxattr"),
    (197, "removexattr"),
    (198, "lremovexattr"),
    (199, "fremovexattr"),
    (200, "tkill"),
    (201, "time"),
    (202, "futex"),
    (203, "sched_setaffinity"),
    (204, "sched_getaffinity"),
    (205, "set_thread_area"),
    (206, "io_setup"),
    (207, "io_destroy"),
    (208, "io_getevents"),
    (209, "io_submit"),
    (210, "io_cancel"),
    (211, "get_thread_area"),
    (212, "lookup_dcookie"),
    (213, "epoll_create"),
    (214, "epoll_ctl_old"),
    (215, "epoll_wait_old"),
    (216, "remap_file_pages"),
    (217, "getdents64"),
    (218, "set_tid_address"),
    (219, "restart_syscall"),
    (220, "semtimedop"),
    (221, "fadvise64"),
    (222, "timer_create"),
    (223, "timer_settime"),
    (224, "timer_gettime"),
    (225, "timer_getoverrun"),
    (226, "timer_delete"),
    (227, "clock_settime"),
    (228, "clock_gettime"),
    (229, "clock_getres"),
    (230, "clock_nanosleep"),
    (231, "exit_group"),
    (232, "epoll_wait"),
    (233, "epoll_ctl"),
    (234, "tgkill"),
    (235, "utimes"),
    (236, "vserver"),
    (237, "mbind"),
    (238, "set_mempolicy"),
    (239, "get_mempolicy"),
    (240, "mq_open"),
    (241, "mq_unlink"),
    (242, "mq_timedsend"),
    (243, "mq_timedreceive"),
    (244, "mq_notify"),
    (245, "mq_getsetattr"),
    (246, "kexec_load"),
    (247, "waitid"),
    (248, "add_key"),
    (249, "request_key"),
    (250, "keyctl"),
    (251, "ioprio_set"),
    (252, "ioprio_get"),
    (253, "inotify_init"),
    (254, "inotify_add_watch"),
    (255, "inotify_rm_watch"),
    (256, "migrate_pages"),
    (257, "openat"),
    (258, "mkdirat"),
    (259, "mknodat"),
    (260, "fchownat"),
    (261, "futimesat"),
    (262, "newfstatat"),
    (263, "unlinkat"),
    (264, "renameat"),
    (265, "linkat"),
    (266, "symlinkat"),
    (267, "readlinkat"),
    (268, "fchmodat"),
    (269, "faccessat"),
    (270, "pselect6"),
    (271, "ppoll"),
    (272, "unshare"),
    (273, "set_robust_list"),
    (274, "get_robust_list"),
    (275, "splice"),
    (276, "tee"),
    (277, "sync_file_range"),
    (278, "vmsplice"),
    (279, "move_pages"),
    (280, "utimensat"),
    (281, "epoll_pwait"),
    (282, "signalfd"),
    (283, "timerfd_create"),
    (284, "eventfd"),
    (285, "fallocate"),
    (286, "timerfd_settime"),
    (287, "timerfd_gettime"),
    (288, "accept4"),
    (289, "signalfd4"),
    (290, "eventfd2"),
    (291, "epoll_create1"),
    (292, "dup3"),
    (293, "pipe2"),
    (294, "inotify_init1"),
    (295, "preadv"),
    (296, "pwritev"),
    (297, "rt_tgsigqueueinfo"),
    (298, "perf_event_open"),
    (299, "recvmmsg"),
    (300, "fanotify_init"),
    (301, "fanotify_mark"),
    (302, "prlimit64"),
    (303, "name_to_handle_at"),
    (304, "open_by_handle_at"),
    (305, "clock_adjtime"),
    (306, "syncfs"),
    (307, "sendmmsg"),
    (308, "setns"),
    (309, "getcpu"),
    (310, "process_vm_readv"),
    (311, "process_vm_writev"),
    (312, "kcmp"),
    (313, "finit_module"),
    (314, "sched_setattr"),
    (315, "sched_getattr"),
    (316, "renameat2"),
    (317, "seccomp"),
    (318, "getrandom"),
    (319, "memfd_create"),
    (320, "kexec_file_load"),
    (321, "bpf"),
    (322, "execveat"),
    (323, "userfaultfd"),
    (324, "membarrier"),
    (325, "mlock2"),
    (326, "copy_file_range"),
    (327, "preadv2"),
    (328, "pwritev2"),
    (329, "pkey_mprotect"),
    (330, "pkey_alloc"),
    (331, "pkey_free"),
    (332, "statx"),
    (333, "io_pgetevents"),
    (334, "rseq"),
    (424, "pidfd_send_signal"),
    (425, "io_uring_setup"),
    (426, "io_uring_enter"),
    (427, "io_uring_register"),
    (428, "open_tree"),
    (429, "move_mount"),
    (430, "fsopen"),
    (431, "fsconfig"),
    (432, "fsmount"),
    (433, "fspick"),
    (434, "pidfd_open"),
    (435, "clone3"),
    (436, "close_range"),
    (437, "openat2"),
    (438, "pidfd_getfd"),
    (439, "faccessat2"),
    (440, "process_madvise"),
    (441, "epoll_pwait2"),
    (442, "mount_setattr"),
    (443, "quotactl_fd"),
    (444, "landlock_create_ruleset"),
    (445, "landlock_add_rule"),
    (446, "landlock_restrict_self"),
    (447, "memfd_secret"),
    (448, "process_mrelease"),
    (449, "futex_waitv"),
    (450, "set_mempolicy_home_node"),
    (451, "cachestat"),
    (452, "fchmodat2"),
    (453, "map_shadow_stack"),
    (454, "futex_wake"),
    (455, "futex_wait"),
    (456, "futex_requeue"),
    (457, "statmount"),
    (458, "listmount"),
    (459, "lsm_get_self_attr"),
    (460, "lsm_set_self_attr"),
    (461, "lsm_list_modules"),
    (462, "mseal"),
    (463, "setxattrat"),
    (464, "getxattrat"),
    (465, "listxattrat"),
    (466, "removexattrat"),
    (467, "open_tree_attr"),
    (468, "file_getattr"),
    (469, "file_setattr"),
];

/// i386 numbers (`int 0x80`, also from a 64-bit process) below 424 for the calls a
/// thread commonly blocks in. From 424 on, every architecture shares one numbering.
const I386_SYSCALL_NAMES: &[(u64, &str)] = &[
    (0, "restart_syscall"),
    (1, "exit"),
    (2, "fork"),
    (3, "read"),
    (4, "write"),
    (5, "open"),
    (6, "close"),
    (7, "waitpid"),
    (11, "execve"),
    (20, "getpid"),
    (29, "pause"),
    (37, "kill"),
    (42, "pipe"),
    (54, "ioctl"),
    (55, "fcntl"),
    (102, "socketcall"),
    (114, "wait4"),
    (117, "ipc"),
    (142, "_newselect"),
    (143, "flock"),
    (145, "readv"),
    (146, "writev"),
    (162, "nanosleep"),
    (168, "poll"),
    (177, "rt_sigtimedwait"),
    (179, "rt_sigsuspend"),
    (180, "pread64"),
    (181, "pwrite64"),
    (240, "futex"),
    (252, "exit_group"),
    (256, "epoll_wait"),
    (265, "clock_gettime"),
    (267, "clock_nanosleep"),
    (308, "pselect6"),
    (309, "ppoll"),
    (319, "epoll_pwait"),
    (337, "recvmmsg"),
    (345, "sendmmsg"),
    (359, "socket"),
    (360, "socketpair"),
    (361, "bind"),
    (362, "connect"),
    (363, "listen"),
    (364, "accept4"),
    (369, "sendto"),
    (370, "sendmsg"),
    (371, "recvfrom"),
    (372, "recvmsg"),
    (373, "shutdown"),
    (403, "clock_gettime64"),
    (407, "clock_nanosleep_time64"),
    (413, "pselect6_time64"),
    (414, "ppoll_time64"),
    (417, "recvmmsg_time64"),
    (420, "semtimedop_time64"),
    (421, "rt_sigtimedwait_time64"),
    (422, "futex_time64"),
];

pub fn syscall_name(nr: u64) -> Option<&'static str> {
    lookup(SYSCALL_NAMES, nr)
}

/// The x86_64 number of the syscall `name` (`write`, `openat`).
pub fn syscall_number(name: &str) -> Option<u64> {
    SYSCALL_NAMES
        .iter()
        .find(|(_, n)| *n == name)
        .map(|(nr, _)| *nr)
}

fn lookup(table: &[(u64, &'static str)], nr: u64) -> Option<&'static str> {
    table
        .binary_search_by_key(&nr, |(n, _)| *n)
        .ok()
        .map(|i| table[i].1)
}

/// The syscall ABI a thread entered the kernel with: `syscall` (x86_64) or `int 0x80`
/// (i386, which a 64-bit process can also use).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Abi {
    X86_64,
    I386,
}

impl Abi {
    pub fn as_str(self) -> &'static str {
        match self {
            Abi::X86_64 => "x86_64",
            Abi::I386 => "i386",
        }
    }

    /// `None` for an unknown number (i386: outside the small table of common calls).
    pub fn name(self, nr: u64) -> Option<&'static str> {
        match self {
            Abi::X86_64 => syscall_name(nr),
            Abi::I386 if nr >= 424 => syscall_name(nr),
            Abi::I386 => lookup(I386_SYSCALL_NAMES, nr),
        }
    }

    /// `restart_syscall`, which the kernel runs on resume in place of a call interrupted
    /// with `-ERESTART_RESTARTBLOCK` (nanosleep, clock_nanosleep, poll or futex with a
    /// timeout).
    pub fn restart_syscall_nr(self) -> u64 {
        match self {
            Abi::X86_64 => 219,
            Abi::I386 => 0,
        }
    }
}

/// The registers that describe a syscall (from PTRACE_GETREGS).
#[derive(Debug, Clone, Copy, Default)]
pub struct SysRegs {
    pub rax: u64,
    pub orig_rax: u64,
    /// `rdi rsi rdx r10 r8 r9`: the x86_64 arguments.
    pub args64: [u64; 6],
    /// `rbx rcx rdx rsi rdi rbp`: the i386 arguments, in their low 32 bits.
    pub args32: [u64; 6],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyscallCall {
    pub abi: Abi,
    pub nr: u64,
    pub args: [u64; 6],
}

impl SyscallCall {
    pub fn name(&self) -> Option<&'static str> {
        self.abi.name(self.nr)
    }
}

/// A syscall that a signal stop interrupted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interrupted {
    pub call: SyscallCall,
    /// The kernel restart code, or `None` for a call that returns `EINTR` to the program
    /// on resume (epoll_wait, semop, sigtimedwait, ...).
    pub restart: Option<&'static str>,
    /// The thread is in `restart_syscall`, the kernel's continuation of `call` after an
    /// earlier stop.
    pub restarted: bool,
}

const EINTR: i64 = -4;
const ERESTART_RESTARTBLOCK: i64 = -516;

/// Cheap test, before the ABI is known. `orig_rax` holds a syscall number only when
/// the kernel was entered by a syscall instruction: entry from user code by an
/// interrupt or exception (a breakpoint, a thread spinning in user space) sets it to -1.
/// `rax` is the kernel's return value, which the program has not seen yet.
pub fn may_be_interrupted(regs: &SysRegs) -> bool {
    (regs.orig_rax as i64) >= 0
        && matches!(
            regs.rax as i32 as i64,
            -512 | -513 | -514 | ERESTART_RESTARTBLOCK | EINTR
        )
}

/// The syscall a thread was blocked in when a signal stop (our SIGSTOP) interrupted it.
/// `at_syscall_stop`: the thread is at a syscall entry/exit stop, a boundary rather
/// than a sleep. `restart_block`: the call the thread was in when it was last resumed
/// with `-ERESTART_RESTARTBLOCK`, which `restart_syscall` continues.
pub fn interrupted_syscall(
    regs: &SysRegs,
    abi: Abi,
    at_syscall_stop: bool,
    restart_block: Option<&SyscallCall>,
) -> Option<Interrupted> {
    if at_syscall_stop || !may_be_interrupted(regs) {
        return None;
    }
    let (nr, ret, args) = match abi {
        Abi::X86_64 => (regs.orig_rax, regs.rax as i64, regs.args64),
        Abi::I386 => (
            regs.orig_rax & 0xffff_ffff,
            regs.rax as i32 as i64,
            regs.args32.map(|a| a & 0xffff_ffff),
        ),
    };
    let restart = match ret {
        -512 => Some("ERESTARTSYS"),
        -513 => Some("ERESTARTNOINTR"),
        -514 => Some("ERESTARTNOHAND"),
        ERESTART_RESTARTBLOCK => Some("ERESTART_RESTARTBLOCK"),
        EINTR => None,
        _ => return None,
    };
    let call = SyscallCall { abi, nr, args };
    if nr == abi.restart_syscall_nr() {
        let original = restart_block.filter(|c| c.abi == abi).cloned();
        return Some(Interrupted {
            call: original.unwrap_or(call),
            restart,
            restarted: true,
        });
    }
    Some(Interrupted {
        call,
        restart,
        restarted: false,
    })
}

/// What to remember on a thread that is about to be resumed: the call `restart_syscall`
/// will continue, when the stop interrupted it with `-ERESTART_RESTARTBLOCK`.
pub fn restart_block_after_resume(interrupted: Option<&Interrupted>) -> Option<SyscallCall> {
    interrupted
        .filter(|i| i.restart == Some("ERESTART_RESTARTBLOCK"))
        .map(|i| i.call.clone())
}

/// A blocking call `name` with `args` has a timeout (#722): it returns by itself when
/// that runs out, so a thread blocked in it waits for nothing outside the target alone.
/// A call the kernel continues as `restart_syscall` is judged by its own name and
/// arguments, as `interrupted_syscall` remembers them: a `poll` with no timeout continues
/// so too. Only a bare `restart_syscall` whose call is not known counts as timed (mostly
/// `nanosleep`, `clock_nanosleep` and futex waits continue so). A socket's
/// `SO_RCVTIMEO` and the like are not seen here.
pub fn wakes_by_itself(name: &str, args: &[u64; 6]) -> bool {
    const FUTEX_PRIVATE: u64 = 128;
    const FUTEX_CLOCK_REALTIME: u64 = 256;
    // FUTEX_WAIT, FUTEX_LOCK_PI, FUTEX_WAIT_BITSET, FUTEX_WAIT_REQUEUE_PI, FUTEX_LOCK_PI2.
    const FUTEX_TIMED_WAITS: [u64; 5] = [0, 6, 9, 11, 13];
    // A millisecond count (negative: none) or a pointer to a timeout (null: none).
    let millis = |i: usize| args[i] as i32 >= 0;
    let pointer = |i: usize| args[i] != 0;
    match name.strip_suffix("_time64").unwrap_or(name) {
        "nanosleep" | "clock_nanosleep" | "restart_syscall" => true,
        "poll" => millis(2),
        "epoll_wait" | "epoll_pwait" => millis(3),
        "ppoll" | "rt_sigtimedwait" => pointer(2),
        "epoll_pwait2" | "futex_waitv" | "semtimedop" => pointer(3),
        "select" | "_newselect" | "pselect6" | "io_getevents" | "io_pgetevents"
        | "mq_timedreceive" | "mq_timedsend" | "recvmmsg" | "futex_wait" => pointer(4),
        "futex" => {
            let cmd = args[1] & !(FUTEX_PRIVATE | FUTEX_CLOCK_REALTIME);
            FUTEX_TIMED_WAITS.contains(&cmd) && pointer(3)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_with_a_timeout_wake_by_themselves() {
        let none = [0u64; 6];
        let with = |i: usize, v: u64| {
            let mut a = [0u64; 6];
            a[i] = v;
            a
        };
        assert!(wakes_by_itself("nanosleep", &none));
        assert!(wakes_by_itself("clock_nanosleep_time64", &none));
        assert!(wakes_by_itself("restart_syscall", &none));
        assert!(!wakes_by_itself("read", &none));
        assert!(!wakes_by_itself("pause", &none));
        assert!(wakes_by_itself("poll", &none));
        assert!(!wakes_by_itself("poll", &with(2, u64::MAX)));
        assert!(!wakes_by_itself("epoll_wait", &with(3, u64::MAX)));
        assert!(wakes_by_itself("epoll_wait", &with(3, 2000)));
        assert!(!wakes_by_itself("ppoll", &none));
        assert!(wakes_by_itself("ppoll", &with(2, 0x7000)));
        assert!(wakes_by_itself("pselect6", &with(4, 0x7000)));
        assert!(!wakes_by_itself("select", &none));
        // FUTEX_WAIT_PRIVATE with and without a timeout; FUTEX_WAKE never blocks.
        let mut futex = with(3, 0x7000);
        futex[1] = 128;
        assert!(wakes_by_itself("futex", &futex));
        futex[3] = 0;
        assert!(!wakes_by_itself("futex", &futex));
        futex[1] = 1;
        futex[3] = 0x7000;
        assert!(!wakes_by_itself("futex", &futex));
        // FUTEX_WAIT_BITSET_PRIVATE|FUTEX_CLOCK_REALTIME, as pthread_cond_timedwait.
        futex[1] = 9 | 128 | 256;
        assert!(wakes_by_itself("futex", &futex));
    }

    #[test]
    fn syscall_names_are_sorted_and_name_blocking_calls() {
        assert!(SYSCALL_NAMES.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(syscall_name(0), Some("read"));
        assert_eq!(syscall_name(202), Some("futex"));
        assert_eq!(syscall_name(230), Some("clock_nanosleep"));
        assert_eq!(syscall_name(281), Some("epoll_pwait"));
        assert_eq!(syscall_name(462), Some("mseal"));
        assert_eq!(syscall_name(469), Some("file_setattr"));
        assert_eq!(syscall_name(400), None);
        assert!(I386_SYSCALL_NAMES.windows(2).all(|w| w[0].0 < w[1].0));
        assert!(I386_SYSCALL_NAMES.iter().all(|(n, _)| *n < 424));
        assert_eq!(Abi::I386.name(3), Some("read"));
        assert_eq!(Abi::I386.name(240), Some("futex"));
        assert_eq!(Abi::I386.name(441), Some("epoll_pwait2"));
        assert_eq!(Abi::I386.name(10), None);
    }

    fn regs(orig_rax: i64, rax: i64) -> SysRegs {
        SysRegs {
            rax: rax as u64,
            orig_rax: orig_rax as u64,
            args64: [1, 2, 3, 4, 5, 6],
            args32: [0xffff_ffff_0000_0007, 8, 9, 10, 11, 12],
        }
    }

    #[test]
    fn eintr_is_an_interrupted_call_without_restart() {
        let got = interrupted_syscall(&regs(232, -4), Abi::X86_64, false, None).unwrap();
        assert_eq!(got.call.name(), Some("epoll_wait"));
        assert_eq!(got.restart, None);
        assert!(!got.restarted);
        // User code (interrupt entry sets orig_rax = -1) that happens to hold -4 in rax.
        assert_eq!(
            interrupted_syscall(&regs(-1, -4), Abi::X86_64, false, None),
            None
        );
        // A syscall-exit stop returning EINTR is a boundary, not a sleep.
        assert_eq!(
            interrupted_syscall(&regs(232, -4), Abi::X86_64, true, None),
            None
        );
        // Any other return value is not an interrupted sleep.
        assert_eq!(
            interrupted_syscall(&regs(0, -11), Abi::X86_64, false, None),
            None
        );
        assert_eq!(
            interrupted_syscall(&regs(0, 5), Abi::X86_64, false, None),
            None
        );
        // Only eax counts for i386, the full rax for x86_64.
        assert_eq!(
            interrupted_syscall(&regs(0, 0x1_ffff_fffc), Abi::X86_64, false, None),
            None
        );
    }

    #[test]
    fn restart_syscall_reports_the_call_it_continues() {
        let first = interrupted_syscall(&regs(230, -516), Abi::X86_64, false, None).unwrap();
        assert_eq!(first.restart, Some("ERESTART_RESTARTBLOCK"));
        let remembered = restart_block_after_resume(Some(&first)).unwrap();
        let second =
            interrupted_syscall(&regs(219, -516), Abi::X86_64, false, Some(&remembered)).unwrap();
        assert_eq!(second.call.name(), Some("clock_nanosleep"));
        assert_eq!(second.call.args, [1, 2, 3, 4, 5, 6]);
        assert!(second.restarted);
        // Nothing remembered (attached mid-sleep): restart_syscall itself.
        let bare = interrupted_syscall(&regs(219, -516), Abi::X86_64, false, None).unwrap();
        assert_eq!(bare.call.name(), Some("restart_syscall"));
        assert!(bare.restarted);
        let read = interrupted_syscall(&regs(0, -512), Abi::X86_64, false, None).unwrap();
        assert_eq!(restart_block_after_resume(Some(&read)), None);
    }

    #[test]
    fn int80_uses_the_i386_numbers_and_registers() {
        // An i386 return value in eax, zero-extended in rax.
        let got = interrupted_syscall(&regs(3, 0xffff_fe00), Abi::I386, false, None).unwrap();
        assert_eq!(got.call.name(), Some("read"));
        assert_eq!(got.call.args, [7, 8, 9, 10, 11, 12]);
        assert_eq!(got.restart, Some("ERESTARTSYS"));
        // i386 nr 0 is restart_syscall, not read.
        let bare = interrupted_syscall(&regs(0, -516), Abi::I386, false, None).unwrap();
        assert!(bare.restarted);
        assert_eq!(bare.call.name(), Some("restart_syscall"));
    }
}
