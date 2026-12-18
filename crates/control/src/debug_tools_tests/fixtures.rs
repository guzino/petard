// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! C, C++ and Go sources of the fixtures shared by several test modules.

pub(super) const FIXTURE: &str = r#"#include <stdio.h>
int counter;
__attribute__((noinline)) void leaf(int *p) {
    *p += 1;
}
__attribute__((noinline)) void middle(int *p) {
    leaf(p);
}
int main(void) {
    int x = 41; long L = 1, val = 2, slot = 3, loop = 4;
    middle(&x);
    counter = x;
    printf("counter=%d\n", counter);
    fprintf(stderr, "done\n");
    return 3;
}
struct pair {
    int a;
    long b;
    unsigned char c[3];
} g_pair = {1, 2, {3, 4, 5}};
typedef int my_pid;
enum mood { SAD = -2, OK = 0 };
struct quals {
    long long int ll;
    const int ci;
    volatile int vi;
    const double cd;
    my_pid pid;
    enum mood m;
    union { int u_i; float u_f; } u;
    _Atomic unsigned int au;
    volatile unsigned int vu;
    int *restrict rp;
    _Atomic long al[2];
    int *_Atomic api;
    _Atomic int *pai;
    _Atomic int *_Atomic apai;
    const int *const cpc;
    int *const restrict cpr;
    int *const arr[2];
    const int *volatile arr2[2];
    volatile int va[3];
} g_quals = {-6, -11, -12, 1.5, -7, SAD, {5}, 13, 14, 0, {15, 16}};
struct holder {
    signed char tc;
    struct pair hdr;
    struct pair *next;
    void (*fn)(int *);
    union { int as_int; float as_float; };
    double ratio;
} g_holder = {7, {8, 9, {1, 2, 3}}, &g_pair, leaf, {10}, 0.25};
"#;

/// Goroutines, timers and an `os/exec` child: the Go runtime paths the sandbox seccomp
/// profile has to allow under ptrace.
pub(super) const GO_FIXTURE_MAIN: &str = r#"package main

import (
	"fmt"
	"os"
	"os/exec"
	"sync"
	"time"
)

func main() {
	var wg sync.WaitGroup
	squares := make([]int, 4)
	for i := range squares {
		wg.Add(1)
		go func() {
			defer wg.Done()
			time.Sleep(time.Duration(i) * time.Millisecond)
			squares[i] = i * i
		}()
	}
	wg.Wait()
	<-time.After(5 * time.Millisecond)
	if err := exec.Command("/bin/true").Run(); err != nil {
		fmt.Fprintln(os.Stderr, "exec:", err)
		os.Exit(1)
	}
	fmt.Println("squares", squares)
}
"#;

/// `mov rax,[rsp-0x8]` (48 8b 44 24 f8): an int3 over its SIB byte makes it
/// `mov rax,[rsp+rcx*8-0x8]`, and rcx holds a value that makes that non-canonical.
pub(super) const WIDE_FIXTURE: &str = r#"__attribute__((noinline)) long wide(void) {
    long r;
    __asm__ volatile(
        "movabs $0x0100000000000000, %%rcx\n\t"
        "mov -8(%%rsp), %%rax\n\t"
        "mov %%rax, %0"
        : "=r"(r) : : "rax", "rcx");
    return r;
}
int g_after;
__attribute__((noinline)) void skewed(void) {
    __asm__ volatile("jmp 3f\n\t.byte 0x48, 0xb8\n\t3:");
    g_after = 1;
    g_after += 2;
}
int main(void) { skewed(); return (int)(wide() & 1); }
"#;

/// Two workers each add their id to `shared` once; `main` joins them and prints
/// `shared=3`. The add is atomic (#997): a plain `shared += id` is a load, an add and a
/// store, and two workers released by the same `continue` ran it at once and lost one
/// (`shared=2`). Keep it on line 5 (`types.rs` reads the watch site there).
pub(super) const THREADS_FIXTURE: &str = r#"#include <pthread.h>
#include <stdio.h>
int shared;
__attribute__((noinline)) void bump(int id) {
    __atomic_add_fetch(&shared, id, __ATOMIC_SEQ_CST);
}
void *worker(void *arg) {
    bump((int)(long)arg);
    return NULL;
}
int main(void) {
    pthread_t t[2];
    for (long i = 1; i <= 2; i++) pthread_create(&t[i - 1], NULL, worker, (void *)i);
    for (int i = 0; i < 2; i++) pthread_join(t[i], NULL);
    printf("shared=%d\n", shared);
    return 0;
}
"#;

/// Two workers spinning on a noinline `tick` until the debugger sets `go`; both reach
/// user space (`ready == 2`) before either calls `tick`.
pub(super) const SPIN_FIXTURE: &str = r#"#include <pthread.h>
#include <stdio.h>
volatile int go;
volatile int ready;
volatile long ticks;
__attribute__((noinline)) void tick(void) {
    ticks++;
}
void *spinner(void *arg) {
    (void)arg;
    __atomic_add_fetch(&ready, 1, __ATOMIC_SEQ_CST);
    while (ready < 2) {
    }
    while (!go) tick();
    return NULL;
}
int main(void) {
    pthread_t t[2];
    for (int i = 0; i < 2; i++) pthread_create(&t[i], NULL, spinner, NULL);
    for (int i = 0; i < 2; i++) pthread_join(t[i], NULL);
    printf("done\n");
    return 0;
}
"#;

