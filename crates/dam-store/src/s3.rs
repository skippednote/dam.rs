//! `BlobStore` over `aws-sdk-s3`.
//!
//! `aws-sdk-s3` rather than `object_store` (D3): `object_store` hides storage class,
//! `RestoreObject`, and the `x-amz-restore` header — the three things cold tiering is
//! built on.
//!
//! ## Capabilities belong to the backend, not to this code
//!
//! The same driver code talks to AWS, SeaweedFS, Ceph RGW, and Wasabi, and those differ
//! in what they implement. So [`Capabilities`] is set at construction and the caller
//! declares which backend they pointed at. [`S3Store::seaweedfs`] is not a different
//! implementation — it is the same one telling the truth about a narrower server.
//!
//! In particular SeaweedFS **echoes the storage-class header back** without changing
//! behaviour, which is worse than rejecting it for testing purposes: a driver that
//! inferred support from the echo would pass a conformance case while proving nothing.
//! Hence the explicit declaration rather than a probe.

use crate::{
    BatchHandle, BlobStore, ByteRange, Capabilities, Downloaded, Error, GetOutcome, InventoryEntry,
    Key, ObjectState, Placement, RestoreTicket, Result, inventory,
};
use async_trait::async_trait;
use aws_sdk_s3::{
    Client,
    config::{BehaviorVersion, Credentials, Region},
    error::SdkError,
    presigning::PresigningConfig,
    primitives::ByteStream,
    types::{GlacierJobParameters, RestoreRequest, Tier},
};
use aws_sdk_s3control::types::{
    JobManifest, JobManifestFieldName, JobManifestFormat, JobManifestLocation, JobManifestSpec,
    JobOperation, JobReport, JobReportFormat, JobReportScope, S3GlacierJobTier,
    S3InitiateRestoreObjectOperation,
};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use dam_core::{LatencyClass, RestoreState, RestoreTier, StorageClass};
use std::time::Duration;
use tokio::io::{AsyncWrite, AsyncWriteExt};

/// Retries per operation, including the first attempt.
///
/// **`aws_sdk_s3::Config::builder()` applies no retry policy at all** — only `aws_config::defaults()`
/// does, and that is not the path a non-AWS endpoint takes. So every operation against a self-hosted
/// gateway ran with retries disabled, which is exactly backwards: a MinIO or SeaweedFS deployment is
/// more likely to return a transient `500` than AWS is, and a 40-part upload that fails outright on one
/// of them loses the whole upload.
///
/// Found by a test suite failing three separate times on a SeaweedFS `InternalError` whose own response
/// was marked `retryable: true`.
const MAX_ATTEMPTS: u32 = 5;

/// Ceiling on one attempt, so a stalled connection cannot hold a worker forever.
///
/// Per *attempt*, not per operation: a multipart part upload can legitimately take minutes, and a
/// deadline on the whole operation would cancel healthy slow transfers along with dead ones.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(60);

/// How long to wait for the connection itself. Short, because a wrong endpoint should fail fast.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a credential *refresh* may take before the operation carrying it fails.
///
/// The SDK's own default is five seconds (`DEFAULT_LOAD_TIMEOUT` in `aws-smithy-runtime`), and five seconds is
/// not much for the things that sit behind a credential refresh: an SSO token exchange, an STS
/// `AssumeRoleWithWebIdentity`, or IMDS on a loaded instance. It is also invisible until it happens, because a
/// freshly-started process has warm credentials and only starts refreshing an hour later.
///
/// Found against real AWS. A worker that had been up twenty minutes failed every `CopyObject` with
/// `ConnectorError { source: TimedOutError(5s) }` while `PutObject` from earlier in its life had succeeded and
/// the same copy took 0.58 s from the CLI. The five in the error message was this default, not anything about
/// the request — and a restarted worker succeeded immediately, which is the shape of a credential problem
/// wearing a network problem's error.
///
/// Thirty seconds because the failure mode of waiting too long is a slow operation, and the failure mode of
/// waiting too little is a tiering run that dies an hour after it was deployed and blames the network.
const CREDENTIAL_LOAD_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether `endpoint` is plain HTTP, and therefore has no use for a certificate store.
///
/// Not a style question. The SDK's default HTTP client enables the platform native root store, and
/// `aws-smithy-http-client` loads it **once per process** into a `LazyLock`. Two consequences on a
/// self-hosted deployment talking to `http://minio:9000`:
///
/// - it pays a root-store load (about 300ms on macOS) for certificates that can never be consulted; and
/// - if that one load comes back empty — which concurrent macOS keychain reads can cause — then *every*
///   subsequent client construction in the process trips
///   `debug_assert!(valid > 0, "TrustStore configured to enable native roots but no valid root
///   certificates parsed!")`.
///
/// That second one is not theoretical: it took out nine S3 test cases at once, including one that never
/// opens a connection, because the poisoned `LazyLock` is process-wide. A plain-HTTP endpoint gets a
/// connector with no TLS at all, which cannot reach that code.
///
/// An `https://` endpoint keeps the default. An empty trust store there would reject every connection,
/// and a deployment with a private CA needs the platform store to find it.
fn is_plain_http(endpoint: &str) -> bool {
    // Case-insensitive: a scheme is case-insensitive per RFC 3986, and getting this wrong would silently
    // send an `HTTP://` endpoint down the TLS path.
    endpoint.len() >= 7 && endpoint[..7].eq_ignore_ascii_case("http://")
}

/// The account id embedded in an IAM role ARN (`arn:aws:iam::<account>:role/<name>`), or `None` if the ARN
/// is not shaped like one.
///
/// S3 Batch `CreateJob` needs the account id separately from the role ARN it already carries; deriving it
/// from the ARN avoids threading a second value (and a possible mismatch between the two) through the config.
fn account_from_role_arn(arn: &str) -> Option<String> {
    // arn : partition : service : region(empty for iam) : account : resource
    arn.split(':')
        .nth(4)
        .filter(|account| !account.is_empty())
        .map(ToOwned::to_owned)
}

