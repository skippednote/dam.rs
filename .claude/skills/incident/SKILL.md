---
name: incident
description: Use when something is wrong in a running dam.rs deployment (alert, errors, slow, stuck uploads, failed jobs, lost search results) to find the matching runbook in docs/runbooks and the first commands to run.
---

# incident

Read-only first. Confirm the symptom with a query or a log line before changing anything, and say what you changed.
Do not print or paste secrets: API keys, signing secrets and `DAMRS_` credentials stay out of terminals and tickets.

## First three checks, any incident

```sh
curl -s localhost:8080/ready        # Postgres and the object store, each named. /health only says the process is up.
df -h                               # a full disk takes Postgres and the index volume down with a 200 from /health
```

```sql
SELECT kind, state, count(*) FROM dam_global.jobs GROUP BY kind, state ORDER BY kind, state;   -- same as damrs_jobs in /metrics
SELECT slug, status FROM dam_global.tenants WHERE status <> 'active';
```

## Which runbook

| Symptom | Runbook |
|---|---|
| `damrs_jobs{state="queued"}` growing, uploads never become assets, one tenant dominates | [job-queue-backlog](../../../docs/runbooks/job-queue-backlog.md) |
| Index jobs dead or failing, `LockBusy`, search returns nothing for recent or all assets | [tantivy-lockbusy-or-corruption](../../../docs/runbooks/tantivy-lockbusy-or-corruption.md) |
| Worker or `damd` restarted by the OOM killer, memory climbing on large uploads | [worker-oom](../../../docs/runbooks/worker-oom.md) |
| Data lost, a tenant schema damaged, `migration_failed`, need an older copy | [restore-from-backup](../../../docs/runbooks/restore-from-backup.md) |
| `enrich` or backfill jobs failing, 429s from Anthropic or an OpenAI-compatible endpoint | [ai-provider-429](../../../docs/runbooks/ai-provider-429.md) |
| Index volume full, writes failing with "No space left on device" | [index-volume-full](../../../docs/runbooks/index-volume-full.md) |

For a failed migration also read `.claude/skills/tenant-migration/SKILL.md`. For a slow endpoint with no outage, use
the `perf-check` skill.

## Logs and metrics

- `RUST_LOG` defaults in `.mise.toml` are `damd=info,dam_worker=info,dam_api=info,dam_pipeline=info,dam_db=info`. The
  worker logs "job failed" with `id`, `kind`, `transient` and the error. `/metrics` needs `server.metrics_token`.
- `dam-worker` has no metrics endpoint; use the jobs table.
- Tenants are not in metric labels or (yet) on spans. Find the tenant from the job row's `tenant_id`
  (`SELECT slug FROM dam_global.tenants WHERE id = '<id>'`).

## Write it down

After the incident, add what you learned to the runbook that matched, or write a new one in `docs/runbooks/`
(symptoms, how to confirm, mitigation, follow-up). If a code change is the real fix, it ships with a test that
fails first.