/// An ABBA deadlock between two named workers, a thread blocked in `read` on an empty
/// pipe, one in `nanosleep`, one spinning in user space, two in calls that return
/// EINTR when interrupted (`epoll_wait`, `recv` with `SO_RCVTIMEO`; the sandbox
/// seccomp profile denies `semop` and `rt_sigtimedwait`) and one in an i386 `read`
/// (`int 0x80`). Once all are parked, main gives them time to enter their syscalls and
/// calls `all_parked`; after one more resume it calls `parked_again`.
pub(super) const BLOCKED_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <pthread.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>
#define THREADS 8
pthread_mutex_t lock_a = PTHREAD_MUTEX_INITIALIZER;
pthread_mutex_t lock_b = PTHREAD_MUTEX_INITIALIZER;
pthread_barrier_t both_hold;
volatile int parked;
volatile int spin = 1;
int pipefd[2];
__attribute__((noinline)) void all_parked(void) {
    __asm__ volatile("");
}
__attribute__((noinline)) void parked_again(void) {
    __asm__ volatile("");
}
static void park(const char *name) {
    pthread_setname_np(pthread_self(), name);
    __atomic_add_fetch(&parked, 1, __ATOMIC_SEQ_CST);
}
void *worker_ab(void *arg) {
    (void)arg;
    pthread_mutex_lock(&lock_a);
    pthread_barrier_wait(&both_hold);
    park("worker-ab");
    pthread_mutex_lock(&lock_b);
    return NULL;
}
void *worker_ba(void *arg) {
    (void)arg;
    pthread_mutex_lock(&lock_b);
    pthread_barrier_wait(&both_hold);
    park("worker-ba");
    pthread_mutex_lock(&lock_a);
    return NULL;
}
void *reader(void *arg) {
    (void)arg;
    char c;
    park("reader");
    if (read(pipefd[0], &c, 1) < 0) return NULL;
    return NULL;
}
void *sleeper(void *arg) {
    (void)arg;
    struct timespec ts = {1000, 0};
    park("sleeper");
    nanosleep(&ts, NULL);
    return NULL;
}
void *spinner(void *arg) {
    (void)arg;
    park("spinner");
    while (spin) {
    }
    return NULL;
}
void *poller(void *arg) {
    (void)arg;
    struct epoll_event ev = {.events = EPOLLIN};
    int ep = epoll_create1(0);
    epoll_ctl(ep, EPOLL_CTL_ADD, pipefd[0], &ev);
    park("poller");
    for (;;) epoll_wait(ep, &ev, 1, -1);
    return NULL;
}
void *receiver(void *arg) {
    (void)arg;
    int sv[2];
    char c;
    struct timeval tv = {1000, 0};
    socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
    setsockopt(sv[0], SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    park("receiver");
    for (;;) recv(sv[0], &c, 1, 0);
    return NULL;
}
void *reader32(void *arg) {
    (void)arg;
    park("reader32");
    for (;;) {
        long ret;
        /* i386 read(pipefd[0], NULL, 1): the pipe stays empty, so nothing is copied. */
        __asm__ volatile("int $0x80"
                         : "=a"(ret)
                         : "a"(3L), "b"((long)pipefd[0]), "c"(0L), "d"(1L)
                         : "memory");
    }
    return NULL;
}
int main(void) {
    pthread_t t[THREADS];
    void *(*fns[THREADS])(void *) = {worker_ab, worker_ba, reader, sleeper,
                                     spinner, poller, receiver, reader32};
    if (pipe(pipefd) != 0) return 1;
    pthread_barrier_init(&both_hold, NULL, 2);
    for (int i = 0; i < THREADS; i++) pthread_create(&t[i], NULL, fns[i], NULL);
    while (parked < THREADS) {
    }
    struct timespec settle = {0, 200000000};
    nanosleep(&settle, NULL);
    all_parked();
    nanosleep(&settle, NULL);
    parked_again();
    return 0;
}
"#;

/// A worker parks in `vfork` (a killable sleep) until its child reads one byte from
/// stdin; then it prints `back`, and `usr1` whenever its SIGUSR1 handler has run. The
/// leader ticks.
pub(super) const WORKER_VFORK_STDIN_FIXTURE: &str = r#"#include <pthread.h>
#include <signal.h>
#include <unistd.h>

static volatile sig_atomic_t got;
static void on_usr1(int sig) { (void)sig; got = 1; }

static void *worker(void *arg) {
    char c;
    (void)arg;
    if (vfork() == 0) {
        if (read(0, &c, 1) != 1) _exit(1);
        _exit(0);
    }
    if (write(1, "back\n", 5) != 5) return 0;
    for (;;) {
        if (got) {
            got = 0;
            if (write(1, "usr1\n", 5) != 5) return 0;
        }
        usleep(2000);
    }
}

int main(void) {
    pthread_t t;
    signal(SIGUSR1, on_usr1);
    pthread_create(&t, 0, worker, 0);
    for (;;)
        usleep(2000);
}
"#;

/// Three workers sleep; main prints `count N` whenever the SIGUSR1 handler count moves.
/// Any process may trace it (`PR_SET_PTRACER_ANY`), so a test can give a worker another
/// tracer.
pub(super) const MULTI_WORKER_FIXTURE: &str = r#"#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <sys/prctl.h>
#include <unistd.h>

static atomic_int count;
static void on_usr1(int sig) { (void)sig; atomic_fetch_add(&count, 1); }
static void *worker(void *arg) { (void)arg; for (;;) usleep(1000); }

int main(void) {
    pthread_t t;
    struct sigaction sa = {0};
    prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY, 0, 0, 0);
    sa.sa_handler = on_usr1;
    sigaction(SIGUSR1, &sa, 0);
    for (int i = 0; i < 3; i++)
        pthread_create(&t, 0, worker, 0);
    setvbuf(stdout, 0, _IOLBF, 0);
    printf("ready\n");
    int last = 0;
    for (;;) {
        int c = atomic_load(&count);
        if (c != last) {
            last = c;
            printf("count %d\n", c);
        }
        usleep(1000);
    }
}
"#;