/// The retry and timeout policy, applied to both constructors.
///
/// Stated on the AWS path too, rather than inherited from `aws_config::defaults()`. Two paths with
/// different resilience is the bug this function exists to remove, and one of them being implicit is
/// how it stayed invisible.
fn resilience() -> (
    aws_config::retry::RetryConfig,
    aws_config::timeout::TimeoutConfig,
) {
    (
        aws_config::retry::RetryConfig::standard().with_max_attempts(MAX_ATTEMPTS),
        aws_config::timeout::TimeoutConfig::builder()
            .operation_attempt_timeout(ATTEMPT_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .build(),
    )
}

/// S3-compatible blob store.
#[derive(Debug, Clone)]
pub struct S3Store {
    client: Client,
    bucket: String,
    capabilities: Capabilities,
    latency_class: LatencyClass,
    driver: &'static str,
    /// Whether this store's client can do TLS at all. See [`is_plain_http`].
    tls: bool,
    /// The customer-managed KMS key every object this store writes is encrypted under (G10·3).
    ///
    /// `None` means the bucket's own default applies — SSE-S3, or whatever the operator set on the bucket.
    /// That is the default here because a key id we invented would fail every write, and because most
    /// deployments do not want BYOK.
    sse_kms_key_id: Option<String>,
    /// The S3 key prefix under which S3 Inventory drops its `<date>/manifest.json` reports, or `None`
    /// when no inventory is configured. Set via [`Self::with_inventory_prefix`], which also flips the
    /// `object_inventory` capability — the two are kept in lockstep so the claim never outruns the data.
    inventory_prefix: Option<String>,
    /// The IAM role S3 Batch Operations assumes to run a bulk job, or `None` when none is configured. Set via
    /// [`Self::with_batch_role`], which also flips the `batch_operations` capability — kept in lockstep so the
    /// claim never outruns the role a job cannot run without. The account the job is created in is parsed from
    /// this ARN, so no separate account id is threaded through.
    batch_role_arn: Option<String>,
}

/// Applies the store's encryption choice to a request that creates an object.
///
/// A trait over the three builder types rather than the same two lines at each call site, because there are
/// **eight** paths that create an object — `put`, the small promote copy, the large promote's multipart
/// create, the self-copy that performs a storage-class transition, a second multipart create, the one real
/// uploads go through in `multipart.rs`, the presigned PUT, and the S3 Batch bulk-restore manifest upload —
/// and a write that misses it does not fail. It silently lands under the bucket's default key, which looks
/// exactly like success until somebody audits the bucket. One applicator, applied everywhere, is greppable in
/// a way that eight remembered pairs of lines is not.
pub(crate) trait Encrypted {
    fn encrypted_with(self, key_id: Option<&str>) -> Self;
}

macro_rules! encrypted_builder {
    ($($ty:path),+ $(,)?) => {
        $(impl Encrypted for $ty {
            fn encrypted_with(self, key_id: Option<&str>) -> Self {
                match key_id {
                    // Both headers, and both are needed: `ssekms_key_id` alone is ignored without the
                    // algorithm, so a request carrying only the key id encrypts under the default and reports
                    // success.
                    Some(key) => self
                        .server_side_encryption(aws_sdk_s3::types::ServerSideEncryption::AwsKms)
                        .ssekms_key_id(key),
                    None => self,
                }
            }
        })+
    };
}

encrypted_builder!(
    aws_sdk_s3::operation::put_object::builders::PutObjectFluentBuilder,
    aws_sdk_s3::operation::copy_object::builders::CopyObjectFluentBuilder,
    aws_sdk_s3::operation::create_multipart_upload::builders::CreateMultipartUploadFluentBuilder,
);

impl S3Store {
    /// A store against real AWS S3, using the ambient credential chain.
    pub async fn aws(bucket: &str, region: &str) -> Self {
        let (retry, timeout) = resilience();
        let conf = aws_config::defaults(BehaviorVersion::latest())
            .region(Region::new(region.to_owned()))
            .retry_config(retry)
            .timeout_config(timeout)
            // A credential cache that allows a refresh longer than five seconds. Stated rather than
            // defaulted for the same reason `resilience` is stated: see `CREDENTIAL_LOAD_TIMEOUT` for the
            // failure this prevents, which took a real AWS run to see at all.
            .identity_cache(
                aws_config::identity::IdentityCache::lazy()
                    .load_timeout(CREDENTIAL_LOAD_TIMEOUT)
                    .build(),
            )
            .load()
            .await;
        Self {
            client: Client::new(&conf),
            bucket: bucket.to_owned(),
            // `server_checksums` is deliberately NOT claimed: `put` sets no `checksum_algorithm` and `head`
            // no `checksum_mode`, so real S3 stores and returns no comparable server checksum, and the
            // integrity scrub's checksum cross-check (`verify`, only fires when both sides have one) would
            // silently never run while the flag said it did. The scrub relies on size + a first-byte probe.
            // Earning this back means threading a checksum algorithm through put/multipart/copy and enabling
            // checksum_mode on head — tracked, not done here.
            capabilities: Capabilities {
                server_checksums: false,
                // Off until an inventory prefix is configured. `with_inventory_prefix` flips this to true,
                // because a store that claims `object_inventory` must have somewhere to read the manifest
                // from; without a prefix `inventory()` has nothing to list and returns `Unsupported`.
                object_inventory: false,
                // Off until a batch role is configured. `with_batch_role` flips this to true, because a job
                // cannot run without the IAM role S3 Batch assumes; without it `bulk_restore` has no role to
                // hand `CreateJob` and returns `Unsupported`.
                batch_operations: false,
                ..Capabilities::full()
            },
            latency_class: LatencyClass::Instant,
            driver: "s3",
            // Real AWS is always HTTPS, so the root store is both needed and used.
            tls: true,
            sse_kms_key_id: None,
            inventory_prefix: None,
            batch_role_arn: None,
        }
    }

    /// Encrypt every object this store writes under a customer-managed KMS key (G10·3).
    ///
    /// A builder method rather than a constructor parameter, and that is not laziness: `aws` and
    /// `seaweedfs` are called from several dozen test fixtures, and threading an `Option<String>` through
    /// all of them would be a large diff that hides the seven lines that matter.
    ///
    /// **What this cannot do.** It sets the headers on every write *this process* makes. A presigned PUT is
    /// executed by the browser, and if it does not send the headers that were signed the object lands under
    /// the bucket's default key. The only thing that makes BYOK a guarantee rather than an intention is a
    /// bucket policy denying `s3:PutObject` without the expected key id — `docker/DEPLOY.md` states that as
    /// required, because a deployment that treats it as optional believes it has BYOK and does not.
    /// The same store, writing under a different key (G10·3b).
    ///
    /// A cheap clone: `Client` is internally reference-counted, so this is a handle, not a second connection
    /// pool. That is what makes per-tenant BYOK expressible without a store per tenant held somewhere and
    /// invalidated on rotation — a caller that knows whose write this is derives a store for it, uses it, and
    /// drops it.
    ///
    /// `None` clears the key rather than keeping the current one, so this is total: a caller resolving "this
    /// tenant has no key of its own" gets the bucket default, which is what it asked for. Keeping the
    /// previous key on `None` would silently encrypt one tenant's object under another's, which is the exact
    /// failure per-tenant keys exist to prevent.
    #[must_use]
    pub fn writing_under(&self, key_id: Option<&str>) -> Self {
        let mut derived = self.clone();
        derived.sse_kms_key_id = key_id
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(ToOwned::to_owned);
        derived
    }

    #[must_use]
    pub fn with_sse_kms(mut self, key_id: impl Into<String>) -> Self {
        // Blank means no key, matching what `StorageConfig` does with an empty variable. Without this the two
        // disagree: the config path would produce `None` and a direct call would produce `Some("")`, which
        // sends an empty key id and fails every write with an error naming the key rather than its absence.
        let key_id = key_id.into();
        let trimmed = key_id.trim();
        self.sse_kms_key_id = if trimmed.is_empty() {
            None
        } else if trimmed.len() == key_id.len() {
            Some(key_id)
        } else {
            Some(trimmed.to_owned())
        };
        self
    }

    /// The key every write is encrypted under, if any. Exposed so it is assertable rather than inferred.
    #[must_use]
    pub fn sse_kms_key_id(&self) -> Option<&str> {
        self.sse_kms_key_id.as_deref()
    }

    /// Point this store at an S3 Inventory report and, in the same move, claim the `object_inventory`
    /// capability (§20.2's claim-⇒-implement rule: the flag and the data source flip together, so a store
    /// can never advertise inventory it has no prefix to read).
    ///
    /// `prefix` is the S3 key prefix S3 Inventory writes under — everything before the date component, e.g.
    /// `inventory/damrs-dev/daily`. `inventory()` lists it, takes the lexically-greatest
    /// `<date>/manifest.json` (those names sort chronologically, so that is the newest run), and reads the
    /// data files it names.
    ///
    /// A blank prefix clears both, matching `with_sse_kms`: an empty environment variable reads as "no
    /// inventory", not as a prefix of `""` that would list the whole bucket.
    #[must_use]
    pub fn with_inventory_prefix(mut self, prefix: impl Into<String>) -> Self {
        let prefix = prefix.into();
        let trimmed = prefix.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            self.inventory_prefix = None;
            self.capabilities.object_inventory = false;
        } else {
            self.inventory_prefix = Some(trimmed.to_owned());
            self.capabilities.object_inventory = true;
        }
        self
    }

    /// The inventory prefix this store reads reports from, if any. Exposed so it is assertable.
    #[must_use]
    pub fn inventory_prefix(&self) -> Option<&str> {
        self.inventory_prefix.as_deref()
    }

    /// Give this store the IAM role S3 Batch Operations assumes, and, in the same move, claim the
    /// `batch_operations` capability (§20.2's claim-⇒-implement rule: the flag and the role flip together, so
    /// a store can never advertise batch operations it has no role to run).
    ///
    /// `role_arn` is a full IAM role ARN; the account a job is created in is parsed from it. A blank ARN
    /// clears both, matching `with_inventory_prefix`: an empty environment variable reads as "no batch role".
    #[must_use]
    pub fn with_batch_role(mut self, role_arn: impl Into<String>) -> Self {
        let role_arn = role_arn.into();
        let trimmed = role_arn.trim();
        if trimmed.is_empty() {
            self.batch_role_arn = None;
            self.capabilities.batch_operations = false;
        } else {
            self.batch_role_arn = Some(trimmed.to_owned());
            self.capabilities.batch_operations = true;
        }
        self
    }

    /// The batch role this store creates jobs with, if any. Exposed so it is assertable.
    #[must_use]
    pub fn batch_role_arn(&self) -> Option<&str> {
        self.batch_role_arn.as_deref()
    }

    /// Whether this store's HTTP client has TLS support.
    ///
    /// `false` for a plain-HTTP endpoint, where the client is built without it so the platform root store
    /// is never loaded. Exposed so that decision is assertable rather than inferred from timing.
    pub fn uses_tls(&self) -> bool {
        self.tls
    }

    /// Retry attempts this store is configured for, including the first.
    ///
    /// Exposed so the policy can be asserted. `Config::builder()` silently defaults to no retries, and
    /// nothing about a store with retries disabled looks different until a backend returns a transient
    /// error under load — which is a bad time to find out.
    pub fn max_attempts(&self) -> Option<u32> {
        self.client
            .config()
            .retry_config()
            .map(|c| c.max_attempts())
    }

    /// A store against a non-AWS S3-compatible endpoint with static credentials.
    ///
    /// `force_path_style` is always on: every non-AWS endpoint needs it, and AWS accepts
    /// it, so making it conditional would only create a way to get it wrong.
    pub fn compatible(
        endpoint: &str,
        bucket: &str,
        region: &str,
        access_key: &str,
        secret_key: &str,
        capabilities: Capabilities,
        driver: &'static str,
    ) -> Self {
        let creds = Credentials::new(access_key, secret_key, None, None, "damrs-static");
        let (retry, timeout) = resilience();
        let mut conf = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(region.to_owned()))
            .endpoint_url(endpoint)
            .credentials_provider(creds)
            .force_path_style(true)
            .retry_config(retry)
            .timeout_config(timeout);

        let plain_http = is_plain_http(endpoint);
        if plain_http {
            // See `is_plain_http`. A connector with no TLS, so the native root store is never touched.
            conf = conf.http_client(aws_smithy_http_client::Builder::new().build_http());
        }
        let conf = conf.build();
        Self {
            client: Client::from_conf(conf),
            bucket: bucket.to_owned(),
            capabilities,
            latency_class: LatencyClass::Instant,
            driver,
            tls: !plain_http,
            sse_kms_key_id: None,
            inventory_prefix: None,
            batch_role_arn: None,
        }
    }

    /// A store against SeaweedFS, declaring what SeaweedFS actually implements.
    ///
    /// Versioning and object lock are real here — SeaweedFS refuses a version-scoped
    /// delete under a legal hold, which is the one thing `FakeS3Store` cannot prove,
    /// because the point of object lock is that the *server* says no.
    ///
    /// Storage classes and restore are **not** claimed: the header round-trips but
    /// behaviour is unchanged, so those cases run against the fake and, when a bucket is configured, against
    /// `aws_conformance`. That workflow has never actually executed — no runs, no secrets — so treat the
    /// AWS-side coverage as one recorded manual pass rather than as continuous.
    pub fn seaweedfs(endpoint: &str, bucket: &str, access_key: &str, secret_key: &str) -> Self {
        Self::compatible(
            endpoint,
            bucket,
            "us-east-1",
            access_key,
            secret_key,
            Capabilities {
                storage_classes: false,
                restore: false,
                versioning: true,
                object_lock: true,
                presigned_urls: true,
                ranged_get: true,
                // SeaweedFS does not return a stored checksum on HEAD, so the integrity
                // scrub cannot verify without downloading. Declared honestly rather than
                // assumed — see DECISIONS.md.
                server_checksums: false,
                // SeaweedFS publishes no inventory either.
                object_inventory: false,
                // SeaweedFS has no Batch Operations control plane; bulk restore falls back to the per-object
                // loop.
                batch_operations: false,
            },
            "seaweedfs",
        )
    }

    /// Creates the bucket if absent. Used by the test harness; a deployed bucket is
    /// created by infrastructure, not by the application.
    pub async fn create_bucket(&self) -> Result<()> {
        match self
            .client
            .create_bucket()
            .bucket(&self.bucket)
            .send()
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => {
                let msg = format!("{e:?}");
                // Already existing is success — this is called on every harness start.
                if msg.contains("BucketAlreadyOwnedByYou") || msg.contains("BucketAlreadyExists") {
                    Ok(())
                } else {
                    Err(Error::Backend(format!("create_bucket: {e}")))
                }
            }
        }
    }

    pub(crate) fn client(&self) -> &Client {
        &self.client
    }

    pub(crate) fn bucket_name(&self) -> &str {
        &self.bucket
    }

    /// The `<date>/manifest.json` of the most recent inventory run under `prefix`, or `None` if none has
    /// been delivered yet.
    ///
    /// S3 Inventory names each run's directory with an ISO-8601 timestamp, which sorts chronologically, so
    /// the lexically-greatest `manifest.json` is the newest. Paginated: a bucket keeps every past run, so
    /// the listing outgrows one page within weeks.
    async fn latest_manifest_key(&self, prefix: &str) -> Result<Option<String>> {
        let mut latest: Option<String> = None;
        let mut token: Option<String> = None;
        loop {
            let mut req = self
                .client
                .list_objects_v2()
                .bucket(&self.bucket)
                .prefix(prefix);
            if let Some(t) = &token {
                req = req.continuation_token(t);
            }
            let out = req
                .send()
                .await
                .map_err(|e| Error::Backend(format!("inventory list {prefix}: {e:?}")))?;
            for obj in out.contents() {
                if let Some(k) = obj.key()
                    && k.ends_with("/manifest.json")
                    && latest.as_deref().is_none_or(|cur| k > cur)
                {
                    latest = Some(k.to_owned());
                }
            }
            match out.next_continuation_token() {
                Some(t) if out.is_truncated().unwrap_or(false) => token = Some(t.to_owned()),
                _ => break,
            }
        }
        Ok(latest)
    }

    /// GET one object whole, into memory. Used only for inventory manifests and their gzipped CSV data
    /// files, which are small (kilobytes to low megabytes) relative to the blobs the store otherwise holds.
    async fn get_object_bytes(&self, key: &str) -> Result<Vec<u8>> {
        let out = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(|e| Error::Backend(format!("inventory get {key}: {e:?}")))?;
        let body = out
            .body
            .collect()
            .await
            .map_err(|e| Error::Backend(format!("inventory read {key}: {e}")))?;
        Ok(body.into_bytes().to_vec())
    }

    /// Create the S3 Batch Operations job that restores the objects in an already-uploaded manifest.
    ///
    /// The control plane is a separate service (`s3control`), so it needs its own client. Built here from the
    /// data-plane client's region and the ambient credential chain rather than held on the struct: a bulk
    /// restore is rare (a poll pass creates at most a handful), so one config load per job is cheaper than a
    /// second client on every store clone, of which `writing_under` makes many.
    async fn create_batch_restore_job(
        &self,
        account_id: &str,
        role_arn: &str,
        manifest_arn: &str,
        manifest_etag: &str,
        expiration_in_days: i32,
        glacier_tier: S3GlacierJobTier,
    ) -> Result<String> {
        let region = self.client.config().region().cloned();
        let conf = aws_config::defaults(BehaviorVersion::latest())
            .region(region)
            .load()
            .await;
        let control = aws_sdk_s3control::Client::new(&conf);

        let operation = JobOperation::builder()
            .s3_initiate_restore_object(
                S3InitiateRestoreObjectOperation::builder()
                    .expiration_in_days(expiration_in_days)
                    .glacier_job_tier(glacier_tier)
                    .build(),
            )
            .build();

        let manifest = JobManifest::builder()
            .spec(
                JobManifestSpec::builder()
                    .format(JobManifestFormat::S3BatchOperationsCsv20180820)
                    .fields(JobManifestFieldName::Bucket)
                    .fields(JobManifestFieldName::Key)
                    .build()
                    .map_err(|e| Error::Backend(format!("job manifest spec: {e}")))?,
            )
            .location(
                JobManifestLocation::builder()
                    .object_arn(manifest_arn)
                    .e_tag(manifest_etag)
                    .build()
                    .map_err(|e| Error::Backend(format!("job manifest location: {e}")))?,
            )
            .build();

        // The completion report goes back to the same bucket; it is where a per-object failure is recorded,
        // since the job itself succeeds even when individual restores do not.
        let report = JobReport::builder()
            .enabled(true)
            .bucket(format!("arn:aws:s3:::{}", self.bucket))
            .prefix("batch-reports")
            .format(JobReportFormat::ReportCsv20180820)
            .report_scope(JobReportScope::AllTasks)
            .build();

        let out = control
            .create_job()
            .account_id(account_id)
            .operation(operation)
            .manifest(manifest)
            .report(report)
            .role_arn(role_arn)
            // Low, fixed priority: bulk restore is a background job and must not jump ahead of an operator's
            // ad-hoc batch work sharing the account.
            .priority(10)
            // No console confirmation step — this runs unattended from the worker.
            .confirmation_required(false)
            .client_request_token(uuid::Uuid::new_v4().to_string())
            .send()
            .await
            .map_err(|e| Error::Backend(format!("create batch job: {e:?}")))?;

        out.job_id()
            .map(ToOwned::to_owned)
            .ok_or_else(|| Error::Backend("create batch job returned no job id".to_owned()))
    }

    /// Refuses a call the backend cannot honour, before it reaches the wire.
    ///
    /// A declared capability is the contract (§20.2); a caller that gets `Unsupported`
    /// can degrade, while one that gets a backend-specific 400 has to pattern-match on
    /// error text per backend.
    pub(crate) fn require(&self, have: bool, capability: &'static str) -> Result<()> {
        if have {
            Ok(())
        } else {
            Err(Error::Unsupported {
                driver: self.driver,
                capability,
            })
        }
    }

    /// Server-side copy. Bytes never traverse the client.
    ///
    /// S3 rejects `CopyObject` above 5 GiB, so this is only the small path — see
    /// `content::promote`, which chooses between this and a multipart copy.
    pub async fn copy_object(&self, from: &Key, to: &Key, class: StorageClass) -> Result<()> {
        let mut req = self
            .client
            .copy_object()
            .bucket(&self.bucket)
            // The source is `bucket/key`, URL-encoded. Our keys are hex, UUIDs and slashes,
            // so nothing here needs escaping — but a key that did would silently copy the
            // wrong object, which is why keys are ours and validated (see `Key`).
            .copy_source(format!("{}/{}", self.bucket, from.as_str()))
            .key(to.as_str())
            .encrypted_with(self.sse_kms_key_id());
        if self.capabilities.storage_classes {
            req = req.storage_class(Self::to_sdk_class(class));
        }
        req.send()
            .await
            .map_err(|e| self.map_err(from, &e))
            .map(|_| ())
    }

    /// Server-side copy of a large object, as a multipart upload of ranged part copies.
    ///
    /// `ranges` are inclusive byte ranges covering the whole object, as produced by
    /// `content::copy_part_ranges`. On any failure the upload is aborted, so no orphan parts
    /// are left accruing charges.
    pub async fn copy_object_multipart(
        &self,
        from: &Key,
        to: &Key,
        ranges: &[(u64, u64)],
        class: StorageClass,
    ) -> Result<()> {
        if ranges.is_empty() {
            return Err(Error::Backend(
                "a multipart copy needs at least one part range".into(),
            ));
        }
        let mut create = self
            .client
            .create_multipart_upload()
            .bucket(&self.bucket)
            .key(to.as_str())
            .encrypted_with(self.sse_kms_key_id());
        if self.capabilities.storage_classes {
            create = create.storage_class(Self::to_sdk_class(class));
        }
        let upload_id = create
            .send()
            .await
            .map_err(|e| self.map_err(to, &e))?
            .upload_id()
            .ok_or_else(|| Error::Backend("create_multipart_upload returned no upload id".into()))?
            .to_owned();

        let source = format!("{}/{}", self.bucket, from.as_str());
        let mut parts = Vec::with_capacity(ranges.len());
        for (index, (start, end)) in ranges.iter().enumerate() {
            let part_number = i32::try_from(index + 1)
                .map_err(|_| Error::Backend("part count overflowed".into()))?;
            let copied = self
                .client
                .upload_part_copy()
                .bucket(&self.bucket)
                .key(to.as_str())
                .upload_id(&upload_id)
                .part_number(part_number)
                .copy_source(&source)
                .copy_source_range(format!("bytes={start}-{end}"))
                .send()
                .await;
            match copied {
                Ok(out) => {
                    let e_tag = out
                        .copy_part_result()
                        .and_then(|r| r.e_tag())
                        .ok_or_else(|| {
                            Error::Backend(format!("part {part_number} copy returned no ETag"))
                        })?
                        .to_owned();
                    parts.push(
                        aws_sdk_s3::types::CompletedPart::builder()
                            .part_number(part_number)
                            .e_tag(e_tag)
                            .build(),
                    );
                }
                Err(e) => {
                    // Abort before returning: parts already copied are billed until the
                    // upload is aborted or a lifecycle rule expires it.
                    let _ = self
                        .client
                        .abort_multipart_upload()
                        .bucket(&self.bucket)
                        .key(to.as_str())
                        .upload_id(&upload_id)
                        .send()
                        .await;
                    return Err(self.map_err(from, &e));
                }
            }
        }

        self.client
            .complete_multipart_upload()
            .bucket(&self.bucket)
            .key(to.as_str())
            .upload_id(&upload_id)
            .multipart_upload(
                aws_sdk_s3::types::CompletedMultipartUpload::builder()
                    .set_parts(Some(parts))
                    .build(),
            )
            .send()
            .await
            .map_err(|e| self.map_err(to, &e))
            .map(|_| ())
    }

    /// Renders a bucket-level SDK error with its cause.
    ///
    /// `Display` on `SdkError` is just "service error" — the code and message live in the
    /// `Debug` rendering, and an operator reading a log needs them.
    pub(crate) fn op_err<E: std::fmt::Debug>(
        &self,
        op: &str,
        e: &SdkError<E, impl std::fmt::Debug>,
    ) -> Error {
        Error::Backend(format!("{}: {op}: {e:?}", self.driver))
    }

    /// Maps an SDK error to ours, distinguishing the three cases that need different
    /// handling: absent, archived, and everything else.
    pub(crate) fn map_err<E: std::fmt::Debug>(
        &self,
        key: &Key,
        e: &SdkError<E, impl std::fmt::Debug>,
    ) -> Error {
        let rendered = format!("{e:?}");
        if rendered.contains("NoSuchKey")
            || rendered.contains("NotFound")
            || rendered.contains("status: 404")
        {
            return Error::NotFound(key.as_str().to_owned());
        }
        if rendered.contains("InvalidObjectState") {
            // The archived case. Kept distinct because the caller's next move is to
            // request a restore and wait, not to give up.
            return Error::NotRestored {
                key: key.as_str().to_owned(),
                class: StorageClass::Glacier,
            };
        }
        Error::Backend(format!("{}: {rendered}", self.driver))
    }

    /// Parses the `x-amz-restore` header.
    ///
    /// Two shapes, and the difference is the whole point:
    ///   `ongoing-request="true"`                                    -> in progress
    ///   `ongoing-request="false", expiry-date="Fri, 1 Aug 2026 ..."` -> available until
    ///
    /// A missing header means no restore was ever requested, which is distinct from one
    /// that has expired — an expired restore can be re-requested at a known cost, while
    /// an absent one may mean the object was never archived at all.
    fn parse_restore(header: Option<&str>) -> (RestoreState, Option<DateTime<Utc>>) {
        let Some(h) = header else {
            return (RestoreState::None, None);
        };
        if h.contains("ongoing-request=\"true\"") {
            return (RestoreState::Ongoing, None);
        }
        let expiry = h
            .split("expiry-date=")
            .nth(1)
            .map(|s| s.trim().trim_matches('"'))
            .and_then(|s| DateTime::parse_from_rfc2822(s).ok())
            .map(|d| d.with_timezone(&Utc));
        match expiry {
            Some(e) if e > Utc::now() => (RestoreState::Available, Some(e)),
            Some(_) => (RestoreState::Expired, None),
            // `ongoing-request="false"` with an unparseable expiry: the restore finished
            // but we cannot tell for how long. Reporting Available without an expiry
            // would violate the invariant the database enforces, so it is Expired —
            // pessimistic, and a re-request is cheap relative to a wrong answer.
            None => (RestoreState::Expired, None),
        }
    }

    fn to_sdk_class(class: StorageClass) -> aws_sdk_s3::types::StorageClass {
        aws_sdk_s3::types::StorageClass::from(class.as_s3())
    }

    /// The ticket for an object a read found archived, from its `HEAD`.
    async fn cold_ticket(&self, key: &Key) -> Result<RestoreTicket> {
        let state = self.head(key).await?;
        Ok(RestoreTicket {
            class: state.storage_class,
            state: state.restore_state,
            tier: None,
            eta: None,
            expires_at: state.restore_expires_at,
        })
    }

    fn from_sdk_class(class: Option<&aws_sdk_s3::types::StorageClass>) -> StorageClass {
        // S3 omits the header for STANDARD, so absent means Standard rather than unknown.
        class
            .map(|c| c.as_str())
            .unwrap_or("STANDARD")
            .parse()
            .unwrap_or(StorageClass::Standard)
    }

    fn to_sdk_tier(tier: RestoreTier) -> Tier {
        match tier {
            RestoreTier::Expedited => Tier::Expedited,
            RestoreTier::Standard => Tier::Standard,
            RestoreTier::Bulk => Tier::Bulk,
        }
    }
}

