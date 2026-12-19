# Load-test baseline

Latency and throughput of `damd`'s read path, measured with `scripts/load/run.sh`. Use it before and after a
change that should make a request cheaper, and to check a suspected regression. The statement counts behind
these numbers are asserted in `crates/dam-api/tests/perf_budget.rs`; this file holds the wall-clock side,
which cannot be a test because it depends on the machine.

## What the script does

1. Starts its own Postgres (`pgvector/pgvector:pg17`, server defaults apart from `max_connections=200`) on a
   free loopback port.
2. Builds `damd` and `damctl` (`--profile release` unless `PROFILE` says otherwise) and runs `damctl migrate`.
3. For each of `TENANTS` tenants: `damctl provision-tenant`, `damctl issue-key --admin`, then
   `scripts/load/seed.sql`, which inserts `ASSETS` assets with metadata, a placement and a thumbnail
   derivative each, using `generate_series`, and `damctl reindex`.
4. Starts `damd` on a free port, with storage pointed at a closed port. Delivery signs presigned URLs locally,
   so nothing measured here talks to an object store.
5. Runs [oha](https://github.com/hatoo/oha) against six scenarios for `DURATION` each. For an authenticated
   scenario it runs one oha per tenant at the same time, each with that tenant's key and
   `CONCURRENCY / TENANTS` connections, so tenants are mixed the way they are in production.
6. Prints a table and removes the container and its working directory.

It never targets a server it did not start. There is no flag to point it at the dev stack or anything else.

| Scenario | Request |
|---|---|
| `grid` | `GET /assets?limit=60` (the grid's first page) |
| `deep_page` | `GET /assets?limit=60&offset=ASSETS-60` (the last page) |
| `search` | `GET /search?q=harbour&limit=60`, which half the library matches |
| `facets` | `GET /search/facets?q=` (the rail beside the grid) |
| `detail` | `GET /assets/{id}` over 1,000 random ids per tenant |
| `thumbnail` | `GET /d/{token}` over the thumbnail URLs from each tenant's first four grid pages, without following the redirect |

## Running it

Needs Docker, and `oha`, `psql`, `jq`, `curl` and the Rust toolchain on `PATH`. All but Docker and `jq` come from
`.mise.toml` (`mise install` adds `oha`). `jq` ships with macOS 15 and most Linux distributions.

```sh
mise exec -- scripts/load/run.sh                                   # 4 tenants x 10,000 assets, 30 s, 32 connections
TENANTS=8 ASSETS=100000 DURATION=60s CONCURRENCY=64 mise exec -- scripts/load/run.sh
KEEP=1 mise exec -- scripts/load/run.sh                            # keep the container and damd.log afterwards
```

A release build of `damd` needs several GB of free disk under `target/`. `PROFILE=dev` reuses the debug build
and is fine for checking that the script works, but it measures a debug binary: never record those numbers here.

Close other heavy work on the machine first, and run each configuration twice. Treat a difference under about
10% between two runs as noise.

## Reading the output

```
scenario          rps    p50_ms    p95_ms    p99_ms       ok
grid              580       6.7       8.8      10.7     100%
```

- `rps` is the sum over the scenario's oha processes.
- `p50_ms`, `p95_ms`, `p99_ms` are the worst tenant's, because separate histograms cannot be merged exactly
  and an upper bound is the honest summary of several.
- `ok` is the share of responses that were 2xx, or 302 for `thumbnail`. Anything below 100% is a finding:
  look in `damd.log` (`KEEP=1`). A pool `acquire_timeout` there is the connection deadlock described in
  AGENTS.md under Queries.

## Baseline

Fill in one row per scenario per run. Record the commit, the machine and the exact command, so a later run can
be compared like for like. A number without them cannot be compared with anything.

| Date | Commit | Machine | Command | Scenario | RPS | p50 ms | p95 ms | p99 ms | ok |
|---|---|---|---|---|---|---|---|---|---|
| | | | | grid | | | | | |
| | | | | deep_page | | | | | |
| | | | | search | | | | | |
| | | | | facets | | | | | |
| | | | | detail | | | | | |
| | | | | thumbnail | | | | | |

No release-build baseline has been recorded yet.

## Comparing a change

Run the same command on `main` and on the branch, on the same machine, one after the other. Flag p95 up by more
than 20% or RPS down by more than 10%, rerun once to rule out noise, and put both tables in the PR.
