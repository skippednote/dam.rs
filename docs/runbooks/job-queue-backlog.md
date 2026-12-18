# Job queue backlog, or one tenant starving the rest

Table: `dam_global.jobs` (`migrations/global/0001_control_plane.sql`). States: `queued`, `running`, `succeeded`,
`failed`, `cancelled`, `dead`. Kinds are the constants in `crates/dam-pipeline/src/worker.rs`: `finalise_upload`,
`derive`, `index`, `similarity`, `enrich`, `bulk`, `render_conversion`, `backfill_submit`, `backfill_collect`,
`tier_sweep`, `restore_poll`, `webhook_dispatch`, `usage_rollup`, `integrity_scrub`.

## Symptoms

- Uploads sit in staging, or assets have no thumbnail, or are missing from search.
- `damrs_jobs{state="queued"}` rising in `/metrics`, or `damrs_jobs{state="dead"}` non-zero (the one to alert on).
- One customer's bulk import is running and everyone else's work is slow.

## Confirm

```sql
-- Depth by kind and state (what /metrics exports)
SELECT kind, state, count(*) FROM dam_global.jobs GROUP BY 1, 2 ORDER BY 1, 2;

-- Who owns the backlog
SELECT t.slug, j.kind, count(*) AS queued, min(j.run_after) AS oldest
FROM dam_global.jobs j JOIN dam_global.tenants t ON t.id = j.tenant_id
WHERE j.state = 'queued' AND j.run_after <= now()
GROUP BY 1, 2 ORDER BY queued DESC LIMIT 20;

-- Is anything actually running, and for how long its lease has left
SELECT kind, locked_by, attempts, lease_expires_at - now() AS lease_left, tenant_id
FROM dam_global.jobs WHERE state = 'running' ORDER BY lease_expires_at;

-- Why jobs are dying
SELECT kind, left(last_error, 120) AS error, count(*)
FROM dam_global.jobs WHERE state = 'dead' GROUP BY 1, 2 ORDER BY 3 DESC;
```

Read the results:

- **No `running` rows and a growing queue**: no worker is claiming. Check the `dam-worker` process and its log
  (`claiming jobs` errors; Postgres reachable?).
- **`running` rows with `lease_left` near or below zero, repeating `attempts`**: jobs outlive their 120 s lease and
  are being re-run by another worker (`reclaim_expired`). The worker claims 4 and runs them serially, with no
  heartbeat except for bulk; a slow derive expires the other three. Log line: "expired leases returned to the queue".
- **One tenant with most of `queued`**: expected for an import. Claim already round-robins across tenants
  (`row_number() OVER (PARTITION BY tenant_id ...)` in `crates/dam-db/src/jobs.rs`) and reserves a quarter of each
  batch for background priorities, so other tenants should still get slots. If they do not, check priorities:
  `SELECT priority, kind, count(*) FROM dam_global.jobs WHERE state='queued' GROUP BY 1,2 ORDER BY 1;`.
- **Dead `similarity` or `enrich` for audio, documents or video**: no proxy exists to read, `Transient` is returned
  and the job exhausts 5 attempts. Noise rather than failure; see follow-up.
- **Dead `index` with `LockBusy`**: see `tantivy-lockbusy-or-corruption.md`.

## Mitigate

1. **Capacity**: run more `dam-worker` processes. Each takes its own worker id. They share the index directory, so on one
   host only (see the Tantivy runbook).
2. **Find a poison job** (kills or stalls the worker every time): the one with the highest `attempts` and
   `last_error LIKE 'lease expired%'` (the text is only set when no earlier error was recorded, so also look at the
   highest `attempts` among `running` rows). Cancel it so it stops being retried:
   ```sql
   UPDATE dam_global.jobs SET state = 'cancelled', finished_at = now(), updated_at = now(), last_error = 'cancelled by operator'
   WHERE id = '<job id>' AND state IN ('queued', 'running');
   ```
3. **Slow a hog**: there is no per-tenant throttle command. Do not suspend the tenant to stop its jobs: the worker
   only resolves active tenants (`tenant_slug`), so its jobs would fail and, with backoff of 2, 4, 8, 16 seconds, reach
   `dead` within a minute. Fairness already protects other tenants; wait, or add workers. To cap a tenant's
   intake, `damctl quota --tenant <slug> --key asset_count --limit N --hard` refuses new work at the limit.
4. **Re-run dead jobs once the cause is fixed**. No `damctl` command exists, so by SQL:
   ```sql
   UPDATE dam_global.jobs SET state = 'queued', attempts = 0, run_after = now(), finished_at = NULL, last_error = NULL
   WHERE state = 'dead' AND kind = '<kind>' AND tenant_id = '<tenant id>';
   ```
   This fails with a unique violation if a live job with the same `dedupe_key` exists. That is correct: leave that one.
   Jobs must be idempotent, so a re-run is safe by design.
5. **Never `DELETE` from `jobs` to "clear" the queue**; uploads staged behind a `finalise_upload` job will never promote.

## Follow-up

- The queue is never pruned. `dam_global.jobs` keeps `succeeded` and `dead` rows forever and the claim query scans
  the eligible backlog on every poll. If `count(*)` is in the millions, prune old terminal rows (`finished_at < now() - interval '30 days'`)
  in batches, and file the retention work.
- Dead jobs for assets with no proxy are noise: gate `similarity`/`enrich` on a proxy existing.
- Add `tenant_id` to the job span so the next backlog names its owner without SQL.
