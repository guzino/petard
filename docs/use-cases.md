# Petard use cases

Petard is for engineering work where an agent has to inspect or change a live process, and a person still has to review exactly what changed. The agent owns the debugger and process control inside an isolated sandbox. The person reviews projected source diffs that carry their provenance, runtime evidence and test results.

## Target domains

| Domain | What Petard gives the agent | What a file-only agent has instead |
|---|---|---|
| **Systems and low-level code** (kernels, drivers, runtimes, compilers, databases) | These bugs are often about memory layout, pointers, races or unexpected runtime values. The agent sets breakpoints, reads memory, patches live state, and then promotes the fix to source. | Logs and source, and a rebuild after each guess. |
| **Security-sensitive or memory-unsafe code** | The agent examines the real heap and stack, verifies exploit conditions, and proposes a minimal patch with its provenance. | No view of the real process, so its claims are hard to check. |
| **Hard-to-reproduce or state-dependent bugs** | The process stays under debugger control across steps, instead of an edit, rebuild and retry loop. | Runtime state is lost between runs. |
| **Regulated or high-accountability environments** (finance, medical, aerospace tooling, defense) | Every change arrives as a projected diff with evidence and provenance. The sandbox limits what the agent can reach. | Edits that are hard to audit. |
| **Performance and concurrency debugging** | The agent stops at the moment that matters, inspects shared state, and tests a hypothesis in memory before it changes source. | Terminal output and static analysis. |
| **Binary and reverse-engineering work** | The agent controls the process and correlates runtime behavior with projected source or the Semantic IR. | No way to attach to a live process. |

## When live control matters

- **A wrong guess is expensive:** a production incident, a security fix, a long rebuild. An agent that checks live process state before it proposes a source change saves rebuild cycles.
- **The change must be auditable.** Reviewers and auditors need the projected diff with its provenance and evidence, not a chat log of tool calls.
- **The agent must be allowed to be intrusive.** The sandbox (a container or a microVM) lets a team give the agent memory writes and debugger rights without exposing the host.
- **The bug is not visible in the source.** Corrupted structures, stale state, races and off-by-one memory errors are the cases where owning the debugger changes the outcome.

## What Petard is not

Petard is not a general-purpose AI editor. Its desktop app is built around the Semantic IR Graph, the Debugger Console, Projected Diffs and Human Review, and the human-only approval and constraint controls. A feature belongs in Petard when it does better than a file-centric IDE or coding agent for one of the domains above.
