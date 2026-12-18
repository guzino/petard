# Petard engineering guidelines

These rules apply to all Petard code, commits, pull requests and docs.

## Encoding and text

- Write source, docs, commit messages and PR titles and bodies in UTF-8. Do not paste Windows-1252 or CP437 text, or "smart" text from a word processor.
- Use ASCII in identifiers, CLI flags and commit subjects. Use other UTF-8 characters only where prose needs them, and check that they render, not as U+FFFD or `?`.
- Write bytes as hex or by name: `0xCC` or `int3`, `0x07`, NUL. Never paste a raw byte into a comment or a PR. GitHub shows BEL as `^G` and NUL as `^@`, and a stray byte can turn text into an `@` mention.
- Before you post or edit a GitHub comment, scan the body for control characters (U+0000 to U+001F, except tab and newline) and remove them.
- On Windows, set `git config core.quotepath false`, and do not pipe UTF-8 through tools that re-encode it. Save files as UTF-8 without a BOM.
- In commit and PR text, use a plain `-` and straight quotes.

## Commits and PRs

- **Role prefix.** Every commit subject and every PR comment (review, inline or top-level) starts with the author's role in brackets:
  - implementer: `[Petard Software Engineer] Fix soft-breakpoint continue past int3`;
  - reviewer: `[Petard PR reviewer] Request changes: soft-breakpoint continue re-traps`.
- **Subject.** After the prefix, use the imperative mood. Keep the line to about 72 characters when you can.
- **Body.** Say why the change is needed and how you verified it.
- **PR description.** Problem, change, test plan. Link the review findings it fixes by number. The description may leave out the prefix; every comment keeps it.
- Make one logical change per commit. Do not mix renames with behavior fixes.

## Discussion on GitHub

- Implementer and reviewer talk in comments on the PR.
- Keep threads short: finding, response, verified.
- The reviewer resolves a thread once the fix is checked. For a finding that is skipped or deferred, the reviewer says in a comment what was skipped and why.
- A tester files a defect as a GitHub issue, not as a PR. A fix PR references it with `Fixes #N`.

### Screenshots and logs

- Put evidence on the PR: screenshots and logs for a finding or a fix that needs proof, such as a smoke failure, a UI change, Docker or MCP.
- Attach screenshots as PNG or JPEG, with a short caption. Redact secrets.
- Paste a short log (up to about 80 lines) in a fenced code block. Put a longer one in a gist, or commit it under `docs/evidence/` and link it. Strip BEL, NUL and other control bytes, and write binary as hex.
- Give evidence files descriptive names, such as `smoke_phase1_after_relaunch.log` or `mcp-tools-list.png`.

## Code style

- Make names carry the intent. If a comment is needed to say what code does, rename instead.
- Comment only the non-obvious why: an invariant, a protocol quirk, a security reason.
- Prefer small pure functions and explicit error returns.
- Follow the existing module layout. Merge no unused code, TODO lists or commented-out blocks.
- MCP tools and HTTP routes keep stable names, their schemas are documented in `docs/`, and their behavior matches their names.

## Structure

- Add no abstraction before a second caller needs it.
- Keep isolation and safety decisions in code, with a short note in the docs.
- Back every debugger behavior you claim with a test or a smoke script.
- Keep diffs readable: consistent formatting, no unrelated whitespace changes.

## Review

Reviewers enforce these guidelines. Encoding damage, control bytes in comments, vague PR text and opaque names that need comments are valid review findings when they make the change harder to review.
