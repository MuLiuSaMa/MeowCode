## What does this PR do?

<!-- One sentence about the problem and the change. Unrelated refactors belong in a separate PR. -->

## Related issue

<!-- Closes #123. Write "None" if there is no issue. -->

## Verification

- [ ] `pnpm lint`
- [ ] `pnpm build:agent`
- [ ] `pnpm --filter @meowcode/desktop typecheck`
- [ ] `pnpm test`
- [ ] Rust changes: `cargo fmt --all --check --manifest-path meowcode-rs/Cargo.toml`
- [ ] Rust changes: `cargo clippy --workspace --all-targets --manifest-path meowcode-rs/Cargo.toml -- -D warnings`
- [ ] Rust changes: `cargo test -p meow-server -p meow-core -p meow-git`

## UI changes

<!-- Attach before/after screenshots for UI changes. Write "None" for backend/docs-only changes. -->

## Checklist

- [ ] No secrets, real session data, personal paths, or large binaries are included
- [ ] Behavior or interface changes are reflected in README / ARCHITECTURE (if applicable)
- [ ] Bug fix PRs include a regression test that reproduces the issue (if applicable)
