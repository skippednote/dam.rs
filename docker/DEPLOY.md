# Deploying damrs

One image, three commands, and a migration step that runs before any of them serve traffic.

```sh
docker build -t damrs:$(git rev-parse --short HEAD) .
```

The image carries `damd`, `dam-worker`, `damctl` and the media toolchain the pipeline shells out to. It does
**not** carry the frontend: `web/` is a SvelteKit app built and served separately (or statically hosted), and
it reaches the API over the URL in `server.public_url`.

## Order of operations for a deploy

1. **Migrate, once, before anything new serves.** `docker run --rm damrs:TAG damctl migrate --all`.
2. **Roll the API.** `damd`, the default command.
3. **Roll the workers.** `dam-worker`, at least one. Nothing appears in a grid without it: an upload lands in
   staging and stops there, and no asset gets a thumbnail.

Migration is a separate invocation rather than something a binary does at boot, because N replicas starting
together would race the same DDL and the losers crash-loop. It is also the step you want to be able to run,
read the output of, and stop before rolling anything.

## Configuration

Everything is `DAMRS_`-prefixed with `__` as the section separator, and unknown keys are a **startup
failure** rather than a warning — `DAMRS_S3_BUCKET` is not a loose alias for `storage.bucket`, it is a refusal
to start. `docker run --rm damrs:TAG damctl config` prints the resolved configuration with secrets redacted,
which is the fastest way to find out what a deployment actually thinks it is doing.

The three that have no safe default:

| Key | Why |
|---|---|
| `DAMRS_DATABASE__URL` | Defaults to a localhost dev database. |
| `DAMRS_SERVER__URL_SIGNING_KEY` | Defaults to a **public placeholder**, and `validate()` refuses to start in production with it — every signed URL would be forgeable by anyone who has read the source. |
| `DAMRS_STORAGE__BUCKET` | Defaults to `damrs-dev`. |

`storage.endpoint` is empty by default, which means real AWS S3 and the ambient credential chain — instance
role, IRSA, or environment. Set it only for MinIO, Ceph, SeaweedFS or another gateway, in which case
`storage.access_key_id` and `storage.secret_access_key` become required.

## Bring your own key (G10·3)

`DAMRS_STORAGE__SSE_KMS_KEY_ID` encrypts every object under a customer-managed KMS key instead of the
provider's. Unset by default, which is the right default: a key id we invented would fail every write, and
most deployments do not want BYOK.

```sh
DAMRS_STORAGE__SSE_KMS_KEY_ID=arn:aws:kms:eu-west-2:111122223333:key/1234abcd-…
```

Set it on **both** `damd` and `dam-worker`. The worker is what promotes, derives and tiers, so a worker
started without it would write most of a library under the bucket default while the API's own writes were
correctly encrypted — and nothing would report a problem.

The key policy needs to allow the deployment's principal `kms:GenerateDataKey*` and `kms:Decrypt`. `Decrypt`
alone is not enough: every write needs a data key, so a policy that only permits reads produces a store that
can serve what it already has and cannot accept anything new.

### The bucket policy is required, not advisable

Setting the variable makes every write **this software performs** carry the key. It cannot make the same
promise for a presigned upload, because the browser performs that request and can decline to send the headers
that were signed. Without a bucket policy, a client that omits them writes an object under the bucket default
and receives a `200`.

