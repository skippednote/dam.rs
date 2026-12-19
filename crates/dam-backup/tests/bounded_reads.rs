//! A backup and its drill never hold a whole dump in memory.
//!
//! A dump is a tenant's metadata, gigabytes for a large library, and `backup_tenant` used to read it whole off
//! disk into one `put`; `restore_drill` read it whole back with an unranged `get`. These put a recording store
//! between dam-backup and the object store and assert the property on what crosses it: no write carries more
//! than [`dam_backup::UPLOAD_PART`], and every read of the dump is ranged and at most one
//! [`dam_store::DOWNLOAD_WINDOW`]. They do not measure memory, which would be flaky and would not say which
//! call was the problem.
//!
//! The recording store does not override `download`, so the default windowed implementation runs through its
//! `get` and every window is seen.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use dam_core::{StorageClass, TenantSlug};
use dam_db::{migrate, testing::PostgresHarness};
use dam_store::{
    BlobStore, ByteRange, DOWNLOAD_WINDOW, FakeS3Store, GetOutcome, Key, ResumableStore,
};
use std::sync::Mutex;

/// One call that moved bytes.
#[derive(Debug, Clone)]
enum Call {
    Put {
        key: String,
        bytes: u64,
    },
    Part {
        key: String,
        bytes: u64,
    },
    Get {
        key: String,
        range: Option<ByteRange>,
        bytes: u64,
    },
}

/// A store that remembers every call that moved bytes, and otherwise is the fake it wraps.
struct Recording {
    inner: FakeS3Store,
    calls: Mutex<Vec<Call>>,
}

impl Recording {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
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
        self.record(Call::Put {
            key: key.as_str().to_owned(),
            bytes: body.len() as u64,
        });
        self.inner.put(key, body, class).await
    }
    async fn get(&self, key: &Key, range: Option<ByteRange>) -> dam_store::Result<GetOutcome> {
        let outcome = self.inner.get(key, range).await?;
        let bytes = match &outcome {
            GetOutcome::Bytes(body) => body.len() as u64,
            GetOutcome::NotAvailable(_) => 0,
        };
        self.record(Call::Get {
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
        self.record(Call::Part {
            key: key.as_str().to_owned(),
            bytes: body.len() as u64,
        });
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

#[tokio::test]
async fn a_large_dump_is_uploaded_and_restored_a_window_at_a_time() {
    // A missing client tool is a skip with a reason on stdout, as in `roundtrip.rs`.
    let tools = match dam_backup::tools::Toolchain::discover() {
        Ok(tools) => tools,
        Err(error) => {
            println!("SKIPPING the bounded backup test: {error}");
            return;
        }
    };

    let pg = PostgresHarness::start().await.expect("start postgres");
    let url = pg.url();
    migrate::global(&url).await.expect("global");
    migrate::tenant(&url, "t_acme").await.expect("tenant");
    let global = pg.pool().clone();
    let tenant = pg.pool_for_schema("t_acme").await.expect("tenant pool");
    sqlx::query(
        "INSERT INTO dam_global.tenants \
         (id, slug, schema_name, display_name, storage_prefix, status) \
         VALUES (gen_random_uuid(), 'acme', 't_acme', 'Acme', 'acme/', 'active')",
    )
    .execute(&global)
    .await
    .expect("tenant row");
    let slug = TenantSlug::new("acme").expect("slug");

    for n in 0..3 {
        let label = format!("plate-{n}");
        sqlx::query(
            "INSERT INTO assets (id, content_hash, filename, mime, bytes, version_group_id) \
             VALUES (gen_random_uuid(), $1, $2, 'image/jpeg', 10, gen_random_uuid())",
        )
        .bind(blake3::hash(label.as_bytes()).to_hex().to_string())
        .bind(format!("{label}.jpg"))
        .execute(&tenant)
        .await
        .expect("asset");
    }
    // Ballast, so the dump is several parts and several windows. Random hex, because `pg_dump`'s custom
    // format compresses and anything repetitive would shrink to nothing.
    sqlx::query("CREATE TABLE ballast (b text)")
        .execute(&tenant)
        .await
        .expect("ballast table");
    sqlx::query(
        "INSERT INTO ballast \
         SELECT string_agg(md5(random()::text), '') FROM generate_series(1, 1500000)",
    )
    .execute(&tenant)
    .await
    .expect("ballast");

    let store = Recording {
        inner: FakeS3Store::with_test_clock().0,
        calls: Mutex::new(Vec::new()),
    };
    let part = dam_backup::UPLOAD_PART as u64;

    let backup =
        dam_backup::backup_tenant(&global, &store, &tools, &url, &slug, chrono::Utc::now())
            .await
            .expect("backup");
    assert!(
        backup.bytes > 2 * part,
        "the dump must span several parts for this to prove anything: {} bytes",
        backup.bytes
    );

    let writes: Vec<(String, u64)> = store
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Put { key, bytes } | Call::Part { key, bytes } => Some((key, bytes)),
            Call::Get { .. } => None,
        })
        .filter(|(key, _)| *key == backup.key)
        .collect();
    assert!(
        writes.iter().all(|(_, bytes)| *bytes <= part),
        "no write of the dump may carry more than one part: {writes:?}"
    );
    assert_eq!(
        writes.iter().map(|(_, bytes)| bytes).sum::<u64>(),
        backup.bytes,
        "and the parts are the whole dump"
    );

    let drill = dam_backup::restore_drill(&global, &store, &tools, &url, &slug, chrono::Utc::now())
        .await
        .expect("the drill restores the multipart dump");
    assert_eq!(drill.restored_assets, 3);

    let reads: Vec<(Option<ByteRange>, u64)> = store
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Get { key, range, bytes } if key == backup.key => Some((range, bytes)),
            _ => None,
        })
        .collect();
    assert!(!reads.is_empty(), "the drill read the dump");
    assert!(
        reads
            .iter()
            .all(|(range, bytes)| range.is_some() && *bytes <= DOWNLOAD_WINDOW),
        "every read of the dump is ranged and at most one window: {reads:?}"
    );
}
