//! The worker never holds a whole original in memory.
//!
//! Scanning, verifying credentials and deriving each read the whole object, and each used to do it with an
//! unranged `get` — the body as one buffer. An original can be a multi-GB master, so one large upload was enough
//! to OOM-kill a worker. These tests put a recording store between the pipeline and the object store and assert
//! the property directly: every read of an object larger than one window is ranged, and no read returns more
//! than [`DOWNLOAD_WINDOW`] bytes. They do not measure memory, which would be flaky and would not say which read
//! was the problem.
//!
//! The recording store does not override `download`, so the default windowed implementation runs through its
//! `get` and every window is seen. S3's own override streams one response instead, and is covered by the
//! store's conformance suite.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use dam_core::{StorageClass, TenantSlug};
use dam_db::{migrate, testing::PostgresHarness};
use dam_store::{
    BlobStore, ByteRange, DOWNLOAD_WINDOW, FakeS3Store, GetOutcome, Key, ResumableStore,
};
use image::{ImageFormat, RgbImage};
use sqlx::PgPool;
use std::io::Cursor;
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

/// One `get` the pipeline made.
#[derive(Debug, Clone)]
struct Read {
    key: String,
    range: Option<ByteRange>,
    bytes: u64,
}

/// A store that remembers every `get`, and otherwise is the fake it wraps.
struct Recording {
    inner: FakeS3Store,
    reads: Mutex<Vec<Read>>,
}

impl Recording {
    fn reads(&self) -> Vec<Read> {
        self.reads.lock().unwrap().clone()
    }

    fn clear(&self) {
        self.reads.lock().unwrap().clear();
    }
}

#[async_trait::async_trait]
impl BlobStore for Recording {
    fn driver(&self) -> &'static str {
        self.inner.driver()
    }
    fn capabilities(&self) -> dam_store::Capabilities {
        self.inner.capabilities()
    }
    fn latency_class(&self) -> dam_core::LatencyClass {
        self.inner.latency_class()
    }
    async fn put(
        &self,
        key: &Key,
        body: bytes::Bytes,
        class: StorageClass,
    ) -> dam_store::Result<dam_store::Placement> {
        self.inner.put(key, body, class).await
    }
    async fn get(&self, key: &Key, range: Option<ByteRange>) -> dam_store::Result<GetOutcome> {
        let outcome = self.inner.get(key, range).await?;
        let bytes = match &outcome {
            GetOutcome::Bytes(body) => body.len() as u64,
            GetOutcome::NotAvailable(_) => 0,
        };
        self.reads.lock().unwrap().push(Read {
            key: key.as_str().to_owned(),
            range,
            bytes,
        });
        Ok(outcome)
    }
    async fn head(&self, key: &Key) -> dam_store::Result<dam_store::ObjectState> {
        self.inner.head(key).await
    }
    async fn delete(&self, key: &Key) -> dam_store::Result<()> {
        self.inner.delete(key).await
    }
    async fn list(&self, prefix: &str, limit: usize) -> dam_store::Result<Vec<Key>> {
        self.inner.list(prefix, limit).await
    }
    async fn transition(&self, key: &Key, to: StorageClass) -> dam_store::Result<()> {
        self.inner.transition(key, to).await
    }
    async fn copy(
        &self,
        from: &Key,
        to: &Key,
        size: u64,
        class: StorageClass,
    ) -> dam_store::Result<()> {
        self.inner.copy(from, to, size, class).await
    }
    async fn restore(
        &self,
        key: &Key,
        tier: dam_core::RestoreTier,
        keep_for: std::time::Duration,
    ) -> dam_store::Result<dam_store::RestoreTicket> {
        self.inner.restore(key, tier, keep_for).await
    }
    async fn presign_get(&self, key: &Key, ttl: std::time::Duration) -> dam_store::Result<String> {
        self.inner.presign_get(key, ttl).await
    }
    async fn presign_put(&self, key: &Key, ttl: std::time::Duration) -> dam_store::Result<String> {
        self.inner.presign_put(key, ttl).await
    }
}

#[async_trait::async_trait]
impl ResumableStore for Recording {
    async fn begin_resumable(&self, key: &Key, class: StorageClass) -> dam_store::Result<String> {
        self.inner.begin_resumable(key, class).await
    }
    async fn upload_resumable_part(
        &self,
        key: &Key,
        upload_id: &str,
        part_number: i32,
        body: bytes::Bytes,
    ) -> dam_store::Result<String> {
        self.inner
            .upload_resumable_part(key, upload_id, part_number, body)
            .await
    }
    async fn finish_resumable(
        &self,
        key: &Key,
        upload_id: &str,
        parts: &[dam_store::resumable::PartRecord],
    ) -> dam_store::Result<()> {
        self.inner.finish_resumable(key, upload_id, parts).await
    }
    async fn abort_resumable(&self, key: &Key, upload_id: &str) -> dam_store::Result<()> {
        self.inner.abort_resumable(key, upload_id).await
    }
}

