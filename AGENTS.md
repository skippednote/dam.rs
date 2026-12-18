# Working in dam.rs

Rust workspace (Postgres schema-per-tenant, S3, Tantivy, a job worker) plus a Svelte app in `web/` and a Drupal
connector in `integrations/drupal/`. [CONTRIBUTING.md](CONTRIBUTING.md) is the human version of setup and review;
[ARCHITECTURE.md](ARCHITECTURE.md) is the design; [DECISIONS.md](DECISIONS.md) is why. This file is the rules that
have already been broken once. Each one names the place it was broken so you can see what it looks like.

Line numbers are as of the 2026-12-18 audit and will drift. Search for the symbol if the line is gone.

## Build and test

Tools come from mise (rust, node, pnpm, libvips, ffmpeg, pg client). Do not use an `apt` or brew libvips; the media
tests assert loader support and fail on a different build.

```sh
mise install
mise run up            # Postgres + SeaweedFS in Docker (docker/compose.dev.yml)
mise run check         # fmt, clippy -D warnings, cargo test --all-features. Starts its own Postgres container.
mise run check:deny    # cargo deny: advisories, bans, licenses, sources
mise run check:web     # svelte-check, eslint, vitest (browser mode), playwright + axe
mise run check:all     # what CI runs
mise run openapi       # after any route or schema change: rewrites openapi.json and web/src/lib/api/schema.d.ts
```

- **Docker must be running.** 118 of 166 Rust test files start Postgres and SeaweedFS through testcontainers
  (`crates/dam-db/src/testing.rs`). Without Docker most of the workspace fails; that is not a flake.
- **Disk.** `target/` reaches 14 GB and there are about 166 test binaries. A full `cargo test --workspace` on a
  nearly full disk fails with ENOSPC and can take Docker and the dev Postgres down with it. Check `df -h` first and
  prefer `cargo test -p <crate> --test <file>` while iterating.
- **Run the real thing.** `mise run dev:seed`, then `dev:api`, `dev:worker`, `dev:web`. The worker is required;
  without it uploads never become assets. Types passing is not verification.
- Env config uses `DAMRS_<SECTION>__<FIELD>` and denies unknown fields, so a misspelt name fails at startup.
- Worktrees: `clove new <branch> --base origin/main`, never `git worktree add`.

Where things live:

| Path | What |
|---|---|
| `crates/dam-api` | axum routes, one module per surface; auth in `caller.rs` |
| `crates/dam-db` | every tenant-scoped query, `TenantConn` (`tenant_conn.rs`), the job queue (`jobs.rs`), migration runner (`migrate.rs`) |
| `crates/dam-pipeline` | worker loop and job dispatch (`worker.rs`), derive, similarity, enrich, bulk |
| `crates/dam-search` | per-tenant Tantivy pool (`pool.rs`), reindex |
| `crates/dam-store`, `dam-media`, `dam-ai`, `dam-backup` | S3, vips/ffmpeg/C2PA, model clients, per-tenant dumps |
| `bins/damd`, `bins/dam-worker`, `bins/damctl` | the API, the worker, the admin CLI (`damctl --help`) |
| `migrations/global`, `migrations/tenant` | control plane, and the schema applied to every `t_<slug>` |
| `docs/runbooks/` | what to do when an alert fires |
| `.claude/skills/` | `perf-check`, `load-test`, `tenant-migration`, `dep-update`, `incident` |

## Invariants

### Authorisation

**Every route authorises, as its first act.** Today that is a function call,
`caller::authorize(&state.global, &headers, Action::X)` (`crates/dam-api/src/caller.rs:125`), repeated at 174 call
sites. A handler that forgets it is open, and nothing structural catches that. When you add a route, copy the call
from a neighbour and add a test that an unauthenticated and an under-privileged request are refused. Public
routes (`/d/{token}`, `/share/{token}`, `/portal/{key}`) are the only exception and each verifies its own token.
The intended end state is a typed extractor (`Authorized<A>`) that makes an unauthorised handler impossible to
write. If you touch several routes in one module, moving them to it is welcome; do not invent a second pattern.

### Memory

**Never read a whole object into memory.** `store.get(..).await?.into_bytes(..)` in `derive.rs:164` and `:397`
loads an original (a multi-GB video, a large TIFF) into a `Vec`, then copies it again per rendition. The same shape is
in the scan path. Ingest is the model to copy: ranged reads and streaming. Stream to a temp file once and pass the
path. Bound anything buffered by a constant, not by the input.

### Blocking work

**CPU-bound, file-bound and Tantivy work goes in `spawn_blocking`.** A blocking call on a Tokio worker thread stalls
every request on it. Broken at `crates/dam-api/src/search.rs:250` (`open.reload()` and the search that follows run
on the runtime) and in the worker's index commit (`guard.commit()` and `IndexPool::release`, which calls
`wait_merging_threads`). The good example is `shares.rs:895`, which moves argon2 off the runtime and holds no
connection while it runs. Image decode, hashing and zip belong here too.

