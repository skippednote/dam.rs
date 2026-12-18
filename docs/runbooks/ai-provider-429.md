# AI provider 429 storm

Enrichment and backfill call a hosted model (Anthropic, or an OpenAI-compatible endpoint) with a tenant's own
credential. A 429 or 503 is `ModelError::RateLimited` or `Transient` (`crates/dam-ai/src/model.rs`), which the queue treats as
retryable. The provider's `Retry-After` is read (`crates/dam-ai/src/http.rs`) but the job queue does not use it:
retry timing is the queue's own backoff, 2^attempts seconds capped at an hour, 5 attempts, then `dead`.

## Symptoms

- `enrich` (and `backfill_submit` / `backfill_collect`) jobs failing, `last_error` mentioning a rate limit or 429.
- Tags and descriptions stop appearing; dead `enrich` jobs piling up for one tenant (one provider key).
- A spike of jobs in `running` with long leases (an AI call can take up to 300 s, longer than the 120 s lease, so a slow
  provider also causes duplicate runs and double billing).

## Confirm

```sql
SELECT t.slug, j.state, count(*), max(left(j.last_error, 120)) AS sample
FROM dam_global.jobs j JOIN dam_global.tenants t ON t.id = j.tenant_id
WHERE j.kind IN ('enrich', 'backfill_submit', 'backfill_collect')
  AND j.state IN ('queued', 'failed', 'dead')
GROUP BY 1, 2 ORDER BY 3 DESC;
```

Per tenant (set the tenant `search_path`), the run rows say which stage failed and what it cost:

```sql
SELECT state, failed_stage, count(*), sum(est_cost_cents)
FROM enrichment_runs WHERE started_at > now() - interval '1 hour' GROUP BY 1, 2 ORDER BY 3 DESC;
```

Is it one tenant or all? One tenant with a throttled key is that customer's provider account. All tenants on one
OpenAI-compatible gateway means the shared endpoint (`SELECT label, provider, base_url FROM ai_credentials;`, no secrets
are in that result).

Are we being billed twice? Compare `enrichment_runs` for the same `asset_id` in a short window, and
`tenant_spend` where `quota_key = 'ai_spend_cents_month'` in `dam_global`.

## Mitigate

1. **Stop the storm at the source.** The tenant admin (or you, with a Manage key) can turn enrichment off:
   `PUT /ai/enrichment` with `is_enabled: false`. Directly: `UPDATE enrichment_settings SET is_enabled = false;` in the
   tenant schema. Queued `enrich` jobs then skip.
2. **Cap spend**: `damctl quota --tenant <slug> --key ai_spend_cents_month --limit <cents> --hard` (omit `--limit` to print
   current caps). Check `damctl usage --tenant <slug>`.
3. **Do not retry by hand into a 429.** Let the backoff run, or wait the `Retry-After` the provider named (see the
   `damctl`/worker log) and then re-queue dead jobs of that kind (`job-queue-backlog.md`). Re-queueing immediately
   restarts the storm.
4. **Slow a backfill**: backfills use the batch API and are the usual cause of a flood. Do not start a new one while
   throttled (`GET /ai/backfill` shows state).
5. **Provider outage rather than throttle**: add a second credential and make it default
   (`PATCH /ai/credentials/{id}/default`, `POST /ai/credentials/{id}/verify` first).
6. **Duplicate execution** (lease shorter than the call): see `job-queue-backlog.md`; nothing here fixes it except more
   time per lease or a heartbeat.

## Follow-up

- Honour `Retry-After` in the queue: set `run_after` from the error, not 2^n seconds.
- Per-tenant concurrency limit on `enrich`, so one customer's backfill cannot spend the whole provider quota.
- Make AI jobs heartbeat, or give `enrich` a lease longer than the request timeout (300 s).
- Alert on `damrs_jobs{kind="enrich",state="dead"}`.