/// 20 calls of `bump` under an ITIMER_REAL storm of `argv[2]` µs (`timer`), the faulting
/// `crash` caught by a SIGSEGV handler that `siglongjmp`s back (`fault`), or plain calls
/// of `bump`. Each handled signal has its own counter. The storm is armed again before
/// each call and ended by the handler after `STORM_ALARMS` alarms (#732, as #725 did for
/// `SIGNALS_636_FIXTURE`): while `alrm_left` is non-zero the timer runs, so a call
/// stopped at its breakpoint has a SIGALRM pending at its step-off. Unbounded, a period
/// shorter than the tracer's round trip for one pass-through SIGALRM (about 100 µs on
/// one CPU) starves the program: the kernel re-arms ITIMER_REAL when it dequeues the
/// signal, so the next one is pending again when the handler returns.
pub(super) const STEP_OFF_622_FIXTURE: &str = r#"#include <setjmp.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/time.h>
volatile unsigned long hits, c_usr1, c_urg, c_chld, c_segv, c_alrm, alrm_left;
static sigjmp_buf env;
static long storm_us;
#define STORM_ALARMS 8
static void timer_us(long us) {
    struct itimerval it = {{0, us}, {0, us}};
    setitimer(ITIMER_REAL, &it, NULL);
}
static void storm(void) {
    alrm_left = STORM_ALARMS;
    timer_us(storm_us);
}
static void on_sig(int sig) {
    switch (sig) {
    case SIGUSR1: c_usr1++; break;
    case SIGURG: c_urg++; break;
    case SIGCHLD: c_chld++; break;
    case SIGALRM:
        c_alrm++;
        if (alrm_left && !--alrm_left) timer_us(0);
        break;
    case SIGSEGV: c_segv++; siglongjmp(env, 1);
    }
}
__attribute__((noinline)) void bump(void) { hits += 1; }
void crash(void);
__asm__(".text\n.globl crash\n.type crash,@function\ncrash:\n movl $1, 0\n ret\n.size crash,.-crash\n");
int main(int argc, char **argv) {
    static const int sigs[] = {SIGUSR1, SIGURG, SIGCHLD, SIGALRM, SIGSEGV};
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_sig;
    sa.sa_flags = SA_RESTART;
    for (int i = 0; i < 5; i++) sigaction(sigs[i], &sa, NULL);
    const char *mode = argc > 1 ? argv[1] : "plain";
    if (!strcmp(mode, "timer")) {
        storm_us = argc > 2 ? atol(argv[2]) : 100;
        for (int i = 0; i < 20; i++) {
            storm();
            bump();
        }
        timer_us(0);
        return 0;
    }
    if (!strcmp(mode, "fault")) {
        if (!sigsetjmp(env, 1)) crash();
        bump();
        return 0;
    }
    for (int i = 0; i < 3; i++) bump();
    return 0;
}
"#;

/// Ends by `exit(3)` from `finish` (through a pointer, so the call is not the last
/// instruction of `finish` and its return address stays inside it), or as `argv[1]`
/// says: `abort`, `segv`, a raw `exit_group(5)`, `exit(300)`, `exit(3)` with two
/// parked workers (`threads`) or two workers blocked in `read` and `nanosleep`
/// (`mid_syscall`), a leader `pthread_exit` before a worker's `exit(9)`
/// (`leader_pthread_exit`, or `leader_gone_bump`: the worker calls `bump` first) or
/// the worker's own `pthread_exit` (`last_thread`), an
/// `execve` of `exit_group` from a worker (`exec_worker`), a forked child's `_exit(7)`
/// (`fork`), a vfork child that execs `sleep` (`vfork`, still running at the exit),
/// two workers ending together (`threads_exit_together`), the leader's `exit_group(5)`
/// through the ia32 `int 0x80` ABI (252) with a parked worker (`int80_exit_group`), or
/// `sleep` (1 s, then 3).
pub(super) const EXIT_FIXTURE: &str = r#"#include <pthread.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
int last_words;
volatile int parked;
int fds[2];
pthread_barrier_t together;
void *park(void *arg) {
    (void)arg;
    __atomic_add_fetch(&parked, 1, __ATOMIC_SEQ_CST);
    for (;;) pause();
    return NULL;
}
void *block_read(void *arg) {
    char c;
    (void)arg;
    __atomic_add_fetch(&parked, 1, __ATOMIC_SEQ_CST);
    read(fds[0], &c, 1);
    return NULL;
}
void *block_sleep(void *arg) {
    struct timespec ts = {60, 0};
    (void)arg;
    __atomic_add_fetch(&parked, 1, __ATOMIC_SEQ_CST);
    nanosleep(&ts, NULL);
    return NULL;
}
void *exit_later(void *arg) {
    (void)arg;
    usleep(100000);
    exit(9);
}
__attribute__((noinline)) void bump(void) { last_words += 1; }
void *bump_then_exit(void *arg) {
    (void)arg;
    usleep(100000);
    bump();
    exit(9);
}
void *bump_then_return(void *arg) {
    (void)arg;
    usleep(100000);
    bump();
    return NULL;
}
void *bump_then_exec(void *arg) {
    (void)arg;
    usleep(100000);
    bump();
    execl("/proc/thread-self/exe", "exits", "exit", (char *)NULL);
    return NULL;
}
void *end_quietly(void *arg) {
    (void)arg;
    usleep(100000);
    pthread_exit(NULL);
}
void *exec_self(void *arg) {
    (void)arg;
    usleep(50000);
    execl("/proc/self/exe", "exits", "exit_group", (char *)NULL);
    return NULL;
}
void *exit_together(void *arg) {
    (void)arg;
    pthread_barrier_wait(&together);
    pthread_exit(NULL);
}
void (*volatile quit)(int) = exit;
__attribute__((noinline)) void finish(int code) {
    last_words = 0x600d;
    quit(code);
    last_words = 0;
}
int main(int argc, char **argv) {
    const char *how = argc > 1 ? argv[1] : "exit";
    pthread_t t[2];
    if (!strcmp(how, "abort")) abort();
    if (!strcmp(how, "segv")) *(volatile int *)0 = 0;
    if (!strcmp(how, "exit_group")) syscall(SYS_exit_group, 5);
    if (!strcmp(how, "exit300")) finish(300);
    if (!strcmp(how, "sleep")) sleep(1);
    if (!strcmp(how, "threads")) {
        for (int i = 0; i < 2; i++) pthread_create(&t[i], NULL, park, NULL);
        while (parked < 2) {
        }
    }
    if (!strcmp(how, "mid_syscall")) {
        pipe(fds);
        pthread_create(&t[0], NULL, block_read, NULL);
        pthread_create(&t[1], NULL, block_sleep, NULL);
        while (parked < 2) {
        }
        usleep(50000);
    }
    if (!strcmp(how, "leader_pthread_exit")) {
        pthread_create(&t[0], NULL, exit_later, NULL);
        pthread_exit(NULL);
    }
    if (!strcmp(how, "leader_gone_bump")) {
        pthread_create(&t[0], NULL, bump_then_exit, NULL);
        pthread_exit(NULL);
    }
    if (!strcmp(how, "join_bump")) {
        pthread_create(&t[0], NULL, bump_then_return, NULL);
        pthread_join(t[0], NULL);
        usleep(1500000);
    }
    if (!strcmp(how, "leader_gone_bump_exec")) {
        pthread_create(&t[0], NULL, bump_then_exec, NULL);
        pthread_exit(NULL);
    }
    if (!strcmp(how, "last_thread")) {
        pthread_create(&t[0], NULL, end_quietly, NULL);
        pthread_exit(NULL);
    }
    if (!strcmp(how, "exec_worker")) {
        pthread_create(&t[0], NULL, exec_self, NULL);
        pthread_join(t[0], NULL);
    }
    if (!strcmp(how, "fork")) {
        int st = 0;
        pid_t c = fork();
        if (c == 0) _exit(7);
        waitpid(c, &st, 0);
        finish(WIFEXITED(st) && WEXITSTATUS(st) == 7 ? 3 : 1);
    }
    if (!strcmp(how, "vfork")) {
        pid_t c = vfork();
        if (c == 0) {
            execl("/proc/self/exe", "exits", "sleep", (char *)NULL);
            _exit(127);
        }
    }
    if (!strcmp(how, "int80_exit_group")) {
        pthread_create(&t[0], NULL, park, NULL);
        while (parked < 1) {
        }
        __asm__ volatile("int $0x80" : : "a"(252), "b"(5) : "memory");
    }
    if (!strcmp(how, "threads_exit_together")) {
        pthread_barrier_init(&together, NULL, 2);
        for (int i = 0; i < 2; i++) pthread_create(&t[i], NULL, exit_together, NULL);
        for (int i = 0; i < 2; i++) pthread_join(t[i], NULL);
    }
    finish(3);
}
"#;

