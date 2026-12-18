# aws-prod: the Phase 1 production shape

Written and validated (`terraform fmt`, `terraform validate`). **Never applied or planned against AWS.** Read
this whole file before the first `plan`; several things below are decisions the first apply will make for you.

```
Route 53 ──> ALB (ACM TLS, HTTP->HTTPS 301) ── WAF (AWS core rules + per-IP rate)
                │
                ├─ /search* /browse* /mcp* ──> damd-search-owner  (1 task, EFS index mounted)
                ├─ /metrics /ready          ──> 404 at the edge
                └─ everything else          ──> damd              (2..6 tasks, stateless, autoscaled)

dam-worker (1..N, queue-depth autoscaling, EFS index mounted) ─┐
clamd (own service, Cloud Map DNS clamd.<name>.internal:3310)   ├─> RDS Proxy ─> RDS Postgres 17, Multi-AZ, PITR
S3 objects bucket (new or reused) + one KMS CMK                 ┘   (private subnets in >= 2 AZs)
```

## The search index is the blocker for more than one search-capable damd task

**Not solved here.** Tantivy indexes are plain directories under `DAMRS_SEARCH__INDEX_ROOT`. `dam-worker`
writes them and `damd` reads them, and today that only works because both processes mount the same disk on one
host (`terraform/aws-dev/user_data.sh.tftpl`). Give each damd task its own disk and each one would serve an
empty or stale index, with no error. This stack does not make that go away. What it does:

- **One shared volume.** The index lives on an encrypted EFS file system, mounted into the worker and into
  *one* damd task.
- **A single search-owner task.** Only the index readers touch EFS. In `crates/dam-api` the index is reached
  only through `search::run`, called by the `/search*` handlers, `/browse` and the MCP `search_assets` tool.
  The ALB sends exactly `/search*`, `/browse*`, `/mcp*` to the `damd-search-owner` service (`var.search_owner_count`,
  default 1). Every other route runs on the stateless `damd` service, which has no index and does not need one.
- **So "2 or more damd tasks" holds for the stateless service only.** `/search`, `/browse` and `/mcp` have **no
  redundancy and no horizontal scale**: one task, one AZ at a time, and a deploy or crash is a search outage
  until the replacement is healthy (`damd-search-owner-unhealthy` alarm). If a new route starts calling
  `search::run`, add it to `local.search_owner_paths` or it will quietly return empty results from the
  stateless tasks.

Unverified, and needs a soak test before you trust it with real traffic:

1. **Tantivy on NFS.** Tantivy memory-maps segments and polls `meta.json` for reloads; EFS is NFSv4 with
   close-to-open consistency. Reads of immutable segments should be fine, but the reload latency and any mmap
   quirk are untested. Latency also matters on the write side: audit finding is that indexing is
   commit-latency bound, and EFS commits are slower than local disk.
2. **More than one index writer.** Tantivy serialises writers with a lock file; EFS supports NFS advisory locks,
   which should honour it, but it is not tested. This is why `worker_max_count` defaults to **1**: the
   autoscaling policy exists and is wired, and is inert until you raise the ceiling. Raise it only after
   confirming two workers indexing the same tenant do not corrupt or deadlock. (The audit also records that
   `index` jobs hold a 10 s lock wait that other workers burn waiting on; more workers does not mean more index
   throughput.)
3. **EFS cost/throughput** at real index sizes: elastic throughput bills per GB read and written.

The actual fix is an index tier that is not a local directory (a per-replica copy rebuilt from Postgres, an
object-store-backed index, or a search service). Until then this layout is the cheapest honest approximation of
the single host. `damctl reindex` rebuilds the index from Postgres if the volume is ever lost; EFS backups are on.

## Publishing the queue metric (required for worker autoscaling)

The worker service scales on **backlog per task**: `QueuedJobs / RunningTaskCount`, target
`worker_queue_target_per_task` (default 500). `RunningTaskCount` comes from Container Insights (enabled on the
cluster). **`QueuedJobs` is not published by anything in this repository.** `damd` exposes
`damrs_jobs{kind,state}` as Prometheus text on `/metrics` behind `DAMRS_SERVER__METRICS_TOKEN`; that is not a
CloudWatch metric.

You need one of these before autoscaling does anything (neither is built):

- A scheduled Lambda in the private subnets that runs
  `SELECT count(*) FROM dam_global.jobs WHERE state = 'queued'` through the proxy and calls `PutMetricData`
  for `<queue_metric_namespace>/QueuedJobs` (no dimensions) each minute.
- An ADOT/CloudWatch-agent sidecar scraping `localhost:8080/metrics` with the bearer token, summing
  `state="queued"`. Each damd task would publish the same global number, which is fine: the policy uses the
  `Average` statistic.

