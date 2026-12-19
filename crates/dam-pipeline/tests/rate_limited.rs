//! A job a model provider rate limited waits for the provider, not for the queue's backoff.
//!
//! `dam-ai` reads a 429's `Retry-After` into `ModelError::RateLimited`, and the stages used to flatten that into
//! an ordinary transient failure. The queue then retried on its own 2^n-second clock, and five attempts over
//! about thirty seconds dead-lettered the job while the throttle it was waiting out was still in force. These
//! pin what the worker does with a rate limit instead: run again when the provider said, without spending an
//! attempt, and still go dead eventually if the provider never stops refusing.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use dam_db::jobs::{self, ClaimOptions, Job, JobSpec};
use dam_db::{migrate, testing::PostgresHarness};
use dam_pipeline::worker::{self, Context};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

struct Fixture {
    _pg: PostgresHarness,
    _index: tempfile::TempDir,
    global: PgPool,
    tenant_id: Uuid,
    context: Context,
}

async fn fixture() -> Fixture {
    let pg = PostgresHarness::start().await.expect("start postgres");
    migrate::global(&pg.url()).await.expect("global");
    let global = pg.pool().clone();
    // A tenant row is all the queue needs; nothing here touches a tenant schema.
    let tenant_id: Uuid = sqlx::query_scalar(
        "INSERT INTO dam_global.tenants \
         (id, slug, schema_name, display_name, storage_prefix, status) \
         VALUES (gen_random_uuid(), 'acme', 't_acme', 'Acme', 'acme/', 'active') RETURNING id",
    )
    .fetch_one(&global)
    .await
    .expect("tenant row");
    let index = tempfile::tempdir().expect("index dir");
    let (store, _clock) = dam_store::FakeS3Store::with_test_clock();
    let context = Context {
        global: global.clone(),
        store: Arc::new(store),
        indexes: Arc::new(dam_search::IndexPool::new(dam_search::PoolConfig::new(
            index.path(),
        ))),
        scanner: None,
        signing_identity: None,
        ai: None,
        sealing: None,
        worker: "w".to_owned(),
        http: reqwest::Client::new(),
    };
    Fixture {
        _pg: pg,
        _index: index,
        global,
        tenant_id,
        context,
    }
}

/// Enqueues an `enrich` job and claims it, as the worker would before calling the model.
async fn claimed(f: &Fixture, max_attempts: i32) -> Job {
    let id = jobs::enqueue(
        &f.global,
        JobSpec::new(f.tenant_id, "enrich").max_attempts(max_attempts),
    )
    .await
    .expect("enqueue");
    let job = claim(f).await;
    assert_eq!(job.id, id);
    job
}

/// Claims the one claimable job.
async fn claim(f: &Fixture) -> Job {
    let mut batch = jobs::claim(&f.global, "w", ClaimOptions::default())
        .await
        .expect("claim");
    assert_eq!(batch.len(), 1, "one job is due");
    batch.remove(0)
}

/// `(state, attempts, seconds until run_after)`.
async fn row(f: &Fixture, id: Uuid) -> (String, i32, f64) {
    sqlx::query_as(
        "SELECT state, attempts, extract(epoch FROM run_after - now())::float8 \
         FROM dam_global.jobs WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&f.global)
    .await
    .expect("row")
}

fn throttled(seconds: Option<u64>) -> dam_pipeline::Error {
    dam_pipeline::Error::from(dam_ai::model::ModelError::RateLimited(seconds))
}

#[tokio::test]
async fn a_rate_limited_job_waits_as_long_as_the_provider_asked_without_spending_an_attempt() {
    let f = fixture().await;
    // One attempt: an ordinary transient failure would dead-letter it on the spot.
    let job = claimed(&f, 1).await;

    worker::record_failure(&f.context, &job, &throttled(Some(30)))
        .await
        .expect("record");

    let (state, attempts, wait) = row(&f, job.id).await;
    assert_eq!(state, "queued", "deferred, not dead");
    assert_eq!(attempts, 0, "the throttled call did not spend the attempt");
    assert!(
        (25.0..=31.0).contains(&wait),
        "runs again when the provider said, not on the queue's backoff: {wait}s"
    );
}

#[tokio::test]
async fn the_wait_is_a_minute_without_a_hint_and_never_more_than_fifteen() {
    let f = fixture().await;

    let job = claimed(&f, 5).await;
    worker::record_failure(&f.context, &job, &throttled(None))
        .await
        .expect("record");
    let (_, _, wait) = row(&f, job.id).await;
    assert!((55.0..=61.0).contains(&wait), "no hint: a minute, {wait}s");

    sqlx::query("UPDATE dam_global.jobs SET run_after = now() WHERE id = $1")
        .bind(job.id)
        .execute(&f.global)
        .await
        .expect("due now");
    let job = claim(&f).await;
    worker::record_failure(&f.context, &job, &throttled(Some(6 * 60 * 60)))
        .await
        .expect("record");
    let (_, _, wait) = row(&f, job.id).await;
    assert!(
        (15.0 * 60.0 - 5.0..=15.0 * 60.0 + 1.0).contains(&wait),
        "a six-hour hint is capped at fifteen minutes: {wait}s"
    );
}

#[tokio::test]
async fn a_provider_that_never_stops_refusing_still_dead_letters_the_job() {
    let f = fixture().await;
    let job = claimed(&f, 1).await;
    // A job that has been deferred for longer than the bound.
    sqlx::query(
        "UPDATE dam_global.jobs SET created_at = now() - interval '25 hours' WHERE id = $1",
    )
    .bind(job.id)
    .execute(&f.global)
    .await
    .expect("age the job");

    worker::record_failure(&f.context, &job, &throttled(Some(30)))
        .await
        .expect("record");

    let (state, attempts, _) = row(&f, job.id).await;
    assert_eq!(
        state, "dead",
        "past the bound, a rate limit spends attempts like any failure"
    );
    assert_eq!(attempts, 1);
}
