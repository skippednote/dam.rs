---
name: load-test
description: Use to measure API throughput and latency under load, before and after a performance change, or to check a suspected regression. Runs oha against a seeded multi-tenant fixture and compares with the baseline in docs/perf/baseline.md.
---

# load-test

Single-tenant, empty-library numbers hide the problems this system has: the auth cost per request, per-tenant
`search_path` statements, pool exhaustion (16 connections by default), and one tenant's backlog starving others.
Test with several tenants and a realistic library.

## Prerequisites

- `oha` (HTTP load generator). It is not pinned in `.mise.toml`; install it with `mise use -g oha` or
  `cargo install oha`, and say so in your report. Adding it to the repo's tool list is a separate change.
- The stack from `mise run up`, with `damd` and `dam-worker` built in release mode:
  `cargo build --release -p damd -p dam-worker`. A debug build measures the compiler, not the system.
- `docs/perf/baseline.md`, the recorded numbers to compare with. It is being added in parallel. If it is missing,
  your run becomes the baseline: write it there with the machine, commit, data size and exact commands.

## Fixture

At least 5 tenants. Heavy ones with 50,000 assets, the rest with 500, so fairness and cross-tenant effects show.

```sh
for t in t1 t2 t3 t4 t5; do
  cargo run -q -p damctl -- provision-tenant --slug "$t" --name "$t"
  cargo run -q -p damctl -- issue-key --tenant "$t" --email "$t@example.com" --admin   # prints once; keep it in a shell variable, not a file
done
```

Fill them with `damctl import` (see `damctl import --help`) or the seeding script from the perf harness if one has
been added. Wait for the worker to drain: `curl -H "Authorization: Bearer $METRICS_TOKEN" localhost:8080/metrics | grep damrs_jobs`
(needs `server.metrics_token`) until `queued` and `running` are 0 for `derive`, `index` and `similarity`.

Never put an API key in a command that is logged, a committed file, or a PR description.

## Run

Always warm up first, and always the same request mix. Defaults: 60 s, 32 connections.

```sh
oha -z 60s -c 32 --no-tui -H "Authorization: Bearer $KEY1" "http://localhost:8080/assets?limit=60"
oha -z 60s -c 32 --no-tui -H "Authorization: Bearer $KEY1" "http://localhost:8080/search?q=logo"
```

Check the real paths and parameters in `openapi.json` rather than trusting the two lines above. Cover at least:
the asset grid, a search, a facet call, a thumbnail, and a deep page (large offset), because the O(n) cost is on
the deep page. Run each against the big tenant and against a small one at the same time to see interference.

Record p50, p95, p99, requests/sec and the error rate. Capture `/metrics` before and after and watch the
`damrs_http_request_duration_seconds` route you hit. Watch Postgres connection use:
`SELECT count(*), state FROM pg_stat_activity GROUP BY state;`.

## Compare

Against `docs/perf/baseline.md` for the same fixture and machine. Flag:

- p95 up by more than 20 percent, or throughput down by more than 10 percent. Rerun once to rule out noise.
- Any 5xx, and any `acquire_timeout` error in the `damd` log: that is the pool deadlock in `caller.rs`.
- A non-zero `damrs_jobs{state="dead"}` that was not there before.

Report numbers with the commit hash, machine and fixture size. Do not tune the fixture to make a number pass.
