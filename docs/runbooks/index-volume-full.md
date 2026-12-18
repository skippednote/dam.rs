# Disk full on the index volume

The per-tenant Tantivy indexes live under `DAMRS_SEARCH__INDEX_ROOT` (`/home/damrs/data/search` in the image). In the
dev Terraform stack that is a directory on the one EC2 host that `damd` and `dam-worker` share by bind mount, so the same
disk may also hold Docker, logs and clamd. A full disk is not always the index's fault.

## Symptoms

- Index jobs failing with "No space left on device"; new assets absent from search.
- `damd` or the worker cannot write temp files, so derive fails too (it writes originals to a temp dir).
- Postgres or Docker misbehaving on the same host (a full disk took the dev Postgres down during the audit). `/health`
  still returns 200; `/ready` is the probe that names Postgres and the object store.

## Confirm

```sh
df -h                                               # which filesystem
du -sh "$DAMRS_SEARCH__INDEX_ROOT"/* | sort -h | tail # biggest tenant indexes
du -sh /var/lib/docker /tmp ~/.cache 2>/dev/null
ls "$DAMRS_SEARCH__INDEX_ROOT/<slug>" | wc -l       # hundreds of files for a small library means unmerged segments
```

```sql
SELECT count(*) FROM dam_global.jobs WHERE kind = 'index' AND state IN ('failed', 'dead') AND last_error ILIKE '%space%';
```

Read it:

- **Index directory large for its asset count**: segments left behind. A writer dropped without waiting for its merges
  leaves a segment per commit, and orphaned files from interrupted merges are not swept. Compare
  `du` with the asset count.
- **Not the index**: Docker volumes, temp files from derive or backups (`pg_dump` output is read into memory, but temp
  files may remain), or Postgres WAL.

## Mitigate

1. **Free space somewhere else first**, with the least risk: old logs, `docker system prune` on dangling images and build
   cache (not volumes you have not inspected), the `target/` of a build host. Do not delete files under the index root
   by hand.
2. **Stop the workers** so nothing half-writes into a full disk (`systemctl stop dam-worker` or the container). Jobs wait
   in the queue; leases return them when it is back.
3. **Shrink an index** by rebuilding it: `damctl reindex --tenant <slug>` produces a compact index and replaces the
   old one in one commit. It needs room for the new index while the old exists, so free space first. Start with the largest
   tenant that is also the most bloated.
4. **Corrupt after the disk filled** (a partial `meta.json`): move the directory aside and reindex
   (`tantivy-lockbusy-or-corruption.md`).
5. **Extend the volume** (EBS resize plus filesystem grow) if the library has simply outgrown it. The index is derived data
   but takes minutes to hours to rebuild, so a bigger disk is cheaper than a rebuild.
6. Start the workers, then re-queue any dead `index` jobs (`job-queue-backlog.md`) or reindex the affected tenants.
   Search for a recent asset as a user to verify.

## Follow-up

- Alert on filesystem usage at 80 percent on the host; nothing in the repo does.
- Put the index on its own volume, so a full index does not take Postgres and the API with it.
- Index size per tenant is not exported as a metric.
- Orphaned-file sweep and merge-aware writers (see `tantivy-lockbusy-or-corruption.md` follow-up).
- Note a second host cannot share this directory. Moving to more than one host needs a shared or replicated index.
