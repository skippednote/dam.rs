# Tantivy `LockBusy` or index corruption

One index per tenant, in a directory under `DAMRS_SEARCH__INDEX_ROOT` (`crates/dam-search/src/pool.rs`,
`directory()` = `<index_root>/<slug>`; default `/home/damrs/data/search` in the image, `./data/search` in dev).
Postgres is the record and the index is derived, so every failure here is recoverable by rebuilding.

## Symptoms

- `index` jobs failing or dead, `last_error` mentioning the lock or `LockBusy`, assets present but absent from search.
- Search returns nothing for one tenant, or errors opening the index.
- Index directory has very many segment files (hundreds for a few thousand assets).

## Confirm

```sql
SELECT t.slug, j.state, count(*), max(left(j.last_error, 100)) AS sample
FROM dam_global.jobs j JOIN dam_global.tenants t ON t.id = j.tenant_id
WHERE j.kind = 'index' AND j.state IN ('failed', 'dead', 'queued')
GROUP BY 1, 2 ORDER BY 3 DESC;
```

```sh
ls "$DAMRS_SEARCH__INDEX_ROOT/<slug>"          # meta.json, *.managed.json, segment files, lock files
ls "$DAMRS_SEARCH__INDEX_ROOT/<slug>" | wc -l
ps aux | grep -E 'dam-worker|damctl reindex'    # who could be holding the writer lock
```

Which case:

- **`LockBusy` and several workers**: a long-lived cached writer held the per-index lock for a worker's lifetime, so
  the others could never index that tenant. Fixed by `70e0073` and `a24c703` (one writer per commit, released with
  `IndexPool::release`). **Those commits were on `dev-combined`, not `main`**, when this was written. On `main`, only
  one worker process can index a given tenant at a time.
- **`LockBusy` during `damctl reindex`**: reindex holds the cached writer for the whole run, so index jobs for that
  tenant fail until it ends. Expected.
- **`LockBusy` after a crash**: Tantivy's lock is a file lock on the directory, released when the holding process
  exits. If nothing is running (`ps`) and it still fails, a stale handle is unlikely; look at permissions and the
  disk instead.
- **Open fails or `meta.json` is missing/garbled**: the index is damaged (a crash mid-write, a full disk, a
  half-restored volume). Rebuild.

## Mitigate

1. **Contention**: find who holds the lock (`ps`, `lsof +D "$DAMRS_SEARCH__INDEX_ROOT/<slug>"`), let a reindex finish or stop
   that process. Do not delete lock files by hand while any process has the index open.
2. **Rebuild one tenant** from Postgres:
   ```sh
   damctl reindex --tenant <slug>          # mise run dev:reindex does this for the dev tenant `acme`
   ```
   It replaces the index in one commit (a reader sees the old or the new one). It prints `indexed` and
   `tombstones`. Compare `indexed - tombstones` with
   `SELECT count(*) FROM assets WHERE deleted_at IS NULL;` (with the tenant `search_path`).
   On a library of tens of thousands this takes minutes; while it runs, index jobs for that tenant wait or fail
   and retry with backoff, so pause the workers for that tenant's sake if the queue is busy.
3. **Missing assets after a worker crash or `dead` index jobs**: reindex covers them. Alternatively re-queue the dead
   `index` jobs (see `job-queue-backlog.md`), which is cheaper for a handful.
4. **Corrupt directory**: stop writers, move the directory aside (`mv <slug> <slug>.bad`, not delete), run
   `damctl reindex --tenant <slug>`. Delete `.bad` after search is verified.
5. **Too many segments**: a writer dropped without waiting for merges leaves a segment per commit. Reindex produces
   a compact index.

Verify with a real search as a user of that tenant, not only the exit status.

## Follow-up

- Merge `70e0073` and `a24c703` to `main` if not done.
- Index commit and `wait_merging_threads` run on the async runtime, so a merge stalls that worker. Move into
  `spawn_blocking`, and batch index jobs per tenant (currently one commit per document).
- `reindex` should build beside the live index and swap, not hold the writer.
- The index is a local directory: `damd` and workers on different hosts cannot share it. Record this in the incident
  if a second host was involved.