#[async_trait]
impl BlobStore for S3Store {
    fn driver(&self) -> &'static str {
        self.driver
    }

    fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    fn latency_class(&self) -> LatencyClass {
        self.latency_class
    }

    async fn put(&self, key: &Key, body: Bytes, class: StorageClass) -> Result<Placement> {
        let size = body.len() as u64;
        let checksum = blake3::hash(&body).to_hex().to_string();

        let mut req = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(key.as_str())
            .body(ByteStream::from(body))
            .encrypted_with(self.sse_kms_key_id());

        // Only send the header when the backend honours it. Sending it to a backend that
        // merely echoes it back would make `head` report a class the object is not
        // actually in, which is exactly the confusion the capability flag exists to
        // prevent.
        if self.capabilities.storage_classes {
            req = req.storage_class(Self::to_sdk_class(class));
        }

        let out = req.send().await.map_err(|e| self.map_err(key, &e))?;

        Ok(Placement {
            key: key.clone(),
            size,
            storage_class: if self.capabilities.storage_classes {
                class
            } else {
                StorageClass::Standard
            },
            etag: out.e_tag().map(str::to_owned),
            checksum: Some(checksum),
            version_id: out.version_id().map(str::to_owned),
        })
    }

    async fn get(&self, key: &Key, range: Option<ByteRange>) -> Result<GetOutcome> {
        let mut req = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key.as_str());
        if let Some(r) = range {
            req = req.range(r.as_header());
        }

        match req.send().await {
            Ok(out) => {
                let data = out
                    .body
                    .collect()
                    .await
                    .map_err(|e| Error::Backend(format!("reading body: {e}")))?;
                Ok(GetOutcome::Bytes(data.into_bytes()))
            }
            Err(e) => {
                // An archived object is a normal outcome, not an error — turn
                // InvalidObjectState back into a ticket so the caller sees the same
                // shape it does from every other driver.
                match self.map_err(key, &e) {
                    Error::NotRestored { .. } => {
                        Ok(GetOutcome::NotAvailable(self.cold_ticket(key).await?))
                    }
                    other => Err(other),
                }
            }
        }
    }

    /// One `GET`, streamed into the sink as the body arrives.
    ///
    /// Overrides the windowed default because S3 already streams a response: one request whose body is
    /// written a frame at a time holds no more than the default does, and costs one round trip instead of one
    /// per window. Never `collect()` here — that is the whole-object buffer this method exists to avoid.
    async fn download(
        &self,
        key: &Key,
        sink: &mut (dyn AsyncWrite + Send + Unpin),
    ) -> Result<Downloaded> {
        let out = match self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key.as_str())
            .send()
            .await
        {
            Ok(out) => out,
            Err(e) => {
                return match self.map_err(key, &e) {
                    Error::NotRestored { .. } => {
                        Ok(Downloaded::NotAvailable(self.cold_ticket(key).await?))
                    }
                    other => Err(other),
                };
            }
        };

        let mut body = out.body;
        let mut written = 0u64;
        while let Some(frame) = body
            .try_next()
            .await
            .map_err(|e| Error::Backend(format!("reading body: {e}")))?
        {
            sink.write_all(&frame)
                .await
                .map_err(|e| Error::Backend(format!("writing {key} to the local sink: {e}")))?;
            written += frame.len() as u64;
        }
        sink.flush()
            .await
            .map_err(|e| Error::Backend(format!("flushing {key} to the local sink: {e}")))?;
        Ok(Downloaded::Written(written))
    }

    async fn head(&self, key: &Key) -> Result<ObjectState> {
        let out = self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(key.as_str())
            .send()
            .await
            .map_err(|e| self.map_err(key, &e))?;

        let (restore_state, restore_expires_at) = Self::parse_restore(out.restore());

        Ok(ObjectState {
            size: out.content_length().unwrap_or(0).max(0) as u64,
            storage_class: Self::from_sdk_class(out.storage_class()),
            restore_state,
            restore_expires_at,
            etag: out.e_tag().map(str::to_owned),
            checksum: if self.capabilities.server_checksums {
                out.checksum_sha256()
                    .or_else(|| out.checksum_crc32_c())
                    .map(str::to_owned)
            } else {
                None
            },
            last_modified: out
                .last_modified()
                .and_then(|t| DateTime::from_timestamp(t.secs(), 0)),
        })
    }

    async fn delete(&self, key: &Key) -> Result<()> {
        // S3 returns 204 for a missing key, so this is idempotent without extra work —
        // which the purge worker relies on when retrying.
        self.client
            .delete_object()
            .bucket(&self.bucket)
            .key(key.as_str())
            .send()
            .await
            .map_err(|e| self.map_err(key, &e))?;
        Ok(())
    }

    async fn list(&self, prefix: &str, limit: usize) -> Result<Vec<Key>> {
        let out = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(prefix)
            .max_keys(i32::try_from(limit).unwrap_or(i32::MAX))
            .send()
            .await
            .map_err(|e| Error::Backend(format!("list {prefix}: {e:?}")))?;

        // S3 returns keys lexicographically, which the import reconciler depends on.
        out.contents()
            .iter()
            .filter_map(|o| o.key())
            .map(|k| Key::new(k.to_owned()))
            .collect()
    }

    /// Read the whole object listing from the most recent S3 Inventory report.
    ///
    /// This is the one-manifest-read side of the integrity scrub: instead of a HEAD per placement to learn
    /// size and class, the scrub reads the daily inventory once and looks each placement up in it. The
    /// first-byte probe still runs per placement (see `dam_pipeline::integrity`), because a manifest lists a
    /// size it cannot prove the object still has.
    async fn inventory(&self) -> Result<Vec<InventoryEntry>> {
        let prefix = self.inventory_prefix.as_deref().ok_or(Error::Unsupported {
            driver: "s3",
            capability: "object inventory",
        })?;
        let Some(manifest_key) = self.latest_manifest_key(prefix).await? else {
            // Configured but nothing delivered yet — the first report lands up to ~24h after the inventory
            // is created. Empty rather than an error so the scrub verifies nothing this run instead of
            // failing; the next run, once a manifest exists, does the work.
            return Ok(Vec::new());
        };
        let manifest = inventory::parse_manifest(&self.get_object_bytes(&manifest_key).await?)?;
        let mut entries = Vec::new();
        for file in &manifest.files {
            let gz = self.get_object_bytes(&file.key).await?;
            entries.extend(inventory::entries_from_gzipped_csv(
                &manifest.file_schema,
                &gz,
            )?);
        }
        Ok(entries)
    }

    async fn transition(&self, key: &Key, to: StorageClass) -> Result<()> {
        if !self.capabilities.storage_classes {
            return Err(Error::Unsupported {
                driver: self.driver,
                capability: "storage class transitions",
            });
        }
        // A self-copy with a new storage class is how S3 transitions an object; there is
        // no dedicated API. The object keeps its key and its content.
        self.client
            .copy_object()
            .bucket(&self.bucket)
            .key(key.as_str())
            .copy_source(format!("{}/{}", self.bucket, key.as_str()))
            .storage_class(Self::to_sdk_class(to))
            // Re-stated on a transition, not inherited. `MetadataDirective::Copy` carries metadata across;
            // it does not carry the encryption choice, so a transition without this rewrites the object
            // under the bucket default and silently drops the customer's key.
            .encrypted_with(self.sse_kms_key_id())
            .metadata_directive(aws_sdk_s3::types::MetadataDirective::Copy)
            .send()
            .await
            .map_err(|e| self.map_err(key, &e))?;
        Ok(())
    }

    async fn restore(
        &self,
        key: &Key,
        tier: RestoreTier,
        keep_for: Duration,
    ) -> Result<RestoreTicket> {
        if !self.capabilities.restore {
            return Err(Error::Unsupported {
                driver: self.driver,
                capability: "RestoreObject",
            });
        }

        let state = self.head(key).await?;
        if !tier.is_available_for(state.storage_class) {
            return Err(Error::Backend(format!(
                "{tier} retrieval is not available for {}",
                state.storage_class
            )));
        }

        // S3 counts keep-warm in whole days, minimum 1.
        let days = i32::try_from(keep_for.as_secs() / 86_400)
            .unwrap_or(1)
            .max(1);
        let request = RestoreRequest::builder()
            .days(days)
            .glacier_job_parameters(
                GlacierJobParameters::builder()
                    .tier(Self::to_sdk_tier(tier))
                    .build()
                    .map_err(|e| Error::Backend(format!("glacier job parameters: {e}")))?,
            )
            .build();

        match self
            .client
            .restore_object()
            .bucket(&self.bucket)
            .key(key.as_str())
            .restore_request(request)
            .send()
            .await
        {
            Ok(_) => {}
            Err(e) => {
                let rendered = format!("{e:?}");
                // A restore already in flight returns RestoreAlreadyInProgress. That is a
                // no-op, not a failure — and treating it as one would let a UI retry turn
                // into a second charge.
                if !rendered.contains("RestoreAlreadyInProgress") {
                    return Err(self.map_err(key, &e));
                }
            }
        }

        let after = self.head(key).await?;
        Ok(RestoreTicket {
            class: after.storage_class,
            state: match after.restore_state {
                // S3 reports nothing until the request registers; the caller asked for a
                // restore, so Requested is more truthful than None.
                RestoreState::None => RestoreState::Requested,
                other => other,
            },
            tier: Some(tier),
            eta: Some(
                Utc::now()
                    + chrono::Duration::from_std(tier.expected_wait(after.storage_class))
                        .unwrap_or_else(|_| chrono::Duration::hours(12)),
            ),
            expires_at: after.restore_expires_at,
        })
    }

    async fn bulk_restore(
        &self,
        keys: &[Key],
        tier: RestoreTier,
        keep_for: Duration,
    ) -> Result<BatchHandle> {
        let Some(role_arn) = self.batch_role_arn.as_deref() else {
            return Err(Error::Unsupported {
                driver: self.driver,
                capability: "batch operations",
            });
        };
        if keys.is_empty() {
            return Err(Error::Backend(
                "bulk_restore called with no keys".to_owned(),
            ));
        }

        // S3 Batch restore runs at STANDARD or BULK only; Expedited is a single-object urgency the pipeline
        // never routes here. Refused rather than silently downgraded — answering an Expedited request with a
        // slower tier and no explanation is the §6.5 failure this avoids.
        let glacier_tier = match tier {
            RestoreTier::Standard => S3GlacierJobTier::Standard,
            RestoreTier::Bulk => S3GlacierJobTier::Bulk,
            RestoreTier::Expedited => {
                return Err(Error::Unsupported {
                    driver: self.driver,
                    capability: "expedited batch restore",
                });
            }
        };
        // S3 counts keep-warm in whole days, minimum 1 — same rule as the single `restore`.
        let days = i32::try_from(keep_for.as_secs() / 86_400)
            .unwrap_or(1)
            .max(1);
        let account_id = account_from_role_arn(role_arn).ok_or_else(|| {
            Error::Backend(format!("batch role ARN has no account id: {role_arn}"))
        })?;

        // The manifest is one `bucket,key` line per object. dam's keys are content-addressed under URL-safe
        // prefixes, so they need neither CSV quoting nor URL-encoding; a key with a comma would need both,
        // and none exist. Uploaded under a dedicated prefix so the lifecycle and the scrub can ignore it.
        let manifest_body = keys
            .iter()
            .map(|k| format!("{},{}", self.bucket, k.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        let manifest_key = format!("batch-manifests/restore-{}.csv", uuid::Uuid::new_v4());
        let put = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(&manifest_key)
            .body(ByteStream::from(Bytes::from(manifest_body)))
            .encrypted_with(self.sse_kms_key_id())
            .send()
            .await
            .map_err(|e| Error::Backend(format!("bulk_restore manifest put: {e:?}")))?;
        let manifest_etag = put
            .e_tag()
            .ok_or_else(|| Error::Backend("bulk_restore manifest put returned no ETag".to_owned()))?
            .to_owned();
        let manifest_arn = format!("arn:aws:s3:::{}/{}", self.bucket, manifest_key);

        let job_id = self
            .create_batch_restore_job(
                &account_id,
                role_arn,
                &manifest_arn,
                &manifest_etag,
                days,
                glacier_tier,
            )
            .await?;
        Ok(BatchHandle { job_id })
    }

    async fn copy(&self, from: &Key, to: &Key, size: u64, class: StorageClass) -> Result<()> {
        // The threshold lives here, not in the caller: 5 GiB is S3's limit, and a driver for
        // a backend with a different one would choose differently.
        let ranges = crate::content::copy_part_ranges(size, crate::content::MAX_COPY_PART);
        if ranges.is_empty() {
            self.copy_object(from, to, class).await
        } else {
            self.copy_object_multipart(from, to, &ranges, class).await
        }
    }

    async fn presign_get(&self, key: &Key, ttl: Duration) -> Result<String> {
        let cfg = PresigningConfig::expires_in(ttl)
            .map_err(|e| Error::Backend(format!("presigning config: {e}")))?;
        let req = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key.as_str())
            .presigned(cfg)
            .await
            .map_err(|e| Error::Backend(format!("presign get: {e:?}")))?;
        Ok(req.uri().to_owned())
    }

    async fn presign_put(&self, key: &Key, ttl: Duration) -> Result<String> {
        let cfg = PresigningConfig::expires_in(ttl)
            .map_err(|e| Error::Backend(format!("presigning config: {e}")))?;
        let req = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(key.as_str())
            // Signed into the URL, so the client *may* satisfy it — and the client is what executes this
            // request, so it can also decline to. See `with_sse_kms`: the bucket policy is the enforcement,
            // this is the cooperation.
            .encrypted_with(self.sse_kms_key_id())
            .presigned(cfg)
            .await
            .map_err(|e| Error::Backend(format!("presign put: {e:?}")))?;
        Ok(req.uri().to_owned())
    }
}