struct Fixture {
    _pg: PostgresHarness,
    global: PgPool,
    store: Recording,
    slug: TenantSlug,
    tenant_id: Uuid,
}

async fn fixture() -> Fixture {
    let pg = PostgresHarness::start().await.expect("start postgres");
    let url = pg.url();
    migrate::global(&url).await.expect("global");
    migrate::tenant(&url, "t_acme").await.expect("tenant");
    let global = pg.pool().clone();

    let tenant_id: Uuid = sqlx::query_scalar(
        "INSERT INTO dam_global.tenants \
         (id, slug, schema_name, display_name, storage_prefix, status) \
         VALUES (gen_random_uuid(), 'acme', 't_acme', 'Acme', 'acme/', 'active') RETURNING id",
    )
    .fetch_one(&global)
    .await
    .expect("tenant row");
    sqlx::query(
        "INSERT INTO dam_global.storage_pools \
         (id, tenant_id, name, driver, bucket, credentials_ref, latency_class) \
         VALUES (gen_random_uuid(), $1, 'hot', 's3', 'fake', 'test', 'instant')",
    )
    .bind(tenant_id)
    .execute(&global)
    .await
    .expect("storage pool");

    let (inner, _clock) = FakeS3Store::with_test_clock();
    Fixture {
        _pg: pg,
        global,
        store: Recording {
            inner,
            reads: Mutex::new(Vec::new()),
        },
        slug: TenantSlug::new("acme").expect("slug"),
        tenant_id,
    }
}

/// A real JPEG padded past one download window.
///
/// Padded after the end-of-image marker, which every decoder stops at, so it still sniffs, probes and renders
/// as the small picture it is while being an object the pipeline has to read in more than one window.
fn large_jpeg() -> Vec<u8> {
    let mut img = RgbImage::new(96, 64);
    for (x, y, px) in img.enumerate_pixels_mut() {
        px.0 = [(x * 2) as u8, (y * 3) as u8, 128];
    }
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut out, ImageFormat::Jpeg)
        .expect("encode");
    let mut bytes = out.into_inner();
    let target = usize::try_from(DOWNLOAD_WINDOW).unwrap() + 1024 * 1024 + 7;
    bytes.extend((bytes.len()..target).map(|i| (i % 251) as u8));
    bytes
}

/// Stages an upload: a session row plus the bytes at the staging key, through the resumable engine as TUS does.
///
/// One PATCH larger than the minimum part, so the bytes go straight to a part and no tail object is involved.
async fn stage(f: &Fixture, upload_id: &str, bytes: &[u8]) {
    let mut conn = dam_db::TenantConn::begin(&f.global, &f.slug)
        .await
        .expect("tenant conn");
    let mut session = dam_db::uploads::create(
        conn.executor(),
        f.tenant_id,
        upload_id,
        Some(bytes.len() as u64),
        Some("large.jpg"),
        Some("image/jpeg"),
        None,
        None,
    )
    .await
    .expect("session");
    conn.commit().await.expect("commit");

    dam_store::resumable::patch(
        &f.store,
        &mut session,
        0,
        bytes::Bytes::from(bytes.to_vec()),
        StorageClass::Standard,
    )
    .await
    .expect("patch");

    let mut conn = dam_db::TenantConn::begin(&f.global, &f.slug)
        .await
        .expect("tenant conn");
    dam_db::uploads::save(conn.executor(), &session)
        .await
        .expect("save");
    conn.commit().await.expect("commit");
    f.store.clear();
}

/// Every read bounded: ranged, and no more than one window.
fn assert_bounded(reads: &[Read], during: &str) {
    assert!(!reads.is_empty(), "{during}: nothing was read at all");
    for read in reads {
        assert!(
            read.range.is_some(),
            "{during}: an unranged get of {} returned the whole object ({} bytes) as one buffer",
            read.key,
            read.bytes
        );
        assert!(
            read.bytes <= DOWNLOAD_WINDOW,
            "{during}: one get of {} returned {} bytes, more than the {DOWNLOAD_WINDOW}-byte window",
            read.key,
            read.bytes
        );
    }
}

