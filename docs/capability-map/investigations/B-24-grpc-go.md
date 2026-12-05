# B-24 grpc-go: client keepalive deadlock (channel + mutex cycle)

- **Upstream:** [grpc/grpc-go PR #1460](https://github.com/grpc/grpc-go/pull/1460) "transport: Fix deadlock in client keepalive" (fixes #1459, merged 2017-08-25 as `c29d638`); GoKer kernel `gobench/goker/blocking/grpc/1460/grpc1460_test.go` from [timmyyuan/gobench](https://github.com/timmyyuan/gobench) (buggy `7db1564`, fix `e605a1e` per its header).
- **Version built:** GoKer kernel types and methods copied verbatim into a standalone `main` (driver below). Go 1.27.4 linux/amd64 from the official tarball (sha256 `7226736c2339719cda28fbf3a54d71aa63bcefe376e98cef00034268dab24840`, verified). `go build -gcflags='all=-N -l'` gives `b24` (default: DWARF compressed, `SHF_COMPRESSED` on every `.debug_*`); adding `-ldflags=-compressdwarf=false` gives `b24-nocomp`. Both static, non-PIE, no `.eh_frame` (Go writes `.debug_frame`).
- **Outcome:** root cause of the kernel's cycle found with Petard and proven in memory, but only through hand-built goroutine introspection (raw `read_memory` of `runtime.allgs`, offsets from `type_layout`, `set_regs` to borrow an idle thread for each goroutine backtrace) and only on the uncompressed-DWARF build. The upstream root cause (a broken one-token invariant on a buffered channel) is outside what the kernel models; see Comparison. Interrupting the hang needed the shell every time.
- **Wall time and tool calls:** about 1.5 h. About 70 hand-made MCP calls plus about 300 scripted ones (goroutine walks of 34-40 `read_memory`/`lookup_symbol` calls each, and two repro loops of 60 and 80 calls). 14 shell calls inside the container besides building.

## Reproduction

The GoKer test spawns `go keepalive(); go NewStream()` and returns, so it leaks rather than hangs. The driver (`/workspace/b24/main.go`) keeps the process alive the way a gRPC client does: a reader goroutine with a 500 ms ticker. That also keeps Go's "all goroutines are asleep" detector from firing, which is the realistic case for a server.

- `B24_MODE=race`: the GoKer ordering (`go G1; go G2`). Natively it hangs only 0/100 (`GOMAXPROCS=1`), 2/100 (`=2`), 1/100 (`=8`), because Go's `runnext` usually runs the second-spawned goroutine first. GoKer's "Flaky: 100/100" does not hold on Go 1.27.
```go
// http2Client, keepalive() and NewStream() verbatim from the GoKer kernel; then:
func main() {
	fmt.Printf("pid %d\n", os.Getpid())
	stop := make(chan struct{})
	go reader(stop) // for { select { case <-ticker(500ms).C: case <-stop: return } }
	client := &http2Client{awakenKeepalive: make(chan struct{})}
	if os.Getenv("B24_MODE") == "race" {
		var wg sync.WaitGroup
		wg.Add(2)
		go func() { defer wg.Done(); client.keepalive() }()
		go func() { defer wg.Done(); client.NewStream() }()
		wg.Wait()
	} else {
		go client.keepalive()
		time.Sleep(20 * time.Millisecond)
		client.NewStream()
	}
	close(stop)
	fmt.Println("stream created")
}
```

- default ("dial") mode: the grpc-go ordering. `go client.keepalive()` (started by `newHTTP2Client` at dial time), `time.Sleep(20ms)`, then `client.NewStream()` on the main goroutine (the first RPC). Hangs 20/20.

```bash
docker exec petard-inv-go bash -lc 'cd /workspace/b24 && export PATH=/workspace/go/bin:$PATH GOCACHE=/workspace/.gocache HOME=/workspace
go build -gcflags="all=-N -l" -o b24 . && go build -gcflags="all=-N -l" -ldflags=-compressdwarf=false -o b24-nocomp .
timeout 1 ./b24; echo $?'   # 124: hung
```

## Investigation log

Blind phase: the GoKer file header names the two goroutines and the lines, so "blind" here means I started from the symptom (the process never prints "stream created") and did not use the header text as evidence; every claim below comes from live state. I read the upstream PR and the buggy `keepalive()` only after the in-memory proof.

1. `launch b24` (compressed DWARF), `runtime_info` -> `hints: ["native_or_unknown"]`. Petard does not recognise a Go binary although it carries `.note.go.buildid` and `runtime.*` symbols. **STALL** (C-BIN-18).
2. `lookup_symbol main.(*http2Client).keepalive` -> address from `.symtab`, `file: null, line: null`. `lookup_symbol main.go:24` -> `matches: []` with no hint that the line table exists but is compressed. **STALL** (C-BIN-02).
3. `continue` into the hang. The call never returns. A second connection's `stop` blocked for 142 s (it waits for the session lock `continue` holds) and then answered `already_stopped: true`. The only interrupt is the human-only HTTP route `/api/debug/interrupt` (host token, `debug.rs:197-207`), by design. Workaround: `docker exec ... kill -STOP <pid>` from the shell, after which `continue` returned `kind: signal, SIGSTOP`. **STALL** (C-CON-12 / C-CON-02: no hang timeout on `continue`; see also Defect 1). Repeated for every hang below.
4. `list_threads` -> 5 threads, all `t`, pcs `runtime.futex.abi0+0x23` x4 and `internal/runtime/syscall/linux.Syscall6+0xe` x1. `backtrace` per thread (`select_thread` + `backtrace`, 8 calls): every thread is idle in the Go scheduler: `futex <- notesleep <- mPark <- stopm <- findRunnable <- schedule <- park_m <- mcall` (3 Ms), `sysmon <- notetsleep` (1), `epoll_pwait` from `runtime.netpoll` (1). `get_regs`: `orig_rax = 202` with `rdi` = each M's park note (`rsi = 128`, FUTEX_WAIT_PRIVATE), or `orig_rax = 281` (epoll_pwait). Unwinding stops at `runtime.mcall` with `end: no_unwind_info` (stack switch to g0). **No user frame is on any OS thread.** The two goroutines in the cycle are parked `g` structs, not threads, so a futex-based census (C-CON-01 as specified) would report four futex waits on runtime notes with no owners and no cycle. **STALL** (C-CON-01, C-EXE-20 give nothing for Go; C-BIN-18 needed).
5. `type_layout runtime.g` on `b24` -> JSON-RPC error `"unexpected end of input"`; `frame_locals` -> `"no variables: unexpected end of input"`. That is gimli failing on compressed sections; the message does not say so. **STALL** (C-BIN-02; Defect 3). Symbols still work: `lookup_symbol allgs` -> `runtime.allgs, kind data, size 24`. `read_memory runtime.allgs 24` -> `{ptr, len 8, cap 8}`. Without `runtime.g` offsets the walk stops here on the default build; the offsets would have to come from `runtime2.go` via the shell.
6. Switched to `b24-nocomp`. `lookup_symbol main.go:24` now resolves (`keepalive+0x1f`), backtraces carry `file:line`. Hang plus shell `kill -STOP` again.
7. `type_layout runtime.g` (fields filter) -> offsets `sched +0x38, param +0x88, atomicstatus +0x90, goid +0x98, waitreason +0xb0, gopc +0x120, startpc +0x130, waiting +0x140`, size 456, but **every member type is `?`** and with `addr` no values are shown. Same for `runtime.gobuf`, `runtime.sudog`, `runtime.hchan`, `sync.Mutex`, `main.http2Client`. Cause: Go's `DW_TAG_member` uses `DW_FORM_ref_addr`, and `symbols.rs:870-873` only follows `DW_FORM_ref4` (`UnitRef`). Defect 2.
8. Goroutine walk with `read_memory` only (client-side decode, script `gwalk.py`, 34 calls): 8 goroutines, all `atomicstatus = 4` (waiting). User ones: goid 1 `runtime.main` wait reason 22; goid 35 started at main.go:60 (reader) wait reason 18; goid 36 started at main.go:72 (`go client.keepalive()`) wait reason 19. Wait reasons decoded from the binary's own table `runtime.waitReasonStrings` with `read_memory` (16-byte string headers): 18 = `select`, 19 = `chan receive`, 22 = `sync.Mutex.Lock`. **So: main is blocked on a mutex, keepalive on a channel.** (`gopc`/`startpc` symbolise through `lookup_symbol`; a return address needs `pc-1` for the right line, which a Go-aware tool would do.)
9. `g.waiting` -> sudog (offsets from step 7): goid 36's sudog `c = 0x1b14dbc2c0e0`, `isSelect = 0`; main's sudog `elem = 0x1b14dbc340f4` (`semacquire` queues on the semaphore address). `read_memory 0x1b14dbc340f0 40` -> `09000000 00000000 | e0c0c2db141b0000 | 0...`: if `0x...40f0` is an `http2Client`, then `mu.state = 9` (locked, one waiter), `mu.sema` at +4 is exactly main's wait address, and `awakenKeepalive` at +8 is `0x1b14dbc2c0e0`, exactly goid 36's channel. `read_memory` of the hchan: unbuffered, not closed, `recvq = {goid 36's sudog}`, `sendq` empty. `lookup_symbol 0x1b14dbc340f0` -> `location: null` (heap; expected), but even `lookup_symbol 0x5a1330` (exact start of `runtime.allgs`) returns `location: null` (Defect 4).
10. Who holds `t.mu`? Go's `sync.Mutex` has no owner field, so the holder can only come from goroutine stacks, and `backtrace` works only for OS threads. Workaround: borrow an idle M: `select_thread 2793`, save `get_regs`, `set_regs {rip, rsp, rbp}` = goid 36's `g.sched.{pc, sp, bp}`, `backtrace`:
    `gopark <- chanrecv (chan.go:667) <- chanrecv1 <- main.(*http2Client).keepalive (main.go:25) <- main.main.gowrap2 (main.go:72) <- goexit`.
    main.go:25 is `<-t.awakenKeepalive`, inside the `t.mu.Lock()` region. `frame_locals frame 3` -> `param t: void * (unsupported: CallFrameCFA)`, label says **main.go:26** for the pc `backtrace` labels main.go:25 (Defect 5). Go places every param at `DW_OP_call_frame_cfa` (location list); `read_memory` at the frame base Petard printed (`0x1b14dbc27fc0`) gives `t = 0x1b14dbc340f0`: the same client. Same trick for goid 1: `... semacquire1 (sema.go:192) <- internal/sync.(*Mutex).lockSlow <- sync.(*Mutex).Lock <- main.(*http2Client).NewStream (main.go:33) <- main.main (main.go:74) <- runtime.main`; `*(CFA)` of the `internal/sync.(*Mutex).Lock` frame = `0x1b14dbc340f0`. Restored the borrowed thread's `rip/rsp/rbp` and checked its backtrace was back in `runtime.futex`.
    **Cycle:** goroutine 36 holds `t.mu` (at main.go:25, lock state 1->9) and waits to receive on `t.awakenKeepalive`, whose only sender is `NewStream`, and only after it gets `t.mu`; goroutine 1 is in `NewStream` waiting for `t.mu`.
11. Repro rate under Petard, `B24_MODE=race`, scripted loop (`reset`, `launch`, `continue`, shell watchdog `kill -STOP` after 2 s): **0/40 hangs**. With one `set_breakpoint main.(*http2Client).NewStream action:log` added: **20/20 hangs**, same cycle (goroutine walk: `main.main.func1` in `chan receive`, `main.main.func2` in `sync.Mutex.Lock`). The all-stop round trip at the log hit delays the `NewStream` goroutine long enough for keepalive to take the lock on another thread. Useful as a window widener (C-CON-06), and a warning: an agent's breakpoint can create or hide this bug. The loop needed the shell watchdog because `continue` has no timeout (C-CON-12).
12. Tried to force the order explicitly: stop at `NewStream`, patch `EB FE` (`jmp $`) at its entry, break at keepalive main.go:25. The keepalive breakpoint never fired because keepalive had already parked before the `NewStream` stop was reported (step 11 effect). The patched spinner then burned CPU, migrating threads on async preemption (SIGURG passed through as documented), and `continue` never returned; another shell `kill -STOP`. Per-goroutine hold/release (C-CON-03 for goroutines) would have made this one call.
13. Comparison path: shell `kill -QUIT`, `continue` (stops with `SIGQUIT`), `continue` (delivers it): Go's runtime prints every goroutine with wait reason and full stack, `goroutine 1 [sync.Mutex.Lock]` ... `goroutine 22 [chan receive]: ... keepalive(0x1b76a2e2a0f0) main.go:25`, and exits 2. `read_output` default returned only the last 4 KB (goroutine 1 was cut); `max_bytes: 65536` gave all 8303 bytes. This is the whole answer in four calls, but it kills the process, so no in-memory proof afterwards, and the agent cannot send the signal through MCP.

## In-memory proof

Fresh `launch b24-nocomp` (dial mode, hangs 20/20 unmodified). `set_breakpoint 0x4d05f6` (keepalive+0x36, main.go:25: the wait branch has been taken, `t.mu` is held). `continue` -> hit on tid 2857. `evaluate *(u64)(rsp+0x48)` -> `t = 0x19f463d0e000`; `read_memory t 40` -> `mu.state = 1` (locked, no waiter yet), `activeStream` empty. `set_regs {rip: 0x4d0622}` (main.go:28: the `else` branch's `t.mu.Unlock()`), `remove_breakpoint`, `continue` -> `kind: exited, exit_code: 0`, stdout `stream created`.

So when keepalive does not block on the channel while holding `t.mu`, `NewStream` gets the lock, finds no receiver, takes the `default`, and the process completes. The "holds `t.mu` while waiting on `awakenKeepalive`" edge is necessary for the hang. This proves the kernel's cycle; it is not the upstream fix (see below).

## Stalls and capability gaps

| # | What I needed | Petard could not | Workaround | Capability ID | Cost |
|---|---|---|---|---|---|
| 1 | A Go toolchain in the sandbox | The image has none (`c-gnu`, `rust-stable`, `python3`, `node22`), and no `curl`/`wget` | `python3 urllib` download of `go1.27.4.linux-amd64.tar.gz` into `/workspace`, sha256 check, untar as the `petard` user | C-BIN-18 (sandbox constraint: Go toolchain profile) | ~3 min, 70 MB |
| 2 | Pause a hung target to look at it | `continue` has no timeout; MCP `stop` queues behind it (142 s, then `already_stopped`); interrupt is human-only HTTP | `docker exec kill -STOP <pid>` from the shell, 5 times | C-CON-12 (hang timeout in the run loop), C-CON-02 | 1 shell call per hang plus a blocked MCP connection; 2.5 min lost the first time |
| 3 | "What is every thread/goroutine blocked on" | `list_threads` gives pc only; every thread is an idle Go M in `futex`/`epoll_pwait`; a futex census would find no owners and no cycle | Read `runtime.allgs`, each `g`, `runtime.waitReasonStrings`, sudogs and hchans with `read_memory`, decoded client-side | C-BIN-18 (goroutines), C-CON-01, C-EXE-20 | 34-40 calls per census, plus offsets from step 7 |
| 4 | Backtrace of a goroutine not on a thread | `backtrace` works per OS thread only | `set_regs` an idle M to `g.sched.{pc,sp,bp}`, `backtrace`, restore | C-BIN-18 | 4 calls per goroutine; risky (wrong restore corrupts the target) |
| 5 | Types and values of Go structs | `type_layout` shows offsets but `?` types and no values: `DW_FORM_ref_addr` not followed | Decoded raw bytes by offset | C-BIN-11, C-BIN-18 (Defect 2) | every struct read by hand |
| 6 | Go locals and params | `frame_locals` -> `void *`, `unsupported: CallFrameCFA` | `read_memory` at the printed frame base | C-BIN-08 (`DW_OP_call_frame_cfa`, location lists) | 2 calls per variable |
| 7 | Anything from DWARF on a default Go build | Compressed sections: no lines, no types, no locals, opaque "unexpected end of input" | Rebuilt with `-ldflags=-compressdwarf=false` | C-BIN-02 | one rebuild; impossible for a binary you did not build |
| 8 | Lock holder of a `sync.Mutex` | Go mutexes record no owner; nothing in Petard maps "which goroutine is inside this critical section" | Inferred from goroutine 36's stack (inside Lock..Unlock at main.go:25) and `t` in its frame | C-CON-01 (needs a Go-specific owner heuristic), C-BIN-18 | part of row 4 |
| 9 | Reproduce the race ordering and force it | No repro loop; no per-thread/goroutine hold; code-patch spinner made `continue` unreturnable | Scripted loop with a shell watchdog; a `log` breakpoint as accidental window widener (0/40 -> 20/20) | C-CON-12, C-CON-03, C-CON-05, C-CON-06 | 140 scripted calls, 2 shell interrupts |
| 10 | Send SIGQUIT for Go's own dump | No signal-injection tool | Shell `kill -QUIT`, two `continue` | C-EXE-05 | 1 shell call; process lost |
| 11 | Petard to know it is looking at Go | `runtime_info` -> `native_or_unknown` | none | C-BIN-18 | - |

## Petard defects found

1. **MCP `stop` cannot stop a running `continue`; it blocks until `continue` returns.** Call `stop {}` on a second TCP connection while `continue` waits on a hung target. Response after 142.06 s (only once the shell's SIGSTOP made `continue` return): `{"already_stopped": true, "ok": true}`. Expected per its description ("Stop the target (SIGSTOP)"): either stop it, or fail at once with an error naming the human-only interrupt route. By design the interrupt is human-only (`debug.rs:197-207`, test `mcp.rs:1452-1463`), so the defect is the silent block and the misleading description; the missing agent-side timeout is a capability gap (C-CON-12).
2. **`type_layout` drops Go member types (`DW_FORM_ref_addr`).** `type_layout {"type":"runtime.g","addr":"0x1b14dbb1a1e0","fields":["goid","atomicstatus"],"detail":true}` -> `{"name":"goid","offset":152,"size":null,"type":"?"}`, no value. Expected `goid: int64 = 1`. `symbols.rs:870-873` (`member type_ref`), `describe_type` (`symbols.rs:1091`) and `scalar_kind` (`symbols.rs:733`) only accept `AttributeValue::UnitRef`; `resolve_ref` (`symbols.rs:986-1000`) already handles `DebugInfoRef` and is not used there. Same root cause gives `param t: void *` in `frame_locals` (pointee is a `ref_addr`).
3. **Compressed DWARF fails with an opaque parser error.** `type_layout {"type":"runtime.g"}` on the default Go build -> JSON-RPC `-32000 "unexpected end of input"`; `frame_locals` -> note `"no variables: unexpected end of input"`; `lookup_symbol main.go:24` -> `matches: []` with no note. Expected (until C-BIN-02 is built): "debug sections are compressed (SHF_COMPRESSED, zlib); not supported" so the agent knows to rebuild.
4. **Reverse lookup of data addresses returns nothing.** `lookup_symbol {"query":"0x5a1330"}` (exact address of `runtime.allgs`, which `lookup_symbol allgs` lists as `kind: data, size: 24`) -> `{"location": null}`. Same for `0x5a2fa0` inside `runtime.sched`. Expected `runtime.allgs+0x0` / `runtime.sched+0x120`. Address-to-symbol seems to cover functions only; this makes futex addresses in `rdi` unreadable (C-MEM-18).
5. **`frame_locals` and `backtrace` disagree on the line of an outer frame.** For pc `0x4d060d` (return address after `call runtime.chanrecv1`): `backtrace` frame 3 says `main.go:25` (uses pc-1), `frame_locals {"frame":3}` label says `main.go:26` (uses pc). Line 26 is `t.mu.Unlock()`, which suggests keepalive already got past the receive: misleading exactly where it matters for a deadlock.

## Comparison with ground truth

- **Upstream bug** (`transport/http2_client.go` at `7db1564`): `awakenKeepalive` is `make(chan struct{}, 1)` and is filled at construction so `NewStream`'s non-blocking send fails. When keepalive goes dormant it takes `t.mu`, drains the token (`<-t.awakenKeepalive`, "Make awakenKeepalive writable"), unlocks, and waits for a token. `NewStream`, on the 0->1 stream transition, sends a token and keepalive wakes, but nobody refills the channel. At the next dormancy the drain `<-t.awakenKeepalive` (line 1308) blocks forever **while holding `t.mu`**, and every later `NewStream` or `Close` blocks on `t.mu`. **Fix (PR #1460):** after the successful send in `NewStream`, put the token back (`t.awakenKeepalive <- struct{}{}`), restoring the invariant "the channel is full except while keepalive is dormant".
- **What the investigation found:** exactly the cycle the PR describes: the keepalive goroutine blocked in a channel receive inside `t.mu`, and the stream-creating goroutine blocked on `t.mu`, linked by the same `http2Client` pointer, with live evidence (wait reasons, sudogs, hchan queues, mutex state, both stacks, `t` in both frames) and an in-memory proof that removing the "wait while holding `t.mu`" edge ends the hang.
- **What it could not find:** the token-invariant cause. The GoKer kernel uses an unbuffered channel with no initial token, so the kernel deadlocks on the first dormancy and its fix comment (refill after send) does not even fix the kernel. Finding the real cause needs the real grpc-go transport (two dormancy cycles, a buffered channel whose `qcount` goes 1 -> 0 and stays 0). Petard would read `hchan.qcount` with the same `read_memory` technique, and a `watch_write` on `qcount` would show the drain without a refill; not attempted (M effort per the corpus).

## Score updates

- **C-BIN-18 Go runtime support:** U 0 -> 1 (this bug), and it dominated the investigation: goroutine list with wait reasons, goroutine backtraces, Go detection in `runtime_info`. With it, steps 4-10 collapse to one call. Raise priority above P=2.0; the GoKer suite (B-25 as well) gives more Go corpus bugs.
- **C-BIN-02 compressed DWARF:** U 0 -> 1. Default Go builds yield no lines, types or locals; a rebuild is not possible for third-party binaries.
- **C-CON-01 / C-EXE-20 census:** U 0 -> 1 counted, with a note: as specified (futex owner graph) they say nothing about Go, where every thread is an idle M. The census should dispatch to C-BIN-18 when the target is Go and build the wait-for graph from goroutines (mutex sema address -> waiting goroutines, hchan recvq/sendq -> waiting goroutines, holder inferred from stacks).
- **C-CON-12 repro loop / hang timeout:** U 0 -> 1. No way for the agent to bound a `continue` on a hang.
- **C-BIN-11 aggregates / pretty-printers:** U 0 -> 1 (Go structs, plus the `ref_addr` defect).
- **C-BIN-08 location expressions:** U 0 -> 1 (`DW_OP_call_frame_cfa`, location lists: every Go variable).
- **C-CON-06 window widening:** U 0 -> 1. A log breakpoint turned 0/40 into 20/20; a deliberate `delay` action would make that a tool.
- **C-CON-03 / C-CON-05:** U 0 -> 1 (forcing the order needed a code patch and failed).
- **C-EXE-05 signal injection:** U 0 -> 1 (SIGQUIT for Go's own dump).