#[async_trait]
impl crate::ResumableStore for S3Store {
    async fn begin_resumable(&self, key: &Key, class: StorageClass) -> Result<String> {
        let mut req = self
            .client
            .create_multipart_upload()
            .bucket(&self.bucket)
            .key(key.as_str())
            .encrypted_with(self.sse_kms_key_id());
        if self.capabilities.storage_classes {
            req = req.storage_class(Self::to_sdk_class(class));
        }
        req.send()
            .await
            .map_err(|e| self.map_err(key, &e))?
            .upload_id()
            .map(str::to_owned)
            .ok_or_else(|| Error::Backend("create_multipart_upload returned no upload id".into()))
    }

    async fn upload_resumable_part(
        &self,
        key: &Key,
        upload_id: &str,
        part_number: i32,
        body: Bytes,
    ) -> Result<String> {
        self.client
            .upload_part()
            .bucket(&self.bucket)
            .key(key.as_str())
            .upload_id(upload_id)
            .part_number(part_number)
            .body(ByteStream::from(body))
            .send()
            .await
            .map_err(|e| self.map_err(key, &e))?
            .e_tag()
            .map(str::to_owned)
            .ok_or_else(|| {
                // Without the ETag the upload cannot be completed, and the session has no way
                // to record the part — so the caller must retry it rather than carry on.
                Error::Backend(format!("part {part_number} of {key} returned no ETag"))
            })
    }

