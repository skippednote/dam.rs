---
name: tenant-migration
description: Use when adding or changing a file in migrations/tenant or migrations/global, rolling a migration out across tenants, or recovering a tenant whose status is migration_failed.
---

# tenant-migration

Two independent tracks (ARCHITECTURE section 5.3): `migrations/global` applies once to `dam_global`;
`migrations/tenant` applies to `tenant_template` and to every `t_<slug>` schema, each with its own
`_sqlx_migrations` ledger. N tenants means N copies of every DDL statement.

## Writing one

- Number it next (`migrations/tenant/NNNN_name.sql`). Never edit an applied file; sqlx checksums them and a changed
  one fails every tenant.
- It runs once per tenant, so it must be cheap on the largest one. On a big tenant, `CREATE INDEX` without
  `CONCURRENTLY` blocks writes, and `CONCURRENTLY` cannot run inside the migrator's transaction. Today
  nothing in the runner sets `lock_timeout` or `statement_timeout` (`crates/dam-db/src/migrate.rs`), so a migration
  that waits on a lock waits forever while `damd` and the worker queue behind it. Put these first in any migration
  that alters an existing table:

  ```sql
  SET LOCAL lock_timeout = '5s';
  SET LOCAL statement_timeout = '60s';
  ```

  A timeout turns a stuck deploy into a `migration_failed` tenant you can retry, which is the better failure.
- Additive first: add a column nullable, deploy the code that writes it, backfill, then constrain. Old binaries run
  against the new schema during a rollout, so a dropped or renamed column breaks them.
- The CI `schema` job runs `cargo test -p dam-db --test migrate --test compliance_gates`, which assert object counts
  per migration. Update what they assert and run them locally.
- Add the index a new query needs here (AGENTS.md).

## Rolling out

```sh
cargo run -q -p damctl -- migrate            # global + tenant_template only
cargo run -q -p damctl -- migrate --all      # also every tenant, one at a time, in slug order
```

`migrate --all` is sequential and stops nowhere: a tenant whose migration fails is set to
`status = 'migration_failed'` and the run continues, then exits non-zero with "N of M tenants failed to migrate"
(`bins/damctl/src/main.rs`, the `Command::Migrate` arm). There is no wave or canary option. For a risky migration
do the waves by hand:

1. Run it on `tenant_template` and on a copy of the largest tenant first (restore a backup into a scratch DB; do
   not experiment on a live schema).
2. `migrate` (no `--all`) applies global and template. Then migrate a few small tenants by provisioning flow or
   by temporarily restricting the list in a one-off branch. `damctl` does not take a tenant filter for migrate
   today; if you need waves routinely, add `--tenant`/`--limit` to it rather than scripting around it.
3. Check `SELECT slug, status FROM dam_global.tenants WHERE status <> 'active';` between waves.
4. Run the rest with `migrate --all`.

Deploy order (docker/DEPLOY.md): migrate once, then roll `damd`, then the workers. Neither binary migrates at boot,
because N replicas starting together would race the same DDL. A new binary against an old schema fails at the first
query that touches the change.

## A tenant is `migration_failed`

What it means: its schema is at an unknown version. `dam-db/src/auth.rs` and `provision.rs` treat that status as
not active, so API calls and jobs for that tenant are refused. Other tenants are fine.

```sql
SELECT slug, schema_name, status FROM dam_global.tenants WHERE status = 'migration_failed';
-- `tenants.schema_version` exists but nothing writes it; the ledger below is the truth.
-- the tenant's own ledger; the failing version is the last row, success = false
SET search_path = t_<slug>, extensions, public;
SELECT version, description, success FROM _sqlx_migrations ORDER BY version DESC LIMIT 5;
```

The failure text is in the `damctl` log ("migration failed", `slug=`, `error=`). Then:

1. Find the cause (a lock timeout, a constraint the tenant's data violates, a full disk). Fix the data or the
   migration. If you must edit an unapplied migration, it is safe only because it never applied anywhere.
   If `success = false` rows exist in `_sqlx_migrations`, sqlx reports the migration as dirty and refuses to
   continue: resolve it by hand (check what the partial run left, undo it, then delete that row) and say what
   you did in the incident notes.
2. Re-run `damctl migrate --all`. It re-attempts every tenant, including this one, and the others no-op.
3. A successful run does **not** clear the status. Nothing in the code sets it back to `active`. After
   confirming the schema is healthy, do it by hand and record it:

   ```sql
   UPDATE dam_global.tenants SET status = 'active', updated_at = now() WHERE slug = '<slug>' AND status = 'migration_failed';
   ```

   That gap (no automatic recovery) should be fixed in `damctl migrate`; until then step 3 is manual.
4. Verify with a real request as that tenant, and `damctl audit --tenant <slug> verify` if the schema was touched
   by hand.

If the schema is beyond repair, restore it from backup: `docs/runbooks/restore-from-backup.md`.