/// Targets that never stop by themselves: `spin` busy-loops, `deadlock` parks two
/// threads in an ABBA mutex deadlock, `waitpid` blocks the parent on a child that
/// stopped itself (printing the child pid first). In uninterruptible sleep (`D`) for
/// `argv[2]` seconds, while a `vfork` child sleeps: the single-threaded `vfork` parent,
/// which then sleeps, and the worker of `vfork_worker`, whose leader spins.
pub(super) const HANG_FIXTURE: &str = r#"#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
volatile unsigned long spins;
pthread_mutex_t a = PTHREAD_MUTEX_INITIALIZER, b = PTHREAD_MUTEX_INITIALIZER;
pthread_barrier_t both_hold_one;
__attribute__((noinline)) void spin(void) {
    for (;;) spins++;
}
__attribute__((noinline)) void woke(void) { spins++; }
static void on_usr1(int s) {
    (void)s;
    woke();
}
void *idle_worker(void *arg) {
    (void)arg;
    for (;;) pause();
    return NULL;
}
void *lock_ab(void *arg) {
    (void)arg;
    pthread_mutex_lock(&a);
    pthread_barrier_wait(&both_hold_one);
    pthread_mutex_lock(&b);
    return NULL;
}
void vfork_and_wait(int secs) {
    pid_t child = vfork();
    if (child == 0) {
        sleep(secs);
        _exit(0);
    }
    waitpid(child, NULL, 0);
}
void *vforker(void *arg) {
    vfork_and_wait((int)(long)arg);
    return NULL;
}
void *lock_ba(void *arg) {
    (void)arg;
    pthread_mutex_lock(&b);
    pthread_barrier_wait(&both_hold_one);
    pthread_mutex_lock(&a);
    return NULL;
}
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "spin";
    if (!strcmp(mode, "deadlock")) {
        pthread_t t[2];
        pthread_barrier_init(&both_hold_one, NULL, 2);
        pthread_create(&t[0], NULL, lock_ab, NULL);
        pthread_create(&t[1], NULL, lock_ba, NULL);
        pthread_join(t[0], NULL);
    } else if (!strcmp(mode, "idle")) {
        /* Idle as a server no client reaches: blocked in read and pause, never
           stopping by itself until a SIGUSR1 runs woke. */
        int p[2];
        char c;
        pthread_t t;
        signal(SIGUSR1, on_usr1);
        pthread_create(&t, NULL, idle_worker, NULL);
        if (pipe(p) == 0)
            for (;;) read(p[0], &c, 1);
    } else if (!strcmp(mode, "waitpid")) {
        pid_t child = fork();
        if (child == 0) {
            raise(SIGSTOP);
            _exit(0);
        }
        printf("child=%d\n", (int)child);
        fflush(stdout);
        waitpid(child, NULL, 0);
    } else if (!strcmp(mode, "vfork")) {
        vfork_and_wait(atoi(argv[2]));
        for (;;) sleep(1);
    } else if (!strcmp(mode, "vfork_worker")) {
        pthread_t t;
        pthread_create(&t, NULL, vforker, (void *)(long)atoi(argv[2]));
        spin();
    } else {
        spin();
    }
    return 0;
}
"#;

