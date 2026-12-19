//! The worker applies a tenant's `index` jobs together, under one commit.
//!
//! A Tantivy commit costs about as much as adding thousands of documents, and the worker used to make one per
//! job: a bulk import of a thousand assets paid for a thousand commits, and held the tenant's index lock (which
//! every other worker waits on) for every one of them. These drive the real worker loop, `worker::run`, against
//! a real Postgres, and assert on the index itself:
//!
//! - **N jobs for one tenant are one commit.** Counted as segments: each commit that adds documents writes one
//!   new segment, and below eight segments the merge policy leaves them alone, so a fresh index's segment count
//!   is its commit count. The worker's pool here uses the minimum writer budget, which is one indexing thread;
//!   a larger budget splits one commit's documents across threads and so across segments.
//! - **Tenants do not share a batch or a failure.** Each tenant's jobs are their own commit, in their own index,
//!   and a tenant whose lock is held elsewhere fails only its own jobs.
//! - **One bad job does not cost the batch.** An index job whose asset is gone fails on its own and is recorded;
//!   the rest commit.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use dam_core::TenantSlug;
use dam_db::{migrate, testing::PostgresHarness};
use dam_store::FakeS3Store;
use sqlx::PgPool;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

/// The minimum Tantivy accepts per indexing thread, so the writer has exactly one. See the module docs.
const ONE_THREAD: usize = 15 * 1024 * 1024;

struct Fixture {
    pg: PostgresHarness,
    global: PgPool,
}

struct Tenant {
    id: Uuid,
    slug: TenantSlug,
    pool: PgPool,
}

async fn fixture() -> Fixture {
    let pg = PostgresHarness::start().await.expect("start postgres");
    migrate::global(&pg.url()).await.expect("global");
    let global = pg.pool().clone();
    Fixture { pg, global }
}

/// A tenant with its own schema, whose housekeeping chains are already queued for tomorrow so the worker loop
/// does not start them and run them in the middle of a case.
async fn tenant(f: &Fixture, slug: &str) -> Tenant {
    let schema = format!("t_{slug}");
    migrate::tenant(&f.pg.url(), &schema).await.expect("tenant");
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO dam_global.tenants \
         (id, slug, schema_name, display_name, storage_prefix, status) \
         VALUES (gen_random_uuid(), $1, $2, $1, $1 || '/', 'active') RETURNING id",
    )
    .bind(slug)
    .bind(&schema)
    .fetch_one(&f.global)
    .await
    .expect("tenant row");
    let tomorrow = chrono::Duration::days(1);
    dam_pipeline::worker::requeue_usage_rollup(&f.global, id, tomorrow)
        .await
        .expect("metering chain");
    dam_pipeline::worker::requeue_integrity_scrub(&f.global, id, tomorrow)
        .await
        .expect("scrub chain");
    Tenant {
        id,
        slug: TenantSlug::new(slug).expect("slug"),
        pool: f.pg.pool_for_schema(&schema).await.expect("tenant pool"),
    }
}

async fn asset(tenant: &Tenant, filename: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO assets (id, content_hash, filename, mime, bytes, version_group_id) \
         VALUES ($1, $2, $3, 'image/jpeg', 10, $1)",
    )
    .bind(id)
    .bind(blake3::hash(filename.as_bytes()).to_hex().to_string())
    .bind(filename)
    .execute(&tenant.pool)
    .await
    .expect("asset");
    id
}

async fn assets(tenant: &Tenant, n: usize) -> Vec<Uuid> {
    let mut ids = Vec::with_capacity(n);
    for i in 0..n {
        ids.push(asset(tenant, &format!("{}-{i}.jpg", tenant.slug.as_str())).await);
    }
    ids
}

fn root(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("damrs-index-batch-{label}-{}", Uuid::now_v7()))
}

fn context(f: &Fixture, root: &Path) -> dam_pipeline::worker::Context {
    let (store, _clock) = FakeS3Store::with_test_clock();
    dam_pipeline::worker::Context {
        global: f.global.clone(),
        store: Arc::new(store),
        indexes: Arc::new(dam_search::IndexPool::new(
            dam_search::PoolConfig::new(root).with_writer_memory_bytes(ONE_THREAD),
        )),
        sealing: None,
        ai: None,
        scanner: None,
        signing_identity: None,
        worker: "index-batch-test".to_owned(),
        http: reqwest::Client::new(),
    }
}

async fn enqueue(f: &Fixture, tenant: &Tenant, asset_id: Uuid) -> Uuid {
    dam_pipeline::worker::enqueue_index(&f.global, tenant.id, asset_id)
        .await
        .expect("enqueue")
}

/// The worker loop, until the queue has nothing due.
async fn drain(context: &dam_pipeline::worker::Context) {
    dam_pipeline::worker::run(context, std::future::ready(())).await;
}

async fn schema(tenant: &Tenant) -> dam_search::IndexSchema {
    dam_search::IndexSchema::new(dam_db::fields::load(&tenant.pool).await.expect("defs"))
}

/// Segments and documents in a tenant's index, read fresh from disk.
async fn on_disk(root: &Path, tenant: &Tenant) -> (usize, Vec<Uuid>) {
    let schema = schema(tenant).await;
    let pool = dam_search::IndexPool::new(dam_search::PoolConfig::new(root));
    let open = pool.get(&tenant.slug, &schema).await.expect("open");
    let segments = open
        .index()
        .searchable_segment_metas()
        .expect("segments")
        .len();
    let searcher = open.searcher();
    let mut ids = Vec::new();
    for (ordinal, segment) in searcher.segment_readers().iter().enumerate() {
        for doc in segment.doc_ids_alive() {
            let address = tantivy::DocAddress::new(u32::try_from(ordinal).expect("ordinal"), doc);
            let doc: tantivy::TantivyDocument = searcher.doc(address).expect("doc");
            let id = doc
                .get_first(schema.asset_id())
                .and_then(|value| {
                    use tantivy::schema::Value as _;
                    value.as_str().map(str::to_owned)
                })
                .expect("every document has an asset id");
            ids.push(Uuid::parse_str(&id).expect("uuid"));
        }
    }
    ids.sort();
    (segments, ids)
}

