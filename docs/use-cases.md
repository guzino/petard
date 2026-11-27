# Petard: Use Cases, Market Fit, and Product Direction

## Core Advantage

Petard is built for engineering work where an agent must inspect or modify live process state, and a human must still be able to review exactly what changed. The agent owns the debugger and process control inside an isolated environment; the human reviews projected source diffs backed by provenance, runtime evidence, and test results.

## Strong Use Cases

| Use case | Why Petard fits | Why existing agents are weaker |
|---|---|---|
| **Systems / low-level code** (kernels, drivers, runtimes, compilers, databases) | Bugs are often about memory layout, pointers, races, or unexpected runtime values. The agent can set breakpoints, read memory, patch live state, and then promote the fix to source. | File-only agents mostly guess from logs or source and rebuild. |
| **Security-sensitive or memory-unsafe code** | The agent can examine actual heap and stack state, verify exploit conditions, and produce a minimal projected patch with provenance. | Hard to trust an agent that cannot inspect the real process. |
| **Hard-to-reproduce or state-dependent bugs** | The agent keeps the process under debugger control across steps instead of repeating edit -> rebuild -> hope. | Most agents lose runtime state between runs. |
| **Regulated or high-accountability environments** (finance, medical, aerospace tooling, defense) | Every change arrives as a projected diff with evidence and provenance. Isolation limits blast radius. | Black-box agent edits are difficult to audit. |
| **Performance or concurrency debugging** | The agent can stop at the right moment, inspect shared state, and test a hypothesis in memory before changing source. | Terminal output and static analysis are usually insufficient. |
| **Binary / reverse-engineering assisted work** | The agent controls the process and can correlate runtime behavior with projected source or Semantic IR. | Pure source agents cannot attach and inspect live processes. |

## Where It Can Become Necessary

- **When the cost of a wrong guess is high** (production incident, security fix, long rebuild). An agent that verifies against live process state before proposing source changes reduces expensive cycles.
- **When auditability is mandatory.** The projected source diff plus provenance and evidence trail is the artifact reviewers and compliance need. A chat log of tool calls is not enough.
- **When the agent must be allowed to be intrusive.** Isolation (container or microVM) combined with process control lets teams give the agent memory-write and debugger rights without exposing the host. That combination is rare in current tools.
- **When the bug is not visible in the source alone.** Sticky state, corrupted structures, race conditions, and off-by-one memory issues are the exact cases where debugger ownership changes the outcome.

## Product-Need Angle

The market already has strong code-generation agents. The gap is agents that can close the loop on stateful, low-level, or high-stakes problems while still producing a reviewable, evidenced change.

Petard becomes necessary when teams say:

- "We cannot let an agent edit this code unless we can see exactly what it changed and why."
- "Our bugs require looking at memory or process state; pure file agents waste too many cycles."
- "We need the agent sandboxed, yet still able to debug aggressively."

That focus is narrower than an "AI IDE for everything," and intentionally so: it addresses a concrete, underserved need across systems, security, infrastructure, binary analysis, and regulated software engineering.

## Product Direction and Destination

Petard is being built specifically for engineers working in these domains: systems and low-level infrastructure, security-sensitive and memory-unsafe codebases, hard-to-reproduce stateful and concurrency bugs, binary/reverse-engineering workflows, and regulated high-accountability environments.

Its native desktop interface (Semantic IR Graph, Debugger Console, Projected Diffs & Human Review, and explicit human-only approval/constraint controls) is designed from the ground up as an agent-native environment crafted to outperform traditional file-centric IDEs and coding agents whenever live process control, isolation, and accountable review matter.

> **Petard** - Agent-native development environment focused on process control, isolation, and accountable projection.
