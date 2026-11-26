# Petard engineering guidelines

Apply to all petard code, commits, PRs, and docs. Open-source quality: clear, boring, reviewable.

## Encoding and text (no mojibake / no control chars)

- Source, docs, commit messages, PR titles/bodies: **UTF-8 only**. No Windows-1252 / CP437 / smart paste from Word/Outlook.
- Prefer **ASCII** in identifiers, CLI flags, and commit subjects. Use UTF-8 elsewhere only when needed (e.g. user-facing prose) and verify it renders as real characters, never U+FFFD replacement glyphs or `?`.
- **Never embed raw bytes in prose.** Bytes such as int3 (`0xCC`), BEL (`0x07`), or NUL must be written as hex / `0xCC` / `int3`, never pasted as binary into GitHub comments (that shows as `^G`, `^@`, or fake `@user` mentions).
- Before posting or PATCHing a GitHub comment, scan the body for control characters (U+0000-U+001F except newline/tab) and reject/rewrite if any remain.
- On Windows: set `git config core.quotepath false`; avoid piping UTF-8 through tools that re-encode. If a terminal mangles output, fix the file with an editor that saves UTF-8 (no BOM unless required).
- Do not copy emoji or fancy dashes into commit/PR text if the host encoding is unreliable; use plain `-` and ASCII quotes.

## Commits and PRs

- **Agent attribution (required):** Every commit subject and every GitHub PR comment (review, inline, or top-level) starts with the agent role in brackets, then the rest of the text.
  - Implementer: `[Petard Software Engineer] Fix soft-breakpoint continue past int3`
  - Reviewer: `[Petard PR reviewer] Request changes: soft-BP continue re-traps`
  - Other agents: use their Cursor display name the same way, e.g. `[Petard ...] ...`
- **Subject:** after the prefix, imperative, keep the whole line readable (aim <=72 chars total when possible).
- **Body:** short why + how verified. No filler, no AI boilerplate ("In this PR we...", "comprehensive", "robust").
- **PR description:** problem -> change -> test plan. Self-explanatory; link review findings by number if fixing them. Opening line of description may omit the prefix if the PR author metadata is clear; all *comments* still use the prefix.
- One logical change per commit when practical; no drive-by renames mixed with behavior fixes.

## Agent-to-agent on GitHub

- When implementer and reviewer need to talk, use **PR comments** on the relevant petard PR (not only Project chat).
- Every comment starts with `[Petard Software Engineer]` or `[Petard PR reviewer]`.
- Keep threads short: finding -> response -> verified. No substance-free pings.

### Screenshots and logs (standard as the project grows)

- Prefer **evidence on the PR**: attach screenshots and paste or attach logs when a finding or fix needs proof (smoke failure, UI, Docker, MCP).
- Screenshots: PNG/JPEG via GitHub comment drag-drop or `gh` upload; short caption with agent prefix; redact secrets.
- Logs: fenced code blocks for short snippets (<=~80 lines); longer logs as a gist or committed under `review/` / `docs/evidence/` with a PR link. Strip BEL/NUL and other control bytes; use hex for binary.
- Name evidence clearly (`smoke_phase1_after_relaunch.log`, `mcp-tools-list.png`).
- Do not dump huge terminal scrolls into chat only — put the durable copy on GitHub.

### Review threads

- Reviewer resolves GitHub comment threads that are fixed after re-check.
- For skipped or deferred findings, reviewer posts a clear PR comment (with agent prefix) stating what was skipped and why.

### UI tester bugs

- **Petard UI tester** files defects as GitHub **issues** on `guzino/petard` (`gh issue create`), never as PRs.
- Issue title and body start with `[Petard UI tester]`. Attach or link screenshots/gists; optional one-line comment on a related PR with the issue URL only.
- Software Engineer opens fix PRs that reference `Fixes #N` / `Closes #N`.

## Code style: self-explanatory, minimal comments

- **Names over comments.** Types, functions, modules, and variables should make intent obvious. If you need a comment to explain what, rename instead.
- Comments only for non-obvious *why* (invariant, protocol quirk, safety). Delete narrating comments (`// increment i`).
- Prefer small pure functions and explicit error returns over cleverness.
- Match existing module layout; no unused code, TODO spam, or commented-out blocks in merges.
- Public MCP/tool surfaces: stable names, documented schemas in `docs/`, behavior matches names.

## Structure and cleanliness

- Keep Phase 0 surface minimal; no premature abstraction.
- Isolation and safety choices belong in code + short README notes, not essays in-source.
- Tests or a smoke script for every debugger behavior you claim works.
- Diffs should be easy to read: consistent formatting, no unrelated whitespace churn.

## Reviewer expectations

Reviewers enforce this charter and [reviewer-charter.md](reviewer-charter.md). Encoding corruption, control-byte leakage in comments, vague PR text, or comment-heavy opaque naming are valid nits or blockers when they hurt reviewability.