/// One target per signal source, picked by `argv[1]`. `replace` reports which signal
/// its handler saw, with that signal's `si_code` and `si_pid`.
pub(super) const SIGINFO_FIXTURE: &str = r#"#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
struct node { long pad[2]; int value; };
const int ro_value = 5;
static volatile sig_atomic_t seen, seen_code, seen_pid;
static void on_sig(int s, siginfo_t *si, void *ctx) {
    (void)ctx;
    seen = s;
    seen_code = si->si_code;
    seen_pid = si->si_pid;
}
__attribute__((noinline)) int read_field(struct node *n) { return n->value; }
__attribute__((noinline)) void write_ro(int *p) { *p = 1; }
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "";
    setvbuf(stdout, NULL, _IONBF, 0);
    if (!strcmp(mode, "null")) {
        int v = read_field(0);
        printf("survived %d\n", v != 12345);
        return 0;
    }
    if (!strcmp(mode, "rodata")) {
        write_ro((int *)&ro_value);
        return 0;
    }
    if (!strcmp(mode, "noncanon")) {
        *(volatile long *)0xdead000000000000UL = 1;
        return 0;
    }
    if (!strcmp(mode, "int3")) {
        __asm__ volatile("int3");
        printf("after int3\n");
        return 0;
    }
    if (!strcmp(mode, "handler")) {
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_sigaction = on_sig;
        sa.sa_flags = SA_SIGINFO;
        sigaction(SIGUSR1, &sa, NULL);
        raise(SIGUSR1);
        return 0;
    }
    if (!strcmp(mode, "tkill")) {
        pthread_kill(pthread_self(), SIGUSR1);
        return 0;
    }
    if (!strcmp(mode, "replace")) {
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_sigaction = on_sig;
        sa.sa_flags = SA_SIGINFO;
        sigaction(SIGUSR1, &sa, NULL);
        sigaction(SIGTERM, &sa, NULL);
        raise(SIGUSR1);
        printf("handled %s code=%d pid=%d\n",
               seen == SIGTERM ? "SIGTERM" : seen == SIGUSR1 ? "SIGUSR1" : "none",
               (int)seen_code, (int)seen_pid);
        return 0;
    }
    printf("idle\n");
    return 0;
}
"#;

/// #489: modes for `signal_policy`, `send_signal` and a SIGTRAP the program raises.
/// Every handler records the last siginfo; `ready` and `bp_site` are breakpoint sites.
pub(super) const SIGNAL_POLICY_FIXTURE: &str = r#"#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
static volatile sig_atomic_t usr1s, alarms, pipes, traps;
static volatile int seen_code, seen_pid, seen_value;
static void on_sig(int sig, siginfo_t *si, void *ctx) {
    (void)ctx;
    seen_code = si->si_code;
    seen_pid = si->si_pid;
    seen_value = si->si_value.sival_int;
    if (sig == SIGALRM) alarms++;
    else if (sig == SIGPIPE) pipes++;
    else if (sig == SIGTRAP) traps++;
    else usr1s++;
}
static void handle(int sig) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_sig;
    sa.sa_flags = SA_SIGINFO;
    sigaction(sig, &sa, NULL);
}
__attribute__((noinline)) void ready(void) { __asm__ volatile("" ::: "memory"); }
__attribute__((noinline)) void bp_site(void) { __asm__ volatile("" ::: "memory"); }
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "";
    setvbuf(stdout, NULL, _IONBF, 0);
    if (!strcmp(mode, "alarm")) {
        handle(SIGALRM);
        alarm(1);
        while (!alarms)
            pause();
        printf("alarm handled code=%d\n", seen_code);
        return 0;
    }
    if (!strcmp(mode, "pipe")) {
        int fds[2];
        handle(SIGPIPE);
        if (pipe(fds))
            return 1;
        close(fds[0]);
        ssize_t n = write(fds[1], "x", 1);
        printf("write=%d %s handled=%d\n", (int)n,
               n < 0 && errno == EPIPE ? "EPIPE" : "?", (int)pipes);
        return 0;
    }
    if (!strcmp(mode, "usr1")) {
        handle(SIGUSR1);
        for (int want = 1; want <= 2; want++) {
            ready();
            while (usr1s < want)
                usleep(1000);
            printf("usr1 code=%d pid=%d value=%d\n", seen_code, seen_pid, seen_value);
        }
        return 0;
    }
    if (!strcmp(mode, "trap")) {
        handle(SIGTRAP);
        bp_site();
        raise(SIGTRAP);
        printf("trap handled=%d code=%d\n", (int)traps, seen_code);
        bp_site();
        printf("done\n");
        return 0;
    }
    return 0;
}
"#;

/// Two workers deadlocked ABBA on futex-backed mutexes plus a spinner; once all three
/// are running, main calls `quit` (`exit_group`) with them still live.
pub(super) const EXIT_WITH_STUCK_THREADS_FIXTURE: &str = r#"#include <pthread.h>
#include <unistd.h>
pthread_mutex_t a = PTHREAD_MUTEX_INITIALIZER, b = PTHREAD_MUTEX_INITIALIZER;
pthread_barrier_t both_hold_one;
volatile int ready;
void *ab(void *arg) {
    (void)arg;
    pthread_mutex_lock(&a);
    pthread_barrier_wait(&both_hold_one);
    __atomic_add_fetch(&ready, 1, __ATOMIC_SEQ_CST);
    pthread_mutex_lock(&b);
    return NULL;
}
void *ba(void *arg) {
    (void)arg;
    pthread_mutex_lock(&b);
    pthread_barrier_wait(&both_hold_one);
    __atomic_add_fetch(&ready, 1, __ATOMIC_SEQ_CST);
    pthread_mutex_lock(&a);
    return NULL;
}
void *spinner(void *arg) {
    (void)arg;
    __atomic_add_fetch(&ready, 1, __ATOMIC_SEQ_CST);
    for (;;) {
    }
}
/* What returning from main ends in, without the libc teardown in between: the
   breakpoint's step-off runs the `mov`, and the next resume is two instructions from
   exit_group. */