### Queries

- **No `count(*) OVER ()` and no `OFFSET` on a hot path.** `crates/dam-db/src/assets.rs:164` and `:251` run a window
  count on every grid page; it forces every matching row through a LATERAL join before `LIMIT` applies. Measured on
  4,980 assets: 26.7 ms with it, 0.33 ms without. Infinite scroll makes that quadratic. Use keyset (cursor) paging,
  and get a total from a separate cached or estimated count if the UI needs one. `OFFSET` on `/assets` is also
  uncapped (`assets.rs:181`).
- **A new query ships with an index, or a sentence saying why it needs none.** Put it in the PR, and show the
  `EXPLAIN (ANALYZE, BUFFERS)` against a seeded tenant (`/perf-check`). Tenant tables are created by
  `migrations/tenant`, so an index is a new numbered migration that every tenant gets.
- **Know your statement count.** An authenticated request costs about 8 round trips before the handler runs
  (`caller.rs:125-160`: key lookup, members, `TenantConn::begin` which is 3, members again, roles, commit), and the
  handler then opens a second `TenantConn`. A thumbnail costs about 7 more. Budget: a read route should not add
  statements per row returned (N+1), and a new route states its count in the PR. `crates/dam-api/tests/perf_budget.rs`
  is where those budgets are asserted (being added; check it exists before relying on it).
- **Do not hold one pooled connection while acquiring another.** `authorize_as` holds a `TenantConn` and then calls
  `grants_for`, which takes a second connection from the same 16-connection pool. 16 concurrent requests can each
  hold one and wait for another until `acquire_timeout` (10 s). Read what you need before `TenantConn::begin`.

### Observability

**Tenant goes on spans, never on metric labels.** `tenant_id` is an opaque uuid and `crates/dam-telemetry/src/lib.rs:10`
promises it on every span, but nothing sets it. Record it on the request span after `authorize` and on each job
span. Prometheus labels stay `{method, route, class}` and `{kind, state}`; a tenant label is 1,000 series per metric.
Per-tenant views belong in `dam_global` rollups (`tenant_usage_daily`). Never put tenant data (names, filenames,
values) on a span.

### Jobs

- **Jobs must be idempotent.** A lease expiry hands a job to another worker while the first may still be running
  (`reclaim_expired`, `crates/dam-db/src/jobs.rs`). Re-running must not duplicate an asset, an index entry, a
  webhook or an AI charge. Use `dedupe_key` for enqueue and check-then-write for effects.
- **Renew leases for anything longer than the lease.** `LEASE` is 120 s (`worker.rs:77`). The worker claims 4
  (`worker.rs:189`) and runs them one after another, and only the bulk executor heartbeats (`worker.rs:672`). A slow
  derive lets jobs 2-4 expire in memory, and they run a second time on another worker. AI calls time out at 300 s,
  longer than the lease. A new long-running job calls `jobs::heartbeat` every LEASE/3.
- **Classify errors.** Transient (retry with backoff) versus permanent (go dead or finish). A job that returns
  `Transient` for "this can never succeed" burns 5 attempts and dead-letters: `similarity.rs:56-61` does this for any
  asset with no proxy (audio, documents).

### Process

- **A fix ships with a test that fails first.** Write it, watch it fail for the reason the bug exists, then fix it.
  Assert the property, not the implementation (CONTRIBUTING.md). The audit found the non-image derive path, lease
  expiry under serial processing, and tiering without a proxy all untested; those are why they were bugs for months.
- **Docs must match the code.** TASKS.md, GAPS.md and NEEDS-REVIEW.md had work marked done or addressed that was
  schema-only or library-only. Do not tick a task unless the feature is reachable from the API or a job. If it is
  a library plus tests, write "library only, not wired" in the task. If you change behaviour a doc describes, change
  the doc in the same commit. ARCHITECTURE.md section 5.5 still claims compile-time checked queries; there are none.
- **Comments say why.** Narrative history ("the first version did X") goes in DECISIONS.md or the commit message.
- **One logical change per commit and PR.** Reuse before adding a dependency; a new one needs a reason in the PR.

## Things that look right and are not

- `/health` returns 200 when Postgres is down. Use `/ready`.
- `damctl restore-drill` is the only restore command. There is no `damctl restore`. See `docs/runbooks/restore-from-backup.md`.
- The Tantivy index is a local directory (`DAMRS_SEARCH__INDEX_ROOT`). Two hosts do not share it.
- `main` and `dev-combined` differ; check which one your clone started from before assuming a fix is present.
