# Corpus investigations

One file per bug, `B-NN-<project>.md`, written while a real bug from [bug-corpus.md](../bug-corpus.md) is investigated **with Petard**. The point is not to fix the bug (it is already fixed upstream) but to find out where Petard helps, where it stalls, and which capability would have removed the stall. Those findings set the real U scores in the area files.

## Rules

1. **Investigate blind first.** Start from the symptom in the public bug report (crash, hang, wrong output, leak), not from the fix diff. Read the fix only after you have a root-cause hypothesis, or after you are stuck for good, and say which.
2. **Debug with Petard's MCP tools** (`launch`, `set_breakpoint`, `continue`, `read_memory`, `write_memory`, `backtrace`, `frame_locals`, `type_layout`, `evaluate`, `list_threads`, `maps`, ...). Shell commands are for building, triggering and reading `/proc`; note every time you had to use the shell for something a debugger should do.
3. **Prove in memory when you can.** Before claiming a root cause, try to confirm it with live state: change a value with `write_memory` / `set_regs` and show the bug disappears or appears.
4. **Log every stall** the moment it happens: what you wanted, what Petard could not do, what you did instead, how much time or how many tool calls it cost.
5. **Do not change Petard code.** If Petard itself misbehaves (wrong value, hang, error), record it as a Petard defect with the exact tool call and response.

## Environment

- Image `petard-control:capmap` (built from the capability-map branch: vfork fix and widened seccomp profile).
- One throwaway container per investigation, same settings as `docker-compose.yml`:

```bash
docker run -d --name petard-inv-<bug> \
  --cap-drop ALL --cap-add SYS_PTRACE --cap-add KILL \
  --security-opt seccomp=<repo>/seccomp/ptrace.json --security-opt no-new-privileges:true \
  -p 127.0.0.1:<port>:7400 -p 127.0.0.1:<port+10>:7410 \
  petard-control:capmap
```

- Build and trigger with `docker exec petard-inv-<bug> bash -lc '...'` under `/workspace`. Source tarballs from the project's official site or GitHub release.
- Drive MCP with newline-delimited JSON-RPC on the published port; `examples/smoke_phase4_runtime.py` has a small client class. `tools/list` gives the schemas; `docs/tools.md` explains them.
- Remove the container when done (`docker rm -f`).

## File format

```markdown
# B-NN <project>: <title>

- **Upstream:** issue / CVE / fix commit links
- **Version built:** tag or commit, build flags
- **Outcome:** root cause found with Petard / found only with outside help / not reproduced
- **Wall time and tool calls:** approximate

## Reproduction
Steps that trigger the bug in the container.

## Investigation log
Numbered steps: tool call (short), what it showed, what you concluded. Mark stalls with **STALL**.

## In-memory proof
What you changed live and what happened.

## Stalls and capability gaps

| # | What I needed | Petard could not | Workaround | Capability ID | Cost |
|---|---|---|---|---|---|

## Petard defects found
Exact call, response, expected.

## Comparison with ground truth
The upstream fix vs. what the investigation found.

## Score updates
Capability IDs whose U should go up because of this bug.
```

## Batch 1 (2026-12-05)

| Bug | Group | File |
|---|---|---|
| B-04 Redis XAUTOCLAIM, B-30 Redis replica fd leak | Redis | `B-04-redis.md`, `B-30-redis.md` |
| B-16 curl telnet uninitialized, B-28 curl fflush EINTR | curl | `B-16-curl.md`, `B-28-curl.md` |
| B-13 Lua emergency-GC UAF, B-36 LuaJIT unsigned division | Lua | `B-13-lua.md`, `B-36-luajit.md` |
| B-27 OpenSSL DRBG after fork | OpenSSL | `B-27-openssl.md` |
| B-24 grpc-go keepalive deadlock | Go | `B-24-grpc-go.md` |
