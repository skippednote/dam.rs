# Restore a tenant from backup

Read this before an incident, because the tooling is thinner than it looks.

## What exists

- `damctl backup [--tenant SLUG]`: per-tenant `pg_dump --format=custom` of schema `t_<slug>`, uploaded to
  `backups/<slug>/<rfc3339>-<assets>.dump` in the deployment bucket (outside every tenant prefix, so lifecycle rules do
  not tier it). Backups accumulate; none are overwritten.
- `damctl restore-drill --tenant SLUG`: restores the latest dump into a scratch schema, counts assets against the
  number in the key, drops the scratch, and writes `dr_state.last_verified_restore_at`.
- `damctl dr-report`: per tenant last backup and last verified restore. Exits non-zero while any tenant is unverified.
- **There is no `damctl restore`.** A real restore is the manual procedure below. WAL archiving (the five-minute RPO) and
  bucket replication are infrastructure, not in this repo; `docker/DEPLOY.md` says so.

## Do not run `restore-drill` on a tenant that is serving traffic

`replay_into` (`crates/dam-backup/src/lib.rs`) renames the live `t_<slug>` aside, runs `pg_restore` which recreates
`t_<slug>`, then swaps back. For that window requests and jobs find a `t_<slug>` that is empty or partially restored,
because `TenantConn` only checks the schema exists, and writes made then land in the copy that is dropped. Run drills
only on a tenant with no traffic, or a staging copy, until that is fixed.

## Symptoms that lead here

A tenant schema is damaged or dropped, bad data was written, a migration left a tenant `migration_failed` and
unrepairable (`tenant-migration` skill), or a customer asks for the library as it was.

## Confirm what you have

```sh
damctl dr-report                                       # is there a backup, and has a restore ever been verified
mise run s3 -- s3 ls s3://damrs-dev/backups/<slug>/    # dev endpoint; in a deployment use `aws s3 ls` with your profile and bucket
```

The key ends in the asset count at backup time. Pick the newest dump from before the damage. A backup under a tenant's
own key (`encryption_keys`, G10) needs access to that KMS key to read.

## Procedure (manual; one tenant)

1. **Stop traffic to the tenant.** Mark it so nothing writes during the swap:
   ```sql
   UPDATE dam_global.tenants SET status = 'suspended', updated_at = now() WHERE slug = '<slug>';
   ```
   Suspended tenants are refused by auth and by the worker. Their queued jobs will fail and may go dead, so expect to
   re-queue them afterwards (`job-queue-backlog.md`). Record the time.
2. **Safety copy of what is there**, if the schema still exists: `pg_dump --schema=t_<slug> --format=custom` to a file. A
   restore is destructive of the live copy.
3. **Fetch the dump:** `aws s3 cp s3://<bucket>/backups/<slug>/<key>.dump ./restore.dump`
4. **Move the live schema aside, restore, check:**
   ```sql
   ALTER SCHEMA t_<slug> RENAME TO live_<slug>;       -- skip if the schema is gone
   ```
   ```sh
   pg_restore --no-owner --no-privileges --exit-on-error --dbname="$DATABASE_URL" restore.dump
   ```
   Use the pinned 17.x client from `mise` (a newer server than the client is refused).
   ```sql
   SELECT count(*) FROM t_<slug>.assets WHERE deleted_at IS NULL;   -- compare with the number in the key
   ```
   If it fails or the count is wrong: `DROP SCHEMA t_<slug> CASCADE;` then `ALTER SCHEMA live_<slug> RENAME TO t_<slug>;`
   and stop.
5. **Rebuild search:** the index is not in the dump. `damctl reindex --tenant <slug>`.
6. **Re-activate:** `UPDATE dam_global.tenants SET status = 'active' ... WHERE slug = '<slug>';` then make a real request
   as that tenant (list, search, open a thumbnail) and `damctl audit --tenant <slug> verify`.
7. **Keep `live_<slug>` until the customer confirms**, then drop it. Do not drop it in the same session.

## What a restore does not bring back

- Anything written after the dump: say so to the customer with the dump's timestamp.
- Objects in S3. Blobs are not in the dump; a deleted object needs S3 versioning (noncurrent versions expire after 30 days
  in the dev Terraform). Rows pointing at blobs that no longer exist will 404.
- `dam_global` rows: jobs, api keys, quotas. They are not in the tenant dump and were not touched.
- The search index (step 5).

## Follow-up

- Run `damctl restore-drill` on a schedule (weekly is the documented starting point) and watch `dr-report`.
- Backups read the whole dump into memory and make one PUT, so a very large tenant cannot be backed up; check the
  backup job's exit status for big tenants.
- RDS in the dev Terraform has no backup retention and skips the final snapshot; a deployment that matters needs both.
- Write `damctl restore` so this procedure is one reviewed command.
