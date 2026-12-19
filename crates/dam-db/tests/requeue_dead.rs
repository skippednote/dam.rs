//! Sending dead jobs back to the queue (`damctl requeue-dead`).
//!
//! The queue dead-letters a job once its attempts are spent and never looks at it again, which is right while the
//! cause persists and wrong once somebody has fixed it. These pin what a requeue may and may not touch: only the
//! dead jobs the filter names, with their attempts reset, never colliding with the same work already live, and
//! nothing at all on a dry run.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use dam_db::{
    jobs::{self, ClaimOptions, DeadFilter, JobSpec},
    migrate,
    testing::PostgresHarness,
};
use sqlx::PgPool;
use uuid::Uuid;

/// A queue with two tenants. Tenant rows are all the queue needs; nothing here touches a tenant schema.
async fn queue_db() -> (PostgresHarness, PgPool, Uuid, Uuid) {
    let pg = PostgresHarness::start().await.expect("start");
    migrate::global(&pg.url()).await.expect("global");
    let pool = pg.pool().clone();
    let mut ids = Vec::new();
    for slug in ["acme", "globex"] {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO dam_global.tenants \
             (id, slug, schema_name, display_name, storage_prefix, status) \
             VALUES (gen_random_uuid(), $1, 't_' || $1, $1, $1 || '/', 'active') RETURNING id",
        )
        .bind(slug)
        .fetch_one(&pool)
        .await
        .expect("tenant row");
        ids.push(id);
    }
    (pg, pool, ids[0], ids[1])
}

/// Enqueues a one-attempt job and runs it to `dead`.
async fn dead(pool: &PgPool, spec: JobSpec) -> Uuid {
    let id = jobs::enqueue(pool, spec.max_attempts(1))
        .await
        .expect("enqueue");
    // Claim until this job is the one claimed; other queued jobs in a test stay queued for it to see.
    let claimed = jobs::claim(
        pool,
        "w",
        ClaimOptions {
            limit: 100,
            ..ClaimOptions::default()
        },
    )
    .await
    .expect("claim");
    for job in &claimed {
        if job.id == id {
            jobs::fail(pool, job.id, "provider down")
                .await
                .expect("fail");
        } else {
            // Put anything else back the way it was, so a test's live jobs stay live.
            sqlx::query(
                "UPDATE dam_global.jobs SET state = 'queued', attempts = attempts - 1, locked_by = NULL, \
                 lease_expires_at = NULL WHERE id = $1",
            )
            .bind(job.id)
            .execute(pool)
            .await
            .expect("unclaim");
        }
    }
    assert_eq!(state(pool, id).await.0, "dead", "set-up: the job died");
    id
}

async fn state(pool: &PgPool, id: Uuid) -> (String, i32, Option<String>) {
    sqlx::query_as("SELECT state, attempts, last_error FROM dam_global.jobs WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("row")
}

#[tokio::test]
async fn a_dry_run_reports_and_changes_nothing() {
    let (_pg, pool, acme, _) = queue_db().await;
    let id = dead(&pool, JobSpec::new(acme, "enrich")).await;

    let preview = jobs::requeue_dead(&pool, &DeadFilter::default(), false)
        .await
        .expect("dry run");
    assert_eq!(preview.by_kind, vec![(acme, "enrich".to_owned(), 1)]);
    assert_eq!(preview.held_back, 0);
    assert_eq!(state(&pool, id).await.0, "dead", "a dry run wrote nothing");
}

#[tokio::test]
async fn a_requeued_job_runs_again_with_its_attempts_reset() {
    let (_pg, pool, acme, _) = queue_db().await;
    let id = dead(&pool, JobSpec::new(acme, "enrich")).await;

    let done = jobs::requeue_dead(&pool, &DeadFilter::default(), true)
        .await
        .expect("requeue");
    assert_eq!(done.total(), 1);

    let (now, attempts, last_error) = state(&pool, id).await;
    assert_eq!(now, "queued");
    assert_eq!(attempts, 0, "a full attempt budget, not the spent one");
    assert_eq!(
        last_error.as_deref(),
        Some("provider down"),
        "why it died is kept"
    );

    let claimed = jobs::claim(&pool, "w", ClaimOptions::default())
        .await
        .expect("claim");
    assert_eq!(
        claimed.iter().map(|j| j.id).collect::<Vec<_>>(),
        vec![id],
        "claimable now, not after a backoff"
    );
}

#[tokio::test]
async fn the_filter_limits_the_requeue_to_one_tenant_and_kind() {
    let (_pg, pool, acme, globex) = queue_db().await;
    let target = dead(&pool, JobSpec::new(acme, "enrich")).await;
    let other_kind = dead(&pool, JobSpec::new(acme, "derive")).await;
    let other_tenant = dead(&pool, JobSpec::new(globex, "enrich")).await;

    let done = jobs::requeue_dead(
        &pool,
        &DeadFilter {
            tenant_id: Some(acme),
            kind: Some("enrich".to_owned()),
        },
        true,
    )
    .await
    .expect("requeue");
    assert_eq!(done.by_kind, vec![(acme, "enrich".to_owned(), 1)]);

    assert_eq!(state(&pool, target).await.0, "queued");
    assert_eq!(state(&pool, other_kind).await.0, "dead");
    assert_eq!(state(&pool, other_tenant).await.0, "dead");
}

#[tokio::test]
async fn work_already_live_again_is_not_requeued_twice() {
    // `jobs_dedupe_idx` allows one queued-or-running job per dedupe key. Requeueing a dead job whose work has
    // been enqueued again since would fail the whole statement; so would requeueing two dead copies of the same
    // work. The first stays dead, and of the second only the newest goes back.
    let (_pg, pool, acme, _) = queue_db().await;
    let superseded = dead(&pool, JobSpec::new(acme, "finalise").dedupe_key("upload-1")).await;
    let live = jobs::enqueue(&pool, JobSpec::new(acme, "finalise").dedupe_key("upload-1"))
        .await
        .expect("enqueue the same work again");

    let older = dead(&pool, JobSpec::new(acme, "finalise").dedupe_key("upload-2")).await;
    let newer = dead(&pool, JobSpec::new(acme, "finalise").dedupe_key("upload-2")).await;

    let preview = jobs::requeue_dead(&pool, &DeadFilter::default(), false)
        .await
        .expect("dry run");
    let done = jobs::requeue_dead(&pool, &DeadFilter::default(), true)
        .await
        .expect("requeue does not trip the unique index");
    assert_eq!(preview, done, "the dry run said what the requeue did");
    assert_eq!(done.total(), 1);
    assert_eq!(done.held_back, 2);

    assert_eq!(state(&pool, superseded).await.0, "dead");
    assert_eq!(state(&pool, live).await.0, "queued");
    assert_eq!(state(&pool, older).await.0, "dead");
    assert_eq!(state(&pool, newer).await.0, "queued");
}