__attribute__((naked, noinline)) void quit(void) {
    __asm__ volatile("mov $231, %eax\n\txor %edi, %edi\n\tsyscall\n\thlt");
}
int main(void) {
    pthread_t t[3];
    pthread_barrier_init(&both_hold_one, NULL, 2);
    pthread_create(&t[0], NULL, ab, NULL);
    pthread_create(&t[1], NULL, ba, NULL);
    pthread_create(&t[2], NULL, spinner, NULL);
    while (ready < 3) {
    }
    write(1, "bye\n", 4);
    quit();
}
"#;

/// vfork from a non-leader thread: the child runs `tick` (a breakpointed function)
/// while the parent thread is suspended; the child must not trap.
pub(super) const VFORK_THREAD_FIXTURE: &str = r#"#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include <pthread.h>
#include <sys/wait.h>
volatile int ticks;
__attribute__((noinline)) void tick(int i) { ticks += i; }
static int ok;
static void *worker(void *arg) {
    (void)arg;
    for (int i = 0; i < 5; i++) {
        pid_t p = vfork();
        if (p == 0) { tick(100); _exit(3); }
        int st = 0;
        waitpid(p, &st, 0);
        if (WIFEXITED(st) && WEXITSTATUS(st) == 3) ok++; else printf("child st=%x sig=%d\n", st, WIFSIGNALED(st) ? WTERMSIG(st) : -1);
    }
    for (int i = 0; i < 3; i++) {
        if (system("exit 7") == 7 << 8) ok++;
    }
    return NULL;
}
int main(void) {
    pthread_t t;
    pthread_create(&t, NULL, worker, NULL);
    pthread_join(t, NULL);
    for (int i = 0; i < 3; i++) tick(i);
    printf("ok=%d\n", ok);
    return 0;
}
"#;

/// `force_return` targets (#481): `keep` and `k2` live in callee-saved registers across
/// every call at -O2, and `clobber` saves its own values in them, so a pop that did not
/// restore them would print the wrong `keep` / `k2`.
pub(super) const FORCE_RETURN_FIXTURE: &str = r#"#include <stdio.h>
#include <stdlib.h>
int parse_calls, alloc_calls;
volatile long sink;
__attribute__((noipa)) int parse(const char *s) {
    parse_calls++;
    return atoi(s) + 1;
}
__attribute__((noipa)) void *xalloc(size_t n) {
    alloc_calls++;
    return malloc(n);
}
__attribute__((noipa)) char *make_buf(size_t n) {
    char *p = xalloc(n);
    if (!p) return NULL;
    p[0] = 'x';
    p[1] = 0;
    return p;
}
__attribute__((noipa)) double ratio(int n) {
    sink = n;
    return n / 4.0;
}
__attribute__((noipa)) long leafwork(long x) {
    sink = x;
    return x * 3;
}
__attribute__((noipa)) long clobber(long a, long b) {
    long x = leafwork(a);
    long y = leafwork(b + x);
    return x + y + a + b;
}
int main(int argc, char **argv) {
    (void)argv;
    long keep = argc * 1000 + 7;
    long k2 = keep * 3 + argc;
    int r1 = parse("41");
    int r2 = parse("1");
    printf("parse=%d,%d calls=%d\n", r1, r2, parse_calls);
    char *b = make_buf(16);
    printf("buf=%s allocs=%d\n", b ? b : "NULL path", alloc_calls);
    printf("ratio=%.2f\n", ratio(3));
    long c1 = clobber(keep + 1, k2);
    long c2 = clobber(k2, keep);
    printf("clobber=%ld,%ld keep=%ld k2=%ld\n", c1, c2, keep, k2);
    return 0;
}
"#;

/// One process event per mode, then `tick(child pid or status)` (#485).
pub(super) const PROC_EVENTS_FIXTURE: &str = r#"#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <pthread.h>
#include <sys/wait.h>
#include <spawn.h>
extern char **environ;
volatile long ticks;
__attribute__((noinline)) void tick(long v) { ticks += v; }
static void *worker(void *arg) { return arg; }
static pid_t fork_and_reap(void) {
    pid_t p = fork();
    if (p == 0) _exit(0);
    waitpid(p, NULL, 0);
    return p;
}
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "";
    if (!strcmp(mode, "fork")) {
        tick(fork_and_reap());
    } else if (!strcmp(mode, "attach")) {
        usleep(500000); /* time for a test to attach before the fork */
        tick(fork_and_reap());
    } else if (!strcmp(mode, "system")) {
        tick(system("true"));
    } else if (!strcmp(mode, "exec")) {
        char *args[] = {argv[0], "after", NULL};
        execv("/proc/self/exe", args);
        return 1;
    } else if (!strcmp(mode, "thread")) {
        pthread_t t;
        pthread_create(&t, NULL, worker, NULL);
        pthread_join(t, NULL);
        tick(0);
    } else if (!strcmp(mode, "many")) {
        for (int i = 0; i < 40; i++) fork_and_reap();
        tick(0);
    } else if (!strcmp(mode, "threads_then_fork")) {
        for (int i = 0; i < 40; i++) {
            pthread_t t;
            pthread_create(&t, NULL, worker, NULL);
            pthread_join(t, NULL);
        }
        tick(fork_and_reap());
    } else if (!strcmp(mode, "spawn")) {
        /* String constants on the stack: an unwind that falls off glibc's clone
           must not report one of these .rodata pointers as the caller. */
        char *args[] = {"true", "a", "b", "c", NULL};
        pid_t p;
        int status = -1;
        if (posix_spawn(&p, "/bin/true", NULL, NULL, args, environ) == 0)
            waitpid(p, &status, 0);
        tick(status);
    }
    printf("mode=%s\n", mode);
    return 0;
}
"#;