So the guarantee is the policy, and the variable is the cooperation:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Sid": "DenyUnencryptedWrites",
      "Effect": "Deny",
      "Principal": "*",
      "Action": "s3:PutObject",
      "Resource": "arn:aws:s3:::YOUR-BUCKET/*",
      "Condition": {
        "StringNotEquals": {
          "s3:x-amz-server-side-encryption-aws-kms-key-id":
            "arn:aws:kms:eu-west-2:111122223333:key/1234abcd-…"
        }
      }
    }
  ]
}
```

A deployment that sets the variable and skips the policy believes it has BYOK and does not. The failure is
silent and only visible by auditing the bucket, which is why this is written as a required step rather than a
recommendation.

### Per-tenant keys are not this

§19 asks for a key per tenant, and that is not what this is. `storage_pools` carries `tenant_id` and
everything else a pool needs, but `damd` builds one store from `storage.*` and never from a pool row — so
there is nowhere to hang a per-tenant key until per-pool store resolution exists. This is one key for the
deployment, which is worth having on its own and is not the same promise.

## A lifecycle rule on `*/staging/`, and why its expiry is not arbitrary

Uploads in flight live under `<tenant>/staging/`. `damrs` reclaims them itself — the worker sweeps expired
sessions every five minutes — so this rule is a safety net beneath that, not the mechanism. It catches what the
sweep cannot: parts orphaned by a multipart upload whose session row was lost, and anything written while the
worker was down for longer than it took the operator to notice.

```json
{
  "Rules": [
    {
      "ID": "damrs-staging-expiry",
      "Status": "Enabled",
      "Filter": { "Prefix": "" },
      "Expiration": { "Days": 7 },
      "AbortIncompleteMultipartUpload": { "DaysAfterInitiation": 7 }
    }
  ]
}
```

S3 lifecycle filters match a prefix from the start of the key, and the tenant comes first, so a single rule
cannot say "any tenant, then `staging/`". Two options, and the second is the one to prefer: apply the rule per
tenant prefix (`<tenant>/staging/`), or put staging in its own bucket. The dev compose file uses neither
because it reaps eagerly and nothing survives long enough to matter.

**Seven days, and not less.** An upload session expires after 24 hours, and the sweep that *rescues* it — a
client that uploaded successfully and never called back — runs only after that expiry. A lifecycle rule shorter
than the session lifetime plus a generous margin would delete the object before the sweep looked at it, which
converts a recoverable upload into a silently lost one. That is the exact failure the sweep exists to prevent,
so the rule must not reintroduce it. If you shorten the session expiry, shorten this only in step with it.

**`AbortIncompleteMultipartUpload` is the half that costs money.** Orphaned parts are billed until they are
aborted and are invisible in a bucket listing, so a bucket can accumulate storage nobody can see. The reaper
aborts the uploads it knows about; this covers the ones it does not.

## Two things that will bite, both found by doing this

**The signing endpoint is the client's endpoint.** A delivery URL is a `302` to a presigned S3 URL, and the
signature covers the `Host` header — so the endpoint the server signs with must be the one the browser
connects to. Rewriting the hostname in the redirect invalidates it with a `403` that says nothing about why.
There is currently no way to configure an internal connect endpoint and a separate public signing endpoint;
if your object storage is reachable under two names, they have to be the same name here. Verified the hard
way: signing against `host.docker.internal` and fetching via `localhost` returns `403 SignatureDoesNotMatch`.

**The vips version matters, and not only for formats.** `vipsthumbnail`'s ICC flag is `--output-profile` from
8.18 and `--export-profile` before it. The toolchain now asks the binary its version at discovery and picks
accordingly, so both work — but this was a total failure of every vips-rendered derivative on a Debian trixie
image before that fix, and it was invisible for PNG and JPEG because the pure-Rust path decodes those. Only
HEIC exposed it. If you change the base image, re-render one HEIC before believing anything.

## The toolchain divergence, which is still open

`.mise.toml` pins vips 8.18.5 and ffmpeg 9.0.1 for development. The image takes whatever the base
distribution ships — currently vips 8.16.1 and ffmpeg 7.1.5 on `debian:trixie-slim`. The pin exists because
"a loader appearing or disappearing between vips builds changes which formats the probe claims to support",
and that argument applies to the image at least as strongly.

The build prints both versions and checks for the loaders that matter, so a base-image bump that drops HEIC
support shows up in the build log rather than in a user's failed upload. That is a tripwire, not a fix. The fix
is to pin the toolchain in the image the way development pins it — a vips build stage, or a base image that
carries a known version — and it is not done.

## What a real deployment needs that this does not provide

Named honestly, because an image is not a deployment:

- **TLS and a reverse proxy.** `damd` speaks plain HTTP and expects something in front of it.
- **Human authentication.** The API authenticates bearer keys; there is no login, no session, and no SSO, so
  every person using the app needs a key minted for them with `damctl issue-key`.

## Probes and metrics

| Endpoint | Auth | Answers |
|---|---|---|
| `/health` | none | Liveness. Fixed body, discloses nothing — it is the first thing anybody scans. |
| `/ready` | none | Whether traffic should come here: Postgres and the object store, both checked, each named. `503` with a body saying which failed. |
| `/metrics` | bearer | Prometheus text. **404 when `server.metrics_token` is unset**, and 404 on a wrong token — a scan cannot tell "off" from "protected". |

`/ready` deliberately does not check the search index: a tenant's index opens lazily and is rebuildable, so
failing readiness over it would pull a replica out of rotation for something that stops no upload, download or
metadata write.

Metrics are `damrs_http_requests_total` and `damrs_http_request_duration_seconds` by method and **route
template**, plus the queue gauges below. The route label is the template (`/assets/{asset_id}`) and
never the URI — a label per asset id is a million series and a monitoring outage. Status is a class (`2xx`,
`4xx`, `5xx`) rather than a code, because the questions asked of it are answered by the class.

| Gauge | Labels | What it is |
|---|---|---|
| `damrs_jobs` | `kind`, `state` | Jobs in every state except `succeeded`. Finished work is history, not depth, and counting it read the whole table on every scrape. |
| `damrs_jobs_ready` | none | Queued jobs whose `run_after` has passed: what a free worker would start now. **Scale workers on this.** |
| `damrs_jobs_oldest_ready_age_seconds` | none | How long the longest-waiting ready job has been runnable. `0` when nothing is ready. |

All three are read on scrape, in one statement over the unfinished jobs (`jobs_unfinished_idx`), so a scrape
costs in proportion to the backlog and not to every job ever run. None carries a tenant label, and none may: a
tenant goes on spans, and a thousand tenants on a label is a thousand series per metric.

`damrs_jobs{state="dead"}` is the one worth alerting on: a worker failing every derivative looks identical
from outside to one with nothing to do. `damrs_jobs_oldest_ready_age_seconds` is the one to alert on for
latency: a backlog of five is fine unless one of them has waited an hour.

`damrs_jobs_ready` rather than `damrs_jobs{state="queued"}` for scaling, because `queued` includes work deferred
into the future — a retry's backoff, a provider's `Retry-After`, a restore poll that comes back in an hour. No
number of extra workers starts any of that sooner, and scaling on it buys workers that idle.

### Publishing queue depth to CloudWatch

Worker autoscaling in AWS (`terraform/aws-prod`) tracks `QueuedJobs` in the `DamRs` namespace (the
`queue_metric_namespace` variable), with no dimensions, divided by the worker service's `RunningTaskCount`.
`damd` serves Prometheus text, not CloudWatch metrics, so something has to scrape `/metrics` and put
`damrs_jobs_ready` there as `QueuedJobs`. The least machinery is an ADOT collector sidecar in the `damd` task:

```yaml
receivers:
  prometheus:
    config:
      scrape_configs:
        - job_name: damd
          scrape_interval: 60s
          metrics_path: /metrics
          authorization:
            type: Bearer
            credentials_file: /run/secrets/metrics_token   # the same value as DAMRS_SERVER__METRICS_TOKEN
          static_configs:
            - targets: ["localhost:8080"]
          metric_relabel_configs:
            # Only the gauges CloudWatch needs; per-route HTTP series would be billed as custom metrics.
            - source_labels: [__name__]
              regex: damrs_jobs_ready|damrs_jobs_oldest_ready_age_seconds
              action: keep
