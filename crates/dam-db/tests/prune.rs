//! Retention for finished jobs (`jobs::prune_finished`), against a real Postgres.
//!
//! Three properties: only finished jobs past their class's retention go; nothing queued, running or between
//! retries is touched however old it is; and the deleting happens in bounded statements that find their rows
//! through an index rather than by reading the table.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::result_large_err)]

use dam_core::TenantSlug;
use dam_db::{
    jobs::{self, Retention},
    migrate, provision,
    testing::PostgresHarness,
};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const DAY: Duration = Duration::from_secs(24 * 3600);

fn test_pool() -> dam_db::provision::StoragePool<'static> {
    dam_db::provision::StoragePool {
        endpoint: Some("http://127.0.0.1:1"),
        region: "us-east-1",
        bucket: "damrs-test",
        force_path_style: true,
        credentials_ref: "test",
    }
}

async fn queue_db() -> (PostgresHarness, PgPool, Uuid) {
    let pg = PostgresHarness::start().await.expect("start");
    migrate::global(&pg.url()).await.expect("global");
    let pool = pg.pool().clone();
    let slug = TenantSlug::new("acme").expect("slug");
    let tenant = provision::tenant(&pool, &pg.url(), &slug, "acme", &test_pool())
        .await
        .expect("provision");
    (pg, pool, tenant.id)
}

/// Inserts a job in `state` whose `finished_at` (and every other timestamp) is `days_ago` in the past, and
/// returns its id. `finished_at` stays null for the states that are not finished.
async fn job(pool: &PgPool, tenant: Uuid, state: &str, days_ago: i32) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO dam_global.jobs \
           (id, tenant_id, kind, state, run_after, created_at, updated_at, finished_at, locked_by, lease_expires_at) \
         VALUES (gen_random_uuid(), $1, 'derive', $2, \
                 now() - make_interval(days => $3), now() - make_interval(days => $3), \
                 now() - make_interval(days => $3), \
                 CASE WHEN $2 IN ('succeeded', 'cancelled', 'dead') THEN now() - make_interval(days => $3) END, \
                 CASE WHEN $2 = 'running' THEN 'w' END, \
                 CASE WHEN $2 = 'running' THEN now() + interval '1 minute' END) \
         RETURNING id",
    )
    .bind(tenant)
    .bind(state)
    .bind(days_ago)
    .fetch_one(pool)
    .await
    .expect("insert job")
}

async fn exists(pool: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM dam_global.jobs WHERE id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("exists")
}

#[tokio::test]
async fn old_finished_jobs_go_and_everything_else_stays() {
    let (_pg, pool, t) = queue_db().await;
    let retention = Retention {
        done: Some(7 * DAY),
        dead: Some(30 * DAY),
    };

    let old_succeeded = job(&pool, t, "succeeded", 8).await;
    let old_cancelled = job(&pool, t, "cancelled", 8).await;
    let recent_succeeded = job(&pool, t, "succeeded", 6).await;
    // Dead is kept for longer: past the done retention, inside its own.
    let dead_within = job(&pool, t, "dead", 8).await;
    let old_dead = job(&pool, t, "dead", 31).await;
    // Unfinished work is never pruned, however long it has been around.
    let old_queued = job(&pool, t, "queued", 400).await;
    let old_running = job(&pool, t, "running", 400).await;
    let old_failed = job(&pool, t, "failed", 400).await;

    let pruned = jobs::prune_finished(&pool, retention, 100, 10)
        .await
        .expect("prune");

    assert_eq!((pruned.done, pruned.dead), (2, 1), "{pruned:?}");
    assert!(!pruned.more);
    for (id, what) in [
        (old_succeeded, "a succeeded job past seven days"),
        (old_cancelled, "a cancelled job past seven days"),
        (old_dead, "a dead job past thirty days"),
    ] {
        assert!(!exists(&pool, id).await, "{what} was kept");
    }
    for (id, what) in [
        (recent_succeeded, "a succeeded job inside seven days"),
        (dead_within, "a dead job inside thirty days"),
        (old_queued, "a queued job"),
        (old_running, "a running job"),
        (old_failed, "a failed job"),
    ] {
        assert!(exists(&pool, id).await, "{what} was pruned");
    }
}

#[tokio::test]
async fn a_class_with_no_retention_is_kept_forever() {
    let (_pg, pool, t) = queue_db().await;
    let ancient_dead = job(&pool, t, "dead", 3_000).await;
    let ancient_done = job(&pool, t, "succeeded", 3_000).await;

    let pruned = jobs::prune_finished(&pool, Retention::from_days(7, 0), 100, 10)
        .await
        .expect("prune");

    assert_eq!((pruned.done, pruned.dead), (1, 0));
    assert!(!exists(&pool, ancient_done).await);
    assert!(
        exists(&pool, ancient_dead).await,
        "keep_dead_days = 0 means keep, not delete everything"
    );
}