async fn state(f: &Fixture, job: Uuid) -> (String, Option<String>) {
    sqlx::query_as("SELECT state, last_error FROM dam_global.jobs WHERE id = $1")
        .bind(job)
        .fetch_one(&f.global)
        .await
        .expect("job row")
}

async fn one_tenants_jobs_are_one_commit(f: &Fixture) {
    // Six, which is more than the worker's claim of four: the rest must come from the top-up, not wait for the
    // next pass and its own commit.
    let t = tenant(f, "burst").await;
    let mut ids = assets(&t, 6).await;
    let mut jobs = Vec::new();
    for id in &ids {
        jobs.push(enqueue(f, &t, *id).await);
    }

    let root = root("burst");
    drain(&context(f, &root)).await;

    let (segments, found) = on_disk(&root, &t).await;
    ids.sort();
    assert_eq!(found, ids, "every asset is searchable");
    assert_eq!(
        segments, 1,
        "six index jobs for one tenant must be one commit, not one each"
    );
    for job in jobs {
        assert_eq!(state(f, job).await.0, "succeeded");
    }
}

async fn tenants_are_batched_apart(f: &Fixture) {
    let a = tenant(f, "apart_a").await;
    let b = tenant(f, "apart_b").await;
    let mut a_ids = assets(&a, 3).await;
    let mut b_ids = assets(&b, 3).await;
    // Interleaved, so a batch that took whatever was next would mix them.
    for (x, y) in a_ids.iter().zip(&b_ids) {
        enqueue(f, &a, *x).await;
        enqueue(f, &b, *y).await;
    }

    let root = root("apart");
    drain(&context(f, &root)).await;

    a_ids.sort();
    b_ids.sort();
    let (a_segments, a_found) = on_disk(&root, &a).await;
    let (b_segments, b_found) = on_disk(&root, &b).await;
    assert_eq!(a_found, a_ids, "a's index holds a's assets and only those");
    assert_eq!(b_found, b_ids, "b's index holds b's assets and only those");
    assert_eq!((a_segments, b_segments), (1, 1), "one commit per tenant");
}

async fn a_missing_asset_fails_alone(f: &Fixture) {
    let t = tenant(f, "partial").await;
    let mut ids = assets(&t, 3).await;
    let mut good = Vec::new();
    for id in &ids {
        good.push(enqueue(f, &t, *id).await);
    }
    // Deleted outright between the enqueue and the run: there is nothing to index, and never will be.
    let gone = enqueue(f, &t, Uuid::now_v7()).await;

    let root = root("partial");
    drain(&context(f, &root)).await;

    let (segments, found) = on_disk(&root, &t).await;
    ids.sort();
    assert_eq!(found, ids, "the other jobs' assets are committed");
    assert_eq!(segments, 1, "and in one commit");
    for job in good {
        assert_eq!(state(f, job).await.0, "succeeded");
    }
    let (state, error) = state(f, gone).await;
    assert_eq!(
        state, "dead",
        "a job whose asset is gone is recorded as failed, permanently, not dropped or retried"
    );
    assert!(
        error
            .as_deref()
            .unwrap_or_default()
            .contains("does not exist"),
        "and says why: {error:?}"
    );
}

async fn a_held_lock_fails_only_its_own_tenant(f: &Fixture) {
    let held = tenant(f, "held").await;
    let free = tenant(f, "free").await;
    let held_ids = assets(&held, 2).await;
    let mut free_ids = assets(&free, 2).await;
    let mut held_jobs = Vec::new();
    for (x, y) in held_ids.iter().zip(&free_ids) {
        held_jobs.push(enqueue(f, &held, *x).await);
        enqueue(f, &free, *y).await;
    }

    // Another process's writer on `held`'s index, kept for the whole run: two pools on one directory are two
    // processes, because Tantivy's lock is a file in the index directory.
    let root = root("lock");
    let other = dam_search::IndexPool::new(
        dam_search::PoolConfig::new(&root).with_writer_memory_bytes(ONE_THREAD),
    );
    let _lock = other
        .writer(&held.slug, &schema(&held).await)
        .await
        .expect("the other process takes held's lock");

    drain(&context(f, &root)).await;

    let (_, found) = on_disk(&root, &free).await;
    free_ids.sort();
    assert_eq!(
        found, free_ids,
        "a busy lock on another tenant blocks nothing here"
    );
    for job in held_jobs {
        let (state, error) = state(f, job).await;
        assert_eq!(
            state, "queued",
            "a busy lock is transient: retried, not dead"
        );
        assert!(
            error
                .as_deref()
                .unwrap_or_default()
                .contains("index writer"),
            "and recorded: {error:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn index_jobs_are_batched_per_tenant() {
    let f = fixture().await;
    one_tenants_jobs_are_one_commit(&f).await;
    tenants_are_batched_apart(&f).await;
    a_missing_asset_fails_alone(&f).await;
    // Last: its held tenant's jobs are requeued with a backoff, and would otherwise run in a later case's loop.
    a_held_lock_fails_only_its_own_tenant(&f).await;
}