pub(super) const TICKER_FIXTURE: &str = r#"#include <stdio.h>
volatile int ticks;
__attribute__((noinline)) void tick(int i) {
    ticks += i;
}
int main(void) {
    for (int i = 1; i <= 6; i++) {
        tick(i);
    }
    printf("ticks=%d\n", ticks);
    return 0;
}
"#;

/// Targets for the step and step-off wait loop (#541, #575, #582). `hits`: three threads
/// call `hit` without pause. `spin_exec`: a worker keeps calling `hit` while main execs
/// itself. `worker_exec`: a worker execs itself through `raw_execve`, whose `syscall`
/// is `exec_insn`, while main waits in `pthread_join`. `vfork_worker`: a worker waits
/// in `D` on a vfork child that sleeps 6 s while main spins. `quit` is `exit_group(5)`.
/// The exec'd image (`after`) exits 0.
pub(super) const WAIT_LOOP_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <pthread.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
extern char **environ;
volatile long hits;
__attribute__((noinline)) void hit(void) {
    __atomic_add_fetch(&hits, 1, __ATOMIC_SEQ_CST);
}
__attribute__((naked, noinline)) void quit(void) {
    __asm__ volatile("mov $231, %eax\n\tmov $5, %edi\n\tsyscall\n\thlt");
}
__attribute__((naked, noinline)) void raw_execve(const char *p, char **a, char **e) {
    __asm__ volatile("mov $59, %eax\n\t.globl exec_insn\n\t.type exec_insn, @function\n"
                     "exec_insn:\n\tsyscall\n\thlt");
}
static char *again[] = {"/proc/self/exe", "after", NULL};
static void *hitter(void *a) {
    (void)a;
    for (;;) hit();
}
static void *spinner(void *a) {
    (void)a;
    for (;;) {
        hit();
        usleep(300);
    }
}
static void *execer(void *a) {
    (void)a;
    raw_execve(again[0], again, environ);
    return NULL;
}
static void *vforker(void *a) {
    (void)a;
    pid_t child = vfork();
    if (child == 0) {
        sleep(6);
        _exit(0);
    }
    waitpid(child, NULL, 0);
    return NULL;
}
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "";
    pthread_t t[2];
    if (!strcmp(mode, "after")) return 0;
    if (!strcmp(mode, "hits")) {
        pthread_create(&t[0], NULL, hitter, NULL);
        pthread_create(&t[1], NULL, hitter, NULL);
        for (;;) hit();
    }
    if (!strcmp(mode, "slow_hits")) {
        pthread_create(&t[0], NULL, spinner, NULL);
        for (;;) {
            hit();
            usleep(1000);
        }
    }
    if (!strcmp(mode, "spin_exec")) {
        pthread_create(&t[0], NULL, spinner, NULL);
        usleep(30000);
        execv(again[0], again);
        return 1;
    }
    if (!strcmp(mode, "worker_exec")) {
        pthread_create(&t[0], NULL, execer, NULL);
        pthread_join(t[0], NULL);
        return 1;
    }
    if (!strcmp(mode, "vfork_worker")) {
        pthread_create(&t[0], NULL, vforker, NULL);
        for (;;) hits++;
    }
    return 2;
}
"#;

/// Parks in `vfork` (a killable sleep, so signals wait for its return) while the vfork
/// child reads one byte from stdin, then runs on for `argv[1]` ms and returns 7 from
/// `after` if its SIGUSR1 or SIGCONT handler ran, else 3.
pub(super) const VFORK_SIGNAL_FIXTURE: &str = r#"#include <signal.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>
static volatile sig_atomic_t got;
static void on_signal(int sig) { (void)sig; got = 1; }
__attribute__((noinline)) int after(void) { return got ? 7 : 3; }
int main(int argc, char **argv) {
    char c;
    long ms = argc > 1 ? atol(argv[1]) : 0;
    struct timespec t0, t1;
    signal(SIGUSR1, on_signal);
    signal(SIGCONT, on_signal);
    if (vfork() == 0) {
        if (read(0, &c, 1) != 1) _exit(1);
        _exit(0);
    }
    clock_gettime(CLOCK_MONOTONIC, &t0);
    do {
        usleep(1000);
        clock_gettime(CLOCK_MONOTONIC, &t1);
    } while ((t1.tv_sec - t0.tv_sec) * 1000 + (t1.tv_nsec - t0.tv_nsec) / 1000000 < ms);
    return after();
}
"#;

/// Two workers each call `tick(1..=6)`.
pub(super) const TWO_TICKERS_FIXTURE: &str = r#"#include <pthread.h>
#include <stdio.h>
volatile int ticks;
__attribute__((noinline)) void tick(int i) {
    __atomic_add_fetch(&ticks, i, __ATOMIC_SEQ_CST);
}
void *worker(void *arg) {
    (void)arg;
    for (int i = 1; i <= 6; i++) {
        tick(i);
    }
    return NULL;
}
int main(void) {
    pthread_t t[2];
    for (int i = 0; i < 2; i++) pthread_create(&t[i], NULL, worker, NULL);
    for (int i = 0; i < 2; i++) pthread_join(t[i], NULL);
    printf("ticks=%d\n", ticks);
    return 0;
}
"#;

