---
name: perf-check
description: Use when a change adds or edits a SQL query, a route, a job, or Tantivy code, or when someone says a page or endpoint is slow. Runs EXPLAIN ANALYZE on the changed queries against a seeded tenant and checks the statements-per-request budgets.
---

# perf-check

The audit of 2026-12-18 found the expensive things were all invisible in a small dev library: a window count that
costs 0.33 ms on 5,000 rows becomes 0.5 s per page at 100,000, and about 8 auth statements per request only matter
under concurrency. Check on a library big enough to show it.

## 1. Find what changed

```sh
git diff origin/main --stat
git diff origin/main -- 'crates/**/*.rs' 'migrations/**' | grep -nE 'sqlx::query|push\("|OFFSET|OVER \('
```

List every new or edited SQL string. Queries built with `QueryBuilder` (see `crates/dam-db/src/assets.rs`) are
assembled at runtime; print the final SQL, do not read the template.

## 2. Seed a tenant that is big enough

Use at least 5,000 assets, and 50,000 if the query is on the browse, search or facet path. `mise run dev:seed`
makes an empty tenant (`acme`); fill it with `damctl import` (JSON lines on stdin, `transfer` streams files from a
folder) or the load-test fixture from the `load-test` skill. Say in your report how many rows each table had. A plan
over 50 rows tells you nothing.

## 3. EXPLAIN against the tenant schema

Tenant tables live in `t_<slug>`, so set the path first and stay read-only:

```sh
psql "$DATABASE_URL" <<'SQL'
BEGIN READ ONLY;
SET LOCAL search_path = t_acme, extensions, public;
EXPLAIN (ANALYZE, BUFFERS) <the query, with real values for $1, $2>;
ROLLBACK;
SQL
```

`DATABASE_URL` is set by `.mise.toml` for the dev stack; its default `search_path` points at `tenant_template`, so
the `SET LOCAL` is not optional.

Read the plan for:

- `Seq Scan` on a table over a few thousand rows with a selective filter. Add an index in a new
  `migrations/tenant/NNNN_*.sql` or write down why not.
- `WindowAgg` under a `Limit`. `count(*) OVER ()` makes every matching row run before the limit (AGENTS.md).
- `loops=` in the thousands on a nested loop or LATERAL: the work scales with the library, not the page.
- Sort nodes with `Sort Method: external merge`: no index serves the `ORDER BY`.
- Compare `Execution Time` at 5,000 and at 50,000 rows. Roughly linear growth on a paged query is the finding.

Control-plane queries (`dam_global.jobs`, `tenants`, `api_keys`) run the same way without the `search_path` line.

## 4. Statement counts

`crates/dam-api/tests/perf_budget.rs` is where per-request statement budgets are asserted. It is being added in
parallel with this skill; if the file is not in your tree yet, count by hand by running the route once with
`log_statement = 'all'` on the dev Postgres and counting what one request prints. A new route should state its count,
and a list route should not add statements per row. Do not read the internals of the budget test from this
skill; open it.

If you changed a hot path that has a benchmark in `benches/` (also being added), run it before and after and
include both numbers.

## 5. Report

Put in the PR description: the query, the plan's top-line time and row counts at both sizes, the index added or the
sentence on why none, and the statement count. If you could not seed a realistic size, say so.
