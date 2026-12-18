# Worker OOM

`dam-worker` (and `damd`, which buffers uploads) is killed by the kernel or the container runtime, and restarts.

## Why it happens here

Whole objects are read into memory. `derive` does `store.get(..).await?.into_bytes(..)` for the original
(`crates/dam-pipeline/src/derive.rs:164` and `:397`), writes it to a temp file up to twice, and clones the bytes per
rendition. The virus scan downloads the object before checking `max_scan_bytes` (default 100 MiB,
`crates/dam-core/src/config.rs`). Several of the worker's 4 claimed jobs can be large at once, and libvips decode
buffers add to it. A multi-GB video or large TIFF is the usual cause.

## Symptoms

- `dam-worker` restarts; container exit code 137, or `Out of memory: Killed process ... (dam-worker)` in `dmesg`.
- Jobs of one kind keep returning to `queued` with `last_error = 'lease expired; worker presumed dead'`, then go `dead`
  after 5 attempts.
- RSS climbing during `derive` of large files.

## Confirm

```sh
dmesg -T | grep -i -E 'killed process|out of memory'      # host
docker inspect <container> --format '{{.State.OOMKilled}} {{.State.ExitCode}}'
docker stats --no-stream
```

```sql
-- Which job is killing it
SELECT id, kind, tenant_id, attempts, payload, last_error
FROM dam_global.jobs
WHERE last_error LIKE 'lease expired%'      -- only set when no earlier error was recorded
   OR (state = 'running' AND attempts >= 2)
ORDER BY updated_at DESC LIMIT 10;
```

Then the asset (for `derive`, the payload has `asset_id`; set the tenant search_path first):

```sql
SELECT id, mime, bytes, pg_size_pretty(bytes) FROM assets WHERE id = '<asset_id>';
```

A `bytes` in the gigabytes confirms it.

## Mitigate

1. Stop the loop: cancel the poison job so the restarted worker does not reclaim it.
   ```sql
   UPDATE dam_global.jobs SET state = 'cancelled', finished_at = now(), updated_at = now(), last_error = 'cancelled: OOM'
   WHERE id = '<job id>' AND state IN ('queued', 'running');
   ```
   The asset stays without a thumbnail; that is better than a crash loop that stalls everyone's jobs.
2. Give the worker more memory, or run fewer in parallel on the host. The container limit must exceed the largest
   original you accept plus decode buffers, until derive streams.
3. Restart the worker after cancelling. Other tenants' jobs return to the queue when the leases lapse (up to 120 s).
4. Re-derive the asset later on a worker with enough memory, by re-queueing the job (see `job-queue-backlog.md`).

## Follow-up

- Stream originals in derive and scan: download to a temp file once, share the path, `HEAD` first and skip oversize
  objects, stream to clamd INSTREAM. Never `into_bytes` an original.
- Decode once per asset rather than per profile.
- Consider a size ceiling at ingest that matches what derive can handle, and tell the user why.
- A video proxy is not produced (`transcode_proxy` is not called), so large video has no cheaper path yet.
