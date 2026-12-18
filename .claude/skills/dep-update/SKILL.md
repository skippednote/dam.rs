---
name: dep-update
description: Use when cargo deny or pnpm audit reports advisories, when Dependabot opens a PR, or when asked to update Rust, npm, Docker or PHP dependencies. Triage rules (upgrade now, plan, leave, ignore with a date) and one logical update per PR.
---

# dep-update

`cargo deny check advisories` is the CI gate (`mise run check:deny`). A newly published advisory turns every PR red,
so triage promptly. The 2026-12-18 audit found it already failing on main: `Cargo.lock` had not moved since
August to October. Dependabot (`.github/dependabot.yml`) is monthly, grouped, minor and patch only, and covers
cargo, npm and github-actions. It never opens majors and does not cover docker, terraform or composer.

## Find the problems

```sh
mise run check:deny                         # advisories, bans, licenses, sources
cargo deny check advisories 2>&1 | less     # which crate, which advisory, which version fixes it
cargo update --dry-run                      # what a plain update would move, nothing written
cd web && pnpm audit && pnpm audit --prod && pnpm outdated
```

Use `cargo tree -i <crate>` to see who pulls a vulnerable crate in, and whether we reach the vulnerable code.

## Decide, per advisory

1. **Upgrade now.** Reachable on a production path (network input, auth, parsing untrusted files, TLS), or critical or
   high with a fix available, or it is red in CI. Includes anything in `pnpm audit --prod`, because `web/` ships as
   adapter-node and its runtime dependencies are exposed.
2. **Plan.** A fix exists but needs a major bump or code changes (for example SvelteKit 2 to 3, vitest 5,
   TypeScript 7, adapter-node 6). Open a tracking task in TASKS.md with the advisory id and a date; do not bundle it
   with routine updates.
3. **Leave.** Dev-tooling only (build or test time, never in the shipped image or on a developer-only dev server
   that is not exposed), low severity, no fix yet. Note it in the PR. Re-check it on the next monthly pass.
4. **Ignore with a date.** Only when there is no safe upgrade and you can say why we are not exposed. Add it to
   `deny.toml` `ignore` with the advisory id, a reason, the review date and what would end it, exactly like the existing
   entries (`RUSTSEC-2023-0071` is the model). An undated or reasonless ignore is a rejected PR. Never raise a global
   severity threshold.

## Making the change

- **One logical update per PR.** A security fix, a grouped routine bump, and a major upgrade are three PRs. Mixed
  ones cannot be reverted cleanly.
- Rust: `cargo update -p <crate>` for one crate, plain `cargo update` for the routine pass. Run `mise run check`
  (the suites hit real Postgres and S3) and `mise run check:deny`. If a major bump changes API, say what you changed.
- Web: `pnpm update <pkg>` in `web/`, then `mise run check:web`. A change to `openapi-typescript` or the schema means
  `mise run openapi` and a clean diff.
- Toolchain: `rust-toolchain.toml`, `.mise.toml` and the `Dockerfile` pin a Rust version separately. Change all
  three together or the shipped binary is built by a different compiler than the one that was tested.
- Unused workspace dependencies are removed, not updated.
- State in the PR what you ran and what you did not (for example, the Docker build is not in CI).
- Never `--force`, never edit `Cargo.lock` or `pnpm-lock.yaml` by hand.