Until then the policy sees no data and the worker stays at `worker_min_count`. The alarm
`<name>-queued-jobs-metric-missing` fires so that this is visible rather than silent. Note also the audit's
open items that autoscaling does not fix: whole objects are buffered in worker RAM (size `worker_memory` for your
largest file) and the claim query degrades on a large backlog.

## What is in the box

| File | Contents |
|---|---|
| `network.tf` | VPC, public/private subnets over `az_count` (2) zones, NAT (one by default, `nat_gateway_per_az` for one each), S3 gateway endpoint, all security groups |
| `edge.tf` | ACM cert (DNS-validated in your Route 53 zone), ALB, 80->443 redirect, target groups, path rules, WAFv2 |
| `ecs.tf` | Cluster, task definitions and services for `damd`, `damd-search-owner`, `dam-worker`, `clamd`; the one-off `migrate` task; autoscaling |
| `database.tf` | RDS Postgres 17 Multi-AZ, parameter group, RDS Proxy, EFS for the index |
| `data.tf` | KMS CMK, objects bucket (new or reused), Secrets Manager secrets |
| `iam.tf` | Task execution role and task role |
| `observability.tf` | CloudWatch alarms; log groups are in `ecs.tf` |

Details worth knowing:

- **Postgres extensions.** `vector` (pgvector), `ltree` and `pgcrypto` are created by `damctl migrate` itself
  (`CREATE EXTENSION`, schema `extensions`), and all three are available on RDS PG17 with no parameter changes.
  The master user `damrs` is in `rds_superuser`, which is allowed to create them. The parameter group sets
  `idle_in_transaction_session_timeout` (60 s), because the app sets no timeouts of its own.
- **PITR** is `db_backup_retention_days` (14) with automated backups; plus deletion protection and a final
  snapshot (`<name>-pg-final`).
- **RDS Proxy** gives failover handling and a connection ceiling. It will **not multiplex** today: sqlx uses
  named prepared statements and RDS Proxy pins such sessions. Watch `DatabaseConnectionsCurrentlySessionPinned`;
  size `db_max_connections_per_task` x (damd + search owner + worker tasks) under the instance `max_connections`
  (about 400 on `db.t4g.medium`). `damctl migrate` bypasses the proxy via a separate secret.
- **WAF.** The core rule set's `SizeRestrictions_BODY` (8 KB body limit) would reject tus chunks and large JSON,
  so it is overridden to *count*. Other core rules (XSS, SQLi patterns) can false-positive on asset metadata or
  rich-text fields; watch the sampled requests and add overrides per rule rather than disabling the set.
- **TLS** terminates at the ALB (`ELBSecurityPolicy-TLS13-1-2-Res-2021-06`); the ALB-to-task hop is plain HTTP
  inside the VPC. `DAMRS_SERVER__TRUSTED_PROXY_HOPS=1` so the public-route limiter keys on the client address.
- **clamd** is its own Fargate service on X86_64 (the official image has no arm64 build), found by Cloud Map DNS.
  An unreachable clamd is a transient error that finalise retries, so ingest pauses rather than skipping scans.
  The default image is Docker Hub's; mirror it into ECR before production.
- **Not included:** ALB access logs, S3 Batch Operations role (`DAMRS_STORAGE__BATCH_ROLE_ARN`, unset so bulk
  restore falls back to per-object `RestoreObject`), S3 Inventory (`INVENTORY_PREFIX` unset, so the scrub HEADs
  each placement), the web frontend (`web/` is built and hosted separately), CI deploys, backups to a second
  region, per-tenant observability.

## Secrets (names only)

Terraform creates these Secrets Manager secrets **empty**; it never sees the values. Populate each before the
first service start:

| Secret | Env var in the container |
|---|---|
| `damrs/<name>/DAMRS_SERVER__URL_SIGNING_KEY` | `DAMRS_SERVER__URL_SIGNING_KEY` |
| `damrs/<name>/DAMRS_AI__SEALING_KEY` | `DAMRS_AI__SEALING_KEY` |
| `damrs/<name>/DAMRS_SERVER__METRICS_TOKEN` | `DAMRS_SERVER__METRICS_TOKEN` (damd only; the metrics publisher needs it too) |

```sh
aws secretsmanager put-secret-value --secret-id damrs/damrs-prod/DAMRS_SERVER__URL_SIGNING_KEY \
  --secret-string "$(openssl rand -base64 48)"
```

`config validate()` refuses the development placeholders in production, so an unpopulated secret is a failed
start, by design. Do not rotate `DAMRS_AI__SEALING_KEY` by overwriting it: sealed tenant credentials need the
`retired_sealing_keys` flow in `AiConfig`.

The database secrets are the exception: the password is generated by Terraform (RDS needs it first), so it is in
**state**. Keep the state bucket private, versioned and encrypted. `DAMRS_DATABASE__URL` (via the proxy) and the
direct URL used by the migrate task are written from it.