#[tokio::test]
async fn deletes_come_in_bounded_batches_and_a_pass_stops_at_its_budget() {
    // One `DELETE` of everything due would be one transaction holding row locks on all of it and holding back
    // vacuum for as long as it ran — on a year of history, a long time. Each statement takes at most a batch,
    // and a pass takes at most its budget of statements and says there is more.
    let (_pg, pool, t) = queue_db().await;
    sqlx::query(
        "INSERT INTO dam_global.jobs (id, tenant_id, kind, state, finished_at) \
         SELECT gen_random_uuid(), $1, 'derive', 'succeeded', now() - interval '30 days' \
         FROM generate_series(1, 25)",
    )
    .bind(t)
    .execute(&pool)
    .await
    .expect("history");

    // Dead jobs kept forever, so the only statements are the succeeded class's.
    let retention = Retention {
        done: Some(7 * DAY),
        dead: None,
    };
    let first = jobs::prune_finished(&pool, retention, 10, 2)
        .await
        .expect("prune");
    assert_eq!(first.batches, vec![10, 10], "two statements of ten");
    assert!(
        first.more,
        "five are left, and the pass knows it stopped early"
    );

    let second = jobs::prune_finished(&pool, retention, 10, 2)
        .await
        .expect("prune");
    assert_eq!(
        second.batches,
        vec![5],
        "the rest in one short batch, and a short batch ends the class"
    );
    assert!(!second.more);
}

/// Every node in an `EXPLAIN (FORMAT JSON)` plan, depth first.
fn plan_nodes(plan: &serde_json::Value) -> Vec<&serde_json::Value> {
    let mut out = vec![plan];
    if let Some(children) = plan["Plans"].as_array() {
        for child in children {
            out.extend(plan_nodes(child));
        }
    }
    out
}

#[tokio::test]
async fn a_batch_finds_its_rows_through_the_index_not_the_table() {
    // Without an index on finish time, each batch reads the table to find its thousand rows, and clearing a
    // large history is that many full scans. Against 50,000 recent finished jobs and 20 old ones, a batch may
    // read no more than the rows it deletes.
    let (_pg, pool, t) = queue_db().await;
    sqlx::query(
        "INSERT INTO dam_global.jobs (id, tenant_id, kind, state, finished_at) \
         SELECT gen_random_uuid(), $1, 'derive', 'succeeded', now() - make_interval(secs => i) \
         FROM generate_series(1, 50000) AS i",
    )
    .bind(t)
    .execute(&pool)
    .await
    .expect("recent history");
    sqlx::query(
        "INSERT INTO dam_global.jobs (id, tenant_id, kind, state, finished_at) \
         SELECT gen_random_uuid(), $1, 'derive', 'succeeded', now() - interval '30 days' \
         FROM generate_series(1, 20)",
    )
    .bind(t)
    .execute(&pool)
    .await
    .expect("old history");
    sqlx::query("VACUUM ANALYZE dam_global.jobs")
        .execute(&pool)
        .await
        .expect("vacuum analyze");

    let cutoff = chrono::Utc::now() - chrono::Duration::days(7);
    let mut tx = pool.begin().await.expect("begin");
    let explained: serde_json::Value = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, FORMAT JSON) {}",
        jobs::PRUNE_DONE_SQL
    )))
    .bind(cutoff)
    .bind(1_000_i64)
    .fetch_one(&mut *tx)
    .await
    .expect("explain");
    tx.rollback().await.expect("rollback");

    let mut problems = Vec::new();
    for node in plan_nodes(&explained[0]["Plan"]) {
        let read = node["Actual Rows"].as_f64().unwrap_or(0.0)
            * node["Actual Loops"].as_f64().unwrap_or(1.0)
            + node["Rows Removed by Filter"].as_f64().unwrap_or(0.0);
        if node["Relation Name"] == "jobs" && node["Node Type"] == "Seq Scan" {
            problems.push("a sequential scan of jobs".to_owned());
        }
        if read > 100.0 {
            problems.push(format!(
                "{} read {read} rows to delete 20",
                node["Node Type"]
            ));
        }
    }
    assert!(
        problems.is_empty(),
        "the prune reads the table:\n{}\n{explained}",
        problems.join("\n")
    );
}
