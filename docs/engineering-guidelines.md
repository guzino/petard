# Petard engineering guidelines

Apply to all petard code, commits, PRs, and docs. Open-source quality: clear, boring, reviewable.

## Encoding and text (no mojibake)

- Source, docs, commit messages, PR titles/bodies: **UTF-8 only**. No Windows-1252 / CP437 / smart paste from Word/Outlook.
- Prefer **ASCII** in identifiers, CLI flags, and commit subjects. Use UTF-8 elsewhere only when needed (e.g. user-facing prose) and verify it renders as real characters, never U+FFFD replacement glyphs or `?`.
- On Windows: set `git config core.quotepath false`; avoid piping UTF-8 through tools that re-encode. If a terminal mangles output, fix the file with an editor that saves UTF-8 (no BOM unless required).
- Do not copy emoji or fancy dashes into commit/PR text if the host encoding is unreliable; use plain `-` and ASCII quotes.

## Commits and PRs

- **Subject:** imperative, <=72 chars, what changed (e.g. `Fix soft-breakpoint continue past int3`).
- **Body:** short why + how verified. No filler, no AI boilerplate ("In this PR we...", "comprehensive", "robust").
- **PR description:** problem -> change -> test plan. Self-explanatory; link review findings by number if fixing them.
- One logical change per commit when practical; no drive-by renames mixed with behavior fixes.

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

Reviewers enforce this charter. Encoding corruption, vague PR text, or comment-heavy opaque naming are valid nits or blockers when they hurt reviewability.