## Bring-up order

1. Create the state bucket and `backend.hcl` (see `../README.md`), then `terraform init -backend-config=backend.hcl`.
2. Build and push the image to ECR; set `app_image` (pin a tag or digest) and `ecr_repository_arn`.
3. `terraform plan`, **read it**, then `apply`. Services are created at once and will fail their first starts
   (empty secrets, empty database); the deployment circuit breaker will stop them. That is expected on the first
   apply.
4. Populate the three secrets above.
5. Run the migration (from `terraform output`): `aws ecs run-task --cluster <cluster_name> --launch-type FARGATE
   --task-definition <migrate_task_definition> --network-configuration
   "awsvpcConfiguration={subnets=[<private_subnet_ids>],securityGroups=[<worker_security_group_id>]}"`.
   Follow its log group `/damrs/<name>/migrate`.
6. `aws ecs update-service --force-new-deployment` on `damd`, `damd-search-owner`, `dam-worker`.
7. Roll a new release the same way: migrate first, then API, then workers (`docker/DEPLOY.md`).

## Reusing or importing the S3 bucket

Production data should not be abandoned in the dev bucket, and a bucket should not be recreated by accident.

- **Reuse without managing it:** set `existing_bucket_name` and `existing_kms_key_arn`. This stack creates no
  bucket, grants the task role access to that bucket and key, and points the services at them. The bucket's
  encryption-enforcing policy is *not* applied to a reused bucket; apply the policy in `docker/DEPLOY.md`
  yourself. Set `DAMRS_STORAGE__SSE_KMS_KEY_ID` to the key the objects are actually under.
- **Bring it under this stack:** leave `existing_bucket_name` empty, then import the bucket and each sibling
  resource before the first apply, or the apply will try to create a second one:
  `terraform import 'aws_s3_bucket.objects[0]' <bucket>` and the same for `aws_s3_bucket_versioning.objects[0]`,
  `..._public_access_block.objects[0]`, `..._server_side_encryption_configuration.objects[0]`,
  `..._lifecycle_configuration.objects[0]`, `..._policy.objects[0]`. The `random_id.bucket` suffix then
  needs to match the existing name or the plan will want to rename it; if it does, prefer the reuse option.
  Importing the dev bucket into a second stack removes it from `aws-dev`'s ownership: do not do both.

## Cost estimate, small scale

Rough monthly list prices, **us-east-1 rates** (ap-south-1 is typically 5-20% higher), 730 h, defaults in
`variables.tf`, one NAT, light traffic. Excludes S3 storage and requests, data transfer out, AI provider spend,
support. Treat as +/- 25%.

| Item | Basis | USD/mo |
|---|---|---|
| damd, 2 tasks | 2 x (1 vCPU, 2 GB) ARM Fargate | 58 |
| damd search owner, 1 task | 1 vCPU, 2 GB ARM | 29 |
| dam-worker, 1 task | 2 vCPU, 8 GB ARM + 30 GB extra ephemeral | 70 |
| clamd, 1 task | 1 vCPU, 4 GB x86 | 43 |
| RDS Postgres 17 Multi-AZ | db.t4g.medium x2 + 100 GB gp3 Multi-AZ | 118 |
| RDS Proxy | 2 vCPU minimum | 22 |
| NAT gateway | 1 x ($33 + ~150 GB) | 40 |
| ALB | base + modest LCUs | 22 |
| WAF | ACL + 2 rules + requests | 8 |
| EFS | ~20 GB + elastic throughput | 8 |
| CloudWatch (logs, Container Insights, alarms) | | 20 |
| KMS, Secrets Manager, Route 53, Cloud Map | | 5 |
| **Total** | | **about 440** |

What moves it: `nat_gateway_per_az = true` adds ~$33 per extra AZ; halving damd to 0.5 vCPU / 1 GB saves ~$29;
dropping RDS to single-AZ saves ~$59 but removes the point of this stack; each extra worker task is ~$70 while
running. Fargate Spot for the worker would cut that task by ~70% and is a reasonable follow-up once the lease
bug in the audit is fixed (a reclaimed task otherwise re-runs jobs).

## Variables and outputs

Required: `route53_zone_name`, `app_image`, `ecr_repository_arn` (see `terraform.tfvars.example`). Everything
else has a default; sizes, counts, retention, bucket reuse and NAT layout are all variables. Outputs include the
URL, cluster, subnets, worker SG and migrate task for the run-task command, RDS and proxy endpoints, the bucket,
the KMS key, the secrets to populate, and the queue metric name.

## Checks

```sh
terraform fmt -check -recursive terraform
cd terraform/aws-prod && terraform init -backend=false && terraform validate
```