/// One 16-byte `movaps` store over `gh.a` and `gh.b` per pass (#602). `store16` is that
/// instruction and a `ret`; pass `i` (in `rdi`) writes `a = i` and `b = 100 + i`.
pub(super) const WIDE_STORE_FIXTURE: &str = r#"#include <emmintrin.h>
#include <stdio.h>
struct pair { long a; long b; };
struct pair gh __attribute__((aligned(16)));
void store16(long i, __m128i v);
__asm__(".text\n"
        ".globl store16\n"
        ".type store16, @function\n"
        "store16:\n"
        "    movaps %xmm0, gh(%rip)\n"
        "    ret\n"
        ".size store16, .-store16\n");
int main(void) {
    for (long i = 1; i <= 6; i++) {
        store16(i, _mm_set_epi64x(100 + i, i));
    }
    printf("a=%ld b=%ld\n", gh.a, gh.b);
    return 0;
}
"#;

/// #636. `thr`: a spinner thread (`tick`) and a thread making five `getpid` calls through
/// `do_getpid`, whose `syscall` is at `do_getpid+5` and `ret` at `do_getpid+7`. `calls
/// [us]`: 40 `do_getpid` calls. `tick [us]`: 20 `tick` calls. `read`: one blocking
/// `read` that only a signal ends (no SA_RESTART). Anything else: one `do_getpid` call.
/// `us`: an ITIMER_REAL storm of that period, armed again before each call and ended by
/// the handler after `STORM_ALARMS` alarms (#725). A call stopped at a breakpoint for
/// longer than `us` has a SIGALRM pending at its step-off. Unbounded, a period shorter
/// than the tracer's round trip for one pass-through SIGALRM (about 100 µs on one CPU)
/// starves the program: the kernel re-arms ITIMER_REAL when it dequeues the signal, so
/// the next one is pending again when the handler returns, and the calls never run.
/// The handlers record each real-time signal's number, `si_value` and `si_code`, and a
/// SIGSEGV / SIGBUS's `si_code` and sender.
pub(super) const SIGNALS_636_FIXTURE: &str = r#"#define _GNU_SOURCE
#include <pthread.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/time.h>
#include <unistd.h>
volatile unsigned long calls, ticks, c_alrm, c_segv, segv_code, segv_pid, n_rt;
volatile unsigned long last_ret, read_ret, thr_calls, stop_spin;
volatile unsigned long rt_sig[16], rt_val[16], rt_code[16];
volatile unsigned long alrm_left;
static long storm_us;
#define STORM_ALARMS 8
long do_getpid(void);
long do_read(int fd, void *buf, long n);
__asm__(".text\n.globl do_getpid\n.type do_getpid,@function\ndo_getpid:\n mov $39, %eax\n syscall\n ret\n.size do_getpid,.-do_getpid\n");
__asm__(".text\n.globl do_read\n.type do_read,@function\ndo_read:\n xor %eax, %eax\n syscall\n ret\n.size do_read,.-do_read\n");
__attribute__((noinline)) void tick(void) { ticks++; }
static void timer_us(long us) {
    struct itimerval it = {{0, us}, {0, us}};
    setitimer(ITIMER_REAL, &it, NULL);
}
static void storm(void) {
    if (storm_us) {
        alrm_left = STORM_ALARMS;
        timer_us(storm_us);
    }
}
static void on_sig(int sig, siginfo_t *si, void *uc) {
    (void)uc;
    if (sig == SIGALRM) {
        c_alrm++;
        if (alrm_left && !--alrm_left) timer_us(0);
    } else if (sig == SIGSEGV || sig == SIGBUS) {
        c_segv++;
        segv_code = (unsigned long)(long)si->si_code;
        segv_pid = (unsigned long)si->si_pid;
    } else if (sig >= SIGRTMIN) {
        unsigned long i = n_rt++;
        if (i < 16) {
            rt_sig[i] = (unsigned long)sig;
            rt_val[i] = (unsigned long)si->si_value.sival_int;
            rt_code[i] = (unsigned long)(long)si->si_code;
        }
    }
}
static void *spinner(void *arg) {
    (void)arg;
    while (!stop_spin) tick();
    return NULL;
}
static void *sys_thread(void *arg) {
    (void)arg;
    for (int i = 0; i < 5; i++) {
        last_ret = (unsigned long)do_getpid();
        thr_calls++;
    }
    return NULL;
}
int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "one";
    long us = argc > 2 ? atol(argv[2]) : 0;
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_sig;
    sa.sa_flags = SA_SIGINFO | (strcmp(mode, "read") ? SA_RESTART : 0);
    int sigs[] = {SIGALRM, SIGSEGV, SIGBUS, SIGRTMIN, SIGRTMIN + 1, SIGRTMIN + 2};
    for (int i = 0; i < 6; i++) sigaction(sigs[i], &sa, NULL);
    if (!strcmp(mode, "thr")) {
        pthread_t a, b;
        pthread_create(&a, NULL, spinner, NULL);
        pthread_create(&b, NULL, sys_thread, NULL);
        pthread_join(b, NULL);
        stop_spin = 1;
        pthread_join(a, NULL);
        return 0;
    }
    storm_us = us;
    if (!strcmp(mode, "calls")) {
        for (int i = 0; i < 40; i++) {
            storm();
            last_ret = (unsigned long)do_getpid();
            calls++;
        }
    } else if (!strcmp(mode, "tick")) {
        for (int i = 0; i < 20; i++) {
            storm();
            tick();
            calls++;
        }
    } else if (!strcmp(mode, "read")) {
        int p[2];
        char c;
        if (pipe(p)) return 9;
        read_ret = (unsigned long)do_read(p[0], &c, 1);
    } else {
        storm();
        last_ret = (unsigned long)do_getpid();
        calls++;
    }
    timer_us(0);
    return 0;
}
"#;