    async fn finish_resumable(
        &self,
        key: &Key,
        upload_id: &str,
        parts: &[crate::resumable::PartRecord],
    ) -> Result<()> {
        if parts.is_empty() {
            return Err(Error::Backend(format!(
                "refusing to complete {key} with no parts"
            )));
        }
        let completed: Vec<_> = parts
            .iter()
            .map(|p| {
                aws_sdk_s3::types::CompletedPart::builder()
                    .part_number(p.number)
                    .e_tag(&p.etag)
                    .build()
            })
            .collect();
        self.client
            .complete_multipart_upload()
            .bucket(&self.bucket)
            .key(key.as_str())
            .upload_id(upload_id)
            .multipart_upload(
                aws_sdk_s3::types::CompletedMultipartUpload::builder()
                    .set_parts(Some(completed))
                    .build(),
            )
            .send()
            .await
            .map_err(|e| self.map_err(key, &e))
            .map(|_| ())
    }

    async fn abort_resumable(&self, key: &Key, upload_id: &str) -> Result<()> {
        match self
            .client
            .abort_multipart_upload()
            .bucket(&self.bucket)
            .key(key.as_str())
            .upload_id(upload_id)
            .send()
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => {
                // An upload the server has already forgotten is the desired end state, so a
                // retried cleanup must not fail.
                if format!("{e:?}").contains("NoSuchUpload") {
                    Ok(())
                } else {
                    Err(self.map_err(key, &e))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_in_progress_restore_is_parsed_as_ongoing() {
        let (state, expiry) = S3Store::parse_restore(Some("ongoing-request=\"true\""));
        assert_eq!(state, RestoreState::Ongoing);
        assert!(expiry.is_none());
    }

    #[test]
    fn a_completed_restore_with_a_future_expiry_is_available() {
        let future = (Utc::now() + chrono::Duration::days(3)).to_rfc2822();
        let header = format!("ongoing-request=\"false\", expiry-date=\"{future}\"");
        let (state, expiry) = S3Store::parse_restore(Some(&header));
        assert_eq!(state, RestoreState::Available);
        assert!(
            expiry.is_some(),
            "an Available restore must carry an expiry"
        );
    }

    #[test]
    fn a_completed_restore_with_a_past_expiry_is_expired() {
        let past = (Utc::now() - chrono::Duration::days(1)).to_rfc2822();
        let header = format!("ongoing-request=\"false\", expiry-date=\"{past}\"");
        assert_eq!(
            S3Store::parse_restore(Some(&header)).0,
            RestoreState::Expired
        );
    }

    #[test]
    fn no_header_means_no_restore_was_ever_requested() {
        assert_eq!(S3Store::parse_restore(None).0, RestoreState::None);
    }

    #[test]
    fn an_unparseable_expiry_is_treated_pessimistically() {
        // Reporting Available without an expiry would violate the invariant the database
        // enforces, so an unreadable expiry becomes Expired. A re-request is cheap
        // relative to handing out a URL that 403s.
        let header = "ongoing-request=\"false\", expiry-date=\"not a date\"";
        assert_eq!(
            S3Store::parse_restore(Some(header)).0,
            RestoreState::Expired
        );
    }

    #[test]
    fn an_absent_storage_class_header_means_standard() {
        assert_eq!(S3Store::from_sdk_class(None), StorageClass::Standard);
    }

    #[test]
    fn storage_classes_round_trip_through_the_sdk_type() {
        for c in [
            StorageClass::Standard,
            StorageClass::GlacierIr,
            StorageClass::DeepArchive,
        ] {
            let sdk = S3Store::to_sdk_class(c);
            assert_eq!(S3Store::from_sdk_class(Some(&sdk)), c);
        }
    }
}
