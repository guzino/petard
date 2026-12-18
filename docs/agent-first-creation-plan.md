# Agent-first creation: building new software in Petard

Status: **High-level overview.** Not implemented, and not scheduled: it will be planned
in detail after the community launch. Use it to keep other docs consistent with the
direction; do not build from it yet.

## Idea

Petard's agent today fixes existing programs. Create mode lets it **build new ones** in
the same agent-native way, instead of the file-agent loop of write files -> build ->
run -> repeat:

- The program is a **live process from its first minute**, running under the debugger.
- Every behaviour is tied to a **contract**: an executable check (I/O, memory
  invariant, resource bound, syscall allowlist).
- Missing parts are **stubs** answered live by the debugger, so the design is tried end
  to end before the real code exists.
- Real parts are **grown into the running process** one function at a time and checked
  in place, then written to source and checked again from a clean build.
- Each milestone is a **frozen revision** in Human Review with its contracts and
  evidence.

Fit: components in the six target domains whose correctness is about runtime state,
such as allocators, parsers, queues, driver shims and audited tools. Not a general app
builder.

## Loop

Specify -> scaffold -> stub -> grow -> check -> materialize -> project.

The person states the intent; the **Builder** agent drafts the contracts and starts
building at once. There is no separate sign-off: asking for the work is the go-ahead,
and the person changes contracts by asking.

## Human gates

No new gate. Approve, reject, hunk discard, constraint retirement, snapshot restore and
Export stay human-only, HTTP-only and signed by the desktop app. Contracts are checked
in Review with the code: a creation revision lists new contracts and, first, contracts
changed or removed since the last approval, so a weakened test cannot pass unseen.
Approving the revision approves its contracts.

## New agent tools (sketch)

| Tool | Purpose |
|---|---|
| `spec_behavior` | Add or change a contract; a contract without a probe is a draft |
| `scaffold` | Smallest skeleton that builds and runs, with stubs for planned parts |
| `stub_function` | Answer calls to unwritten functions live and record them as test cases |
| `grow_process` | Hot-load one compiled function into the running target and check it |
| `replay_to` | Rebuild, relaunch and run to a named checkpoint when hot-loading is not possible |
| `check_contracts` | Run every contract live or from a clean build; results stamped like `record_test` |
| `materialize` | Confirm the source on disk is what was proven live, then check from clean |
| `project kind: "creation"` | Freeze a milestone with contracts met and open, decisions and evidence |

They reuse the existing tool classes, so the Mutation Gate and the debugger lease
apply unchanged.

## Ledger: progress across sessions

The work is saved as a ledger in `<project>/blueprint/`: intent, capabilities,
contracts, design decisions, recorded stub cases, checkpoints and the state of each
part. It is part of the project tree, so it is reviewed and exported with the code
(`.petard/` would not work: Review and Export leave it out). A new session, agent or
teammate resumes from the ledger and replays to the last checkpoint. Today the live IR
and breakpoint specs do not survive a restart; this needs them persisted per project.

## Build page and Builder agent

- **Build page**, a new page in the left nav with three linked views of one project:
  - **Blueprint:** intent -> capabilities -> contracts, with a health bar per
    capability, so large projects stay readable.
  - **Machine:** the running program as parts (stub, grown live, real), with
    **Take me there** to replay to a part's checkpoint and open Memory and Console.
  - **Timeline:** contracts added, parts swapped, milestones, decisions, with contracts
    passing over time.
- **Builder**, a new multi-agent role: drafts the blueprint from a one-sentence intent,
  plans the build order, owns contracts and `project`, and sends "Show me" links that
  open the Build page at the relevant state (they only select and replay).

## Also in scope

- **Assembly** kernels inside C and Rust projects (GNU `as`, x86-64), C version first.
- **Measurement:** an advantage-suite experiment comparing create mode with a file
  agent on the same model, scoring time to first green, time to correct and turns.

## Main risks

- Becoming a generic IDE: keep to the six domains.
- Code that works hot-loaded but not when linked normally: only clean-build checks
  count.
- Weak tests written by the agent: Review shows contract changes first.
- ptrace cost for very frequent stops (hot-path stubs, instruction tracing): measure
  first, then use in-target stubs or other tools where needed.