/// A fake `clamd` that accepts one `INSTREAM`, answers clean, and hands back what it was sent.
async fn fake_clamd() -> (String, tokio::task::JoinHandle<Vec<u8>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("addr").to_string();
    let received = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut command = [0u8; 10];
        socket.read_exact(&mut command).await.expect("command");
        assert_eq!(&command, b"zINSTREAM\0");
        let mut body = Vec::new();
        loop {
            let mut length = [0u8; 4];
            socket.read_exact(&mut length).await.expect("length");
            let length = u32::from_be_bytes(length) as usize;
            if length == 0 {
                break;
            }
            let mut chunk = vec![0u8; length];
            socket.read_exact(&mut chunk).await.expect("chunk");
            body.extend_from_slice(&chunk);
        }
        socket.write_all(b"stream: OK\0").await.expect("reply");
        body
    });
    (address, received)
}

/// Finalising (which verifies credentials over the whole original) and deriving (which renders from it) an
/// original bigger than one window. Before the fix both read it with one unranged `get`.
#[tokio::test]
async fn finalising_and_deriving_a_large_original_read_it_a_window_at_a_time() {
    let f = fixture().await;
    let bytes = large_jpeg();
    stage(&f, "large001", &bytes).await;

    let finalised =
        dam_pipeline::finalise::upload(&f.global, &f.store, &f.slug, f.tenant_id, "large001", None)
            .await
            .expect("finalise");
    assert_eq!(finalised.bytes, bytes.len() as i64);
    assert_bounded(&f.store.reads(), "finalising");

    f.store.clear();
    let derived = dam_pipeline::derive::asset(
        &f.global,
        &f.store,
        &f.slug,
        f.tenant_id,
        finalised.asset_id,
        None,
    )
    .await
    .expect("derive");
    assert!(
        derived.has_thumbnail(),
        "the padded JPEG still renders, so the bound is not bought by skipping the work: {derived:?}"
    );
    assert_bounded(&f.store.reads(), "deriving");

    // And the original was read once, whole, for all three profiles — not once per profile.
    let original = Key::original(f.tenant_id, &finalised.content_hash).expect("key");
    let read: u64 = f
        .store
        .reads()
        .iter()
        .filter(|r| r.key == original.as_str())
        .map(|r| r.bytes)
        .sum();
    assert_eq!(
        read,
        bytes.len() as u64,
        "derivation read the original once"
    );
}

/// An upload over the scanner's ceiling is accepted unscanned, decided from `HEAD`, and staging is not
/// downloaded to be told so. The scanner points at a closed port: contacting it at all would fail the
/// finalisation as unreachable.
#[tokio::test]
async fn an_upload_over_the_scan_ceiling_is_not_downloaded_to_be_scanned() {
    let f = fixture().await;
    let bytes = large_jpeg();
    stage(&f, "toolarge001", &bytes).await;

    let scanner = dam_media::antivirus::Scanner::new("127.0.0.1:1", 10);
    dam_pipeline::finalise::upload(
        &f.global,
        &f.store,
        &f.slug,
        f.tenant_id,
        "toolarge001",
        Some(&scanner),
    )
    .await
    .expect("an object over the ceiling is accepted without contacting the scanner");

    let staging = Key::staging(f.tenant_id, "toolarge001").expect("key");
    let unranged: Vec<Read> = f
        .store
        .reads()
        .into_iter()
        .filter(|r| r.key == staging.as_str() && r.range.is_none())
        .collect();
    assert!(
        unranged.is_empty(),
        "staging was read whole to scan an object the scanner would refuse by size: {unranged:?}"
    );
    assert_bounded(&f.store.reads(), "finalising");
}

/// A scanned upload reaches `clamd` byte for byte, streamed from the spooled copy, and that same copy is what
/// the credential check reads — so the original is not downloaded a second time after promotion.
#[tokio::test]
async fn a_scanned_upload_reaches_clamd_whole_and_is_downloaded_once() {
    let f = fixture().await;
    let bytes = large_jpeg();
    stage(&f, "scanned001", &bytes).await;

    let (address, received) = fake_clamd().await;
    let scanner =
        dam_media::antivirus::Scanner::new(address, dam_media::antivirus::DEFAULT_MAX_SCAN_BYTES);
    let finalised = dam_pipeline::finalise::upload(
        &f.global,
        &f.store,
        &f.slug,
        f.tenant_id,
        "scanned001",
        Some(&scanner),
    )
    .await
    .expect("finalise");

    assert!(
        received.await.expect("fake clamd") == bytes,
        "clamd must be sent exactly the staged bytes"
    );
    let reads = f.store.reads();
    assert_bounded(&reads, "finalising");

    // After promotion only the header prefix is read from the original. The credential check reuses the
    // scan's spool rather than downloading the original again.
    let original = Key::original(f.tenant_id, &finalised.content_hash).expect("key");
    let from_original: u64 = reads
        .iter()
        .filter(|r| r.key == original.as_str())
        .map(|r| r.bytes)
        .sum();
    assert!(
        from_original <= 256 * 1024,
        "the original was downloaded again after the scan already had it ({from_original} bytes)"
    );
}
