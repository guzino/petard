## Summary

<!-- Problem -> change. One concern per PR. -->

Fixes #

## Test evidence

<!-- See CONTRIBUTING.md and docs/engineering-guidelines.md. Paste short output; longer logs as a gist or under docs/evidence/. -->

- [ ] Bug fix: a test that fails before the change and passes after it (show both)
- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy -p petard-control -p petard-host -p petard-ui --all-targets -- -D warnings`
- [ ] `cargo test -p petard-host -p petard-ui` and `cargo test -p petard-control` (Linux / Docker)
- [ ] Relevant `examples/smoke_*.py` scripts against `docker compose up --build`
- [ ] UI change: screenshots attached
- [ ] Docs-only change: no tests needed

## Security review

- [ ] Touches human-only routes (approve, reject, constraints, snapshot restore, Export, model settings, the GitHub read token, signing)
- [ ] Touches the sandbox boundary (seccomp, compose, entrypoint, environment or secret handling, published ports, `/review` or `/workspace` permissions)

If either box is checked, say what changed and ask for a security review. See SECURITY.md and docs/isolation.md.

## Checklist

- [ ] Every commit subject starts with the role prefix, e.g. `[Petard Software Engineer] ...`, and is UTF-8 with no control bytes
- [ ] The product is called **Petard** everywhere
- [ ] No secrets, `.env` values or tokens in the diff, logs or screenshots