processors:
  metricstransform:
    transforms:
      - include: damrs_jobs_ready
        action: update
        new_name: QueuedJobs
      - include: damrs_jobs_oldest_ready_age_seconds
        action: update
        new_name: OldestReadyJobAgeSeconds
  resource:
    attributes:
      # The scrape adds job/instance; the scaling policy reads the metric with no dimensions at all.
      - { key: service.name, action: delete }
      - { key: service.instance.id, action: delete }
exporters:
  awsemf:
    namespace: DamRs
    dimension_rollup_option: NoDimensionRollup
    metric_declarations:
      - dimensions: [[]]
        metric_name_selectors: [QueuedJobs, OldestReadyJobAgeSeconds]
service:
  pipelines:
    metrics:
      receivers: [prometheus]
      processors: [metricstransform, resource]
      exporters: [awsemf]
```

The task role needs `logs:CreateLogStream` and `logs:PutLogEvents` on the EMF log group (`awsemf` publishes
through CloudWatch Logs). Every `damd` task publishes the same fleet-wide number, which is what the scaling
policy expects: it reads the `Average`, and the alarm on the metric going missing reads the `SampleCount`.
The CloudWatch agent's Prometheus support does the same job with its own config shape; either way, check
that `aws cloudwatch get-metric-statistics --namespace DamRs --metric-name QueuedJobs` returns datapoints with
no dimensions before relying on the policy.

## Rate limiting

Off by default. `server.rate_limit_per_second` enables it on the **public** routes only — `/d/{token}`,
`/share/{token}`, `/portal/{key}` — keyed by client address, with `rate_limit_burst` (default 120) for the
burst, because a grid loads sixty thumbnails at once and a limiter tuned only on the sustained rate throttles
the first screen every user sees.

The authenticated API is deliberately **not** address-keyed. A company sits behind one or two egress
addresses, so that would be a limit on the customer as a whole — the whole art department sharing a bucket, and
one bulk upload starving everybody's thumbnails. Authenticated traffic is bounded by a revocable credential
and by the per-tenant quotas instead.

**Behind a proxy, set `server.trusted_proxy_hops`.** It defaults to zero, which trusts nothing but the socket.
A non-zero value counts entries from the *right* of `X-Forwarded-For`, because those are what proxies appended
and a client cannot forge them. Trusting the leftmost entry — the usual mistake — lets anybody claim a fresh
bucket per request, or exhaust somebody else's.

## Virus scanning (M1)

**Required for a real deployment, and off unless configured.** Set `security.clamd_address` to a `clamd`
endpoint. With it unset nothing is scanned, and the startup line saying scanning is enabled is absent — which
is the thing to check after a deploy.

```sh
docker run -d --name clamav -p 3310:3310 clamav/clamav:stable   # or a sidecar in the same pod
# then, on damd and dam-worker:
DAMRS_SECURITY__CLAMD_ADDRESS=clamav:3310
```

Uploads are scanned **before promotion**, so infected bytes never reach a content-addressed key and never
become an asset. Three outcomes:

| Verdict | Result |
|---|---|
| Clean | Promoted as normal. |
| Infected | Upload refused **permanently**, with the signature in the log. The job does not retry — a signature does not change. |
| Unreachable, or a reply we cannot parse | Refused **transiently**. The upload waits in staging and finalises when `clamd` returns. |

A scanner outage therefore **stops ingest** rather than accepting unscanned files. That is deliberate: a
configurable fail-open is the setting that is still switched on a year later. Nothing is lost — verified by
pointing the worker at a dead port, watching the job re-queue with no asset created, then pointing it back and
watching the same upload finalise itself.

**Files larger than `security.max_scan_bytes` (default 100 MB, matching `clamd`'s own `StreamMaxLength`) are
accepted unscanned**, with a warning naming the size. A DAM whose purpose is video masters and layered PSDs
cannot refuse every large file. Say this out loud when somebody asks whether uploads are scanned: the large
ones are not, and what protects them instead is that nothing is executed, derivatives render in a sandbox with
the environment cleared, and delivery is a signed redirect rather than a served file.

Not built: re-scanning existing assets when signatures update. Today a scan happens once, at ingest.

## Content credentials (D13, G1)

Every upload's original is verified on ingest and the result recorded — no configuration needed, because
reading a credential requires no key. `assets.provenance_state` is one of `none`, `valid`, `untrusted` or
`invalid`, and the distinction between the last three matters:

| State | Means |
|---|---|
| `valid` | Verifies **and** chains to a known root. |
| `untrusted` | Signature verifies; nobody recognises the signer. Self-signed certificates land here. |
| `invalid` | The binding fails. Possible tampering — and the manifest is kept, because it is the evidence. |
| `none` | No credential. The common case, and not a claim about anything. |

The manifest is stored as its own object under a tier-exempt key, so it stays verifiable after the master
tiers to Deep Archive.

### Signing derivatives

Set all of these and every rendered derivative carries a manifest chained to its original:

```
DAMRS_SECURITY__SIGNING_CERT_PEM   # leaf certificate followed by its issuers, PEM
DAMRS_SECURITY__SIGNING_KEY_PEM    # PKCS#8 private key ("BEGIN PRIVATE KEY")
DAMRS_SECURITY__SIGNING_ALGORITHM  # es256 by default
DAMRS_SECURITY__TIMESTAMP_AUTHORITY  # optional, and worth having
```

Three requirements that each produce a distinct, actionable error rather than a mystery:

- **The key must be PKCS#8.** `openssl ecparam -genkey` writes SEC1 (`BEGIN EC PRIVATE KEY`); convert it with
  `openssl pkcs8 -topk8 -nocrypt`. The error names the expected PEM label.
- **The certificate must not be self-signed.** C2PA refuses one, so a real chain is needed — a leaf issued by
  a CA, with the leaf first in the file. `keyUsage=critical,digitalSignature` and
  `extendedKeyUsage=emailProtection` on the leaf.
- **The algorithm must match the key.** It is stated rather than sniffed, because a mismatch produces
  manifests that verify nowhere.

Without a timestamp authority, every signature stops verifying the day the certificate expires — nothing
proves the signing happened while it was valid. For an archive that is the difference between provenance and a
decoration with a shelf life.

Signing failures are logged and do not fail the render: a certificate problem should not stop a library from
producing thumbnails. `dam-worker` logs `content credential signing enabled` at startup — the line to check —
and `provenance_gaps` reports assets whose derivatives lack manifests.

Verify what actually reached the bytes rather than trusting a row:

```sh
cargo run -p dam-media --example verify_file -- derivative.jpg image/jpeg
```

`ingredients 1` is the number that matters: it means the derivative names its parent rather than making a
fresh claim about a file that appeared from nowhere.

## Backups (§17, G11)

```sh
docker run --rm damrs:TAG damctl backup                      # every active tenant
docker run --rm damrs:TAG damctl backup --tenant acme        # one
docker run --rm damrs:TAG damctl restore-drill --tenant acme # prove one can be restored
docker run --rm damrs:TAG damctl dr-report                   # exits non-zero if any is unverified
```

`backup` takes a per-tenant logical dump with `pg_dump --format=custom` and uploads it to
`backups/<slug>/<timestamp>-<assets>.dump`, outside every tenant prefix so a lifecycle policy cannot tier a
backup into Glacier. Backups accumulate rather than overwrite: a corruption found on Thursday needs Tuesday's
copy.

`restore-drill` downloads the latest, replays it into a scratch schema, counts the assets against the number
recorded in the key, and drops the scratch schema — then writes `dr_state.last_verified_restore_at`. It is the
only thing that writes that column. A successful backup deliberately does not, because §17's whole argument is
that the gap between "we take backups" and "we have restored one" is where DR plans fail.

The live schema is renamed aside and back rather than restored over, so a drill cannot damage the thing it is
verifying — a dangerous drill is one nobody runs on the data that matters. Verified against a 185-asset
tenant: restored, counted, live schema intact, no leftover schemas.

`dr-report` exits non-zero while any tenant has never been verified, so it works as a check rather than only
as something to read.

**What this is not.** It is not point-in-time recovery. §17's five-minute RPO comes from WAL archiving to S3,
which is infrastructure — a managed Postgres, or `wal-g` alongside it — and an application that reimplemented
it would be a worse version of both. Nor does it back up the bucket: that is S3 versioning and cross-region
replication, which are bucket configuration. What is here is the per-tenant half, which is the half a physical
backup cannot do at all and the reason schema-per-tenant (D2) was chosen.

Run `backup` on a schedule and `restore-drill` on a slower one — weekly is a defensible starting point, since
the number it produces is the RTO you would publish.

## Volumes

`DAMRS_SEARCH__INDEX_ROOT` (default `/home/damrs/data/search`) holds the per-tenant Tantivy indexes. Give it a
volume: rebuilding from Postgres on every restart is a slow start and a cold cache. `damctl reindex --tenant
SLUG` exists for when an index is genuinely lost, which is the case a volume is protecting you from having to
handle during an incident.
