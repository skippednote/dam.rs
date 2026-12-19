//! The queue gauges `/metrics` exports (`jobs::depth`), against a real Postgres.
//!
//! Two properties: the numbers are the ones a scaling policy and an on-call engineer need — ready work apart
//! from work deferred into the future, and how long the oldest ready job has waited — and reading them costs in
//! proportion to the unfinished work, not to the history the table keeps.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::result_large_err)]

use dam_core::TenantSlug;
use dam_db::{
    jobs::{self, ClaimOptions, JobSpec},
    migrate, provision,
    testing::PostgresHarness,
};
use sqlx::PgPool;
use uuid::Uuid;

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

#[tokio::test]
async fn depth_counts_ready_work_apart_from_deferred_work_and_leaves_out_the_finished() {
    let (_pg, pool, tenant) = queue_db().await;
    let now = chrono::Utc::now();

    // Runnable now: one has been for two minutes, two only just.
    jobs::enqueue(
        &pool,
        JobSpec::new(tenant, "derive")
            .dedupe_key("waited")
            .run_after(now - chrono::Duration::seconds(120)),
    )
    .await
    .expect("enqueue");
    for key in ["fresh-1", "fresh-2"] {
        jobs::enqueue(&pool, JobSpec::new(tenant, "derive").dedupe_key(key))
            .await
            .expect("enqueue");
    }
    // Queued, but not until an hour from now: a backoff, a `Retry-After`, a poll. Not ready.
    jobs::enqueue(
        &pool,
        JobSpec::new(tenant, "derive")
            .dedupe_key("later")
            .run_after(now + chrono::Duration::hours(1)),
    )
    .await
    .expect("enqueue");
    // One running, one dead, two succeeded: inserted directly, since getting there through the queue would
    // take a claim of the ready jobs above too.
    sqlx::query(
        "INSERT INTO dam_global.jobs (id, tenant_id, kind, state, locked_by, lease_expires_at, finished_at) \
         VALUES (gen_random_uuid(), $1, 'index', 'running', 'w', now() + interval '1 minute', NULL), \
                (gen_random_uuid(), $1, 'enrich', 'dead', NULL, NULL, now()), \
                (gen_random_uuid(), $1, 'derive', 'succeeded', NULL, NULL, now()), \
                (gen_random_uuid(), $1, 'derive', 'succeeded', NULL, NULL, now())",
    )
    .bind(tenant)
    .execute(&pool)
    .await
    .expect("insert finished and running");

    let depth = jobs::depth(&pool).await.expect("depth");

    assert_eq!(
        depth.by_kind_state,
        vec![
            ("derive".to_owned(), "queued".to_owned(), 4),
            ("enrich".to_owned(), "dead".to_owned(), 1),
            ("index".to_owned(), "running".to_owned(), 1),
        ],
        "every state but succeeded, by kind; the deferred job is still queued"
    );
    assert_eq!(
        depth.ready, 3,
        "the job deferred an hour is queued but not ready, and extra workers cannot start it sooner"
    );
    assert!(
        (120..150).contains(&depth.oldest_ready_secs),
        "the oldest ready job became runnable two minutes ago, not when it was enqueued or when the deferred \
         one will: {}",
        depth.oldest_ready_secs
    );
}

#[tokio::test]
async fn an_empty_queue_reports_zero_rather_than_nothing() {
    // A gauge that disappears when the queue drains looks, to an alarm on it going missing, exactly like the
    // publisher dying. Zero is the answer.
    let (_pg, pool, tenant) = queue_db().await;
    let id = jobs::enqueue(&pool, JobSpec::new(tenant, "derive"))
        .await
        .expect("enqueue");
    let claimed = jobs::claim(&pool, "w", ClaimOptions::default())
        .await
        .expect("claim");
    assert_eq!(claimed[0].id, id);
    jobs::complete(&pool, &claimed[0], "w")
        .await
        .expect("complete");

    let depth = jobs::depth(&pool).await.expect("depth");
    assert!(depth.by_kind_state.is_empty(), "{:?}", depth.by_kind_state);
    assert_eq!(depth.ready, 0);
    assert_eq!(depth.oldest_ready_secs, 0);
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
async fn depth_reads_the_unfinished_jobs_not_the_history() {
    // The gauge used to `GROUP BY` the whole table on every scrape, and the table is mostly finished jobs that
    // nothing deletes. Against 50,000 of those and a backlog of 50, no node may read past the backlog.
    let (_pg, pool, tenant) = queue_db().await;
    sqlx::query(
        "INSERT INTO dam_global.jobs (id, tenant_id, kind, state, run_after, finished_at) \
         SELECT gen_random_uuid(), $1, 'derive', 'succeeded', now() - make_interval(secs => i), now() \
         FROM generate_series(1, 50000) AS i",
    )
    .bind(tenant)
    .execute(&pool)
    .await
    .expect("history");
    sqlx::query(
        "INSERT INTO dam_global.jobs (id, tenant_id, kind) \
         SELECT gen_random_uuid(), $1, 'derive' FROM generate_series(1, 50)",
    )
    .bind(tenant)
    .execute(&pool)
    .await
    .expect("backlog");
    sqlx::query("VACUUM ANALYZE dam_global.jobs")
        .execute(&pool)
        .await
        .expect("vacuum analyze");

    let explained: serde_json::Value = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, FORMAT JSON) {}",
        jobs::DEPTH_SQL
    )))
    .fetch_one(&pool)
    .await
    .expect("explain");

    let mut problems = Vec::new();
    for node in plan_nodes(&explained[0]["Plan"]) {
        let rows = node["Actual Rows"].as_f64().unwrap_or(0.0)
            * node["Actual Loops"].as_f64().unwrap_or(1.0);
        let removed = node["Rows Removed by Filter"].as_f64().unwrap_or(0.0);
        if node["Relation Name"] == "jobs" && node["Node Type"] == "Seq Scan" {
            problems.push("a sequential scan of jobs".to_owned());
        }
        if rows + removed > 100.0 {
            problems.push(format!(
                "{} read {} rows for a backlog of 50",
                node["Node Type"],
                rows + removed
            ));
        }
    }
    assert!(
        problems.is_empty(),
        "the depth query reads the history:\n{}\n{explained}",
        problems.join("\n")
    );
}
