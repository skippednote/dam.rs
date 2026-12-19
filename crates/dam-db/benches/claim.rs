//! What one job claim costs against a backlog.
//!
//! `jobs::claim` ranks every eligible row per tenant before it picks four (the window in its `eligible` CTE),
//! so its cost grows with the queue rather than with the batch. The audit put the point where that hurts at
//! about half a million queued jobs; this measures the claim the worker makes (`limit` 4, `worker.rs`) at a
//! few backlog sizes, so a change to the claim query or its index reports what it did to that curve.
//!
//! Only the claim is timed. After each one the claimed rows are put back in the queue, untimed, so every
//! iteration sees the same backlog.
//!
//! Needs Docker, like the integration tests: it starts Postgres through the same harness. `DAM_TEST_PG_URL`
//! points it at a running server instead.
//!
//! ```sh
//! cargo bench -p dam-db --bench claim -- --save-baseline main   # on main
//! cargo bench -p dam-db --bench claim -- --baseline main        # on the branch
//! ```

#![allow(clippy::expect_used, clippy::unwrap_used)]

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use dam_db::jobs::{self, ClaimOptions};
use dam_db::{migrate, testing::PostgresHarness};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Queued jobs, spread across [`TENANTS`].
const BACKLOGS: &[i64] = &[10_000, 100_000, 500_000];

/// Enough tenants that the per-tenant ranking has partitions to rank, as it would in production.
const TENANTS: i64 = 50;

/// What the worker asks for (`limit: 4` in `worker.rs`).
const BATCH: i64 = 4;

fn claim(c: &mut Criterion) {
    // Current-thread, like `#[tokio::test]`: the harness's container stops itself through the runtime it was
    // started on, and on this flavour that works from inside `block_on`.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let pg = runtime.block_on(async {
        let pg = PostgresHarness::start().await.expect("start postgres");
        migrate::global(&pg.url()).await.expect("migrate");
        sqlx::query(
            "INSERT INTO dam_global.tenants (id, slug, schema_name, display_name, storage_prefix, status) \
             SELECT gen_random_uuid(), 'bench' || i, 't_bench' || i, 'Bench ' || i, 'bench' || i || '/', 'active' \
             FROM generate_series(1, $1) AS i",
        )
        .bind(TENANTS)
        .execute(pg.pool())
        .await
        .expect("tenants");
        pg
    });
    let pool = pg.pool().clone();

    let mut group = c.benchmark_group("job_claim");
    let mut seeded = 0;
    for &backlog in BACKLOGS {
        // Grown in place rather than rebuilt per size: the backlog only ever needs more rows.
        runtime.block_on(async {
            sqlx::query(
                "WITH t AS (SELECT array_agg(id ORDER BY id) AS ids FROM dam_global.tenants) \
                 INSERT INTO dam_global.jobs (id, tenant_id, kind, payload, priority, run_after) \
                 SELECT gen_random_uuid(), t.ids[(1 + i % $2)::int], \
                        (ARRAY['derive', 'index', 'enrich', 'similarity'])[(1 + i % 4)::int], \
                        jsonb_build_object('asset_id', gen_random_uuid()), \
                        (ARRAY[10, 50, 100])[(1 + i % 3)::int]::smallint, \
                        now() - make_interval(secs => i) \
                 FROM generate_series(1, $1) AS i, t",
            )
            .bind(backlog - seeded)
            .bind(TENANTS)
            .execute(&pool)
            .await
            .expect("backlog");
            sqlx::query("ANALYZE dam_global.jobs")
                .execute(&pool)
                .await
                .expect("analyze");
        });
        seeded = backlog;

        group.bench_with_input(BenchmarkId::from_parameter(backlog), &backlog, |b, _| {
            b.iter_custom(|iterations| {
                runtime.block_on(async {
                    let mut timed = Duration::ZERO;
                    for _ in 0..iterations {
                        let start = Instant::now();
                        let claimed = jobs::claim(
                            &pool,
                            "bench",
                            ClaimOptions {
                                limit: BATCH,
                                per_tenant: None,
                                lease: Duration::from_secs(120),
                            },
                        )
                        .await
                        .expect("claim");
                        timed += start.elapsed();
                        assert_eq!(claimed.len(), BATCH as usize, "the backlog ran dry");

                        let ids: Vec<Uuid> = claimed.iter().map(|job| job.id).collect();
                        sqlx::query(
                            "UPDATE dam_global.jobs SET state = 'queued', locked_by = NULL, \
                             lease_expires_at = NULL, attempts = 0 WHERE id = ANY($1)",
                        )
                        .bind(&ids)
                        .execute(&pool)
                        .await
                        .expect("requeue");
                    }
                    timed
                })
            });
        });
    }
    group.finish();
    // Inside the runtime: stopping the container is async, and outside one testcontainers panics.
    runtime.block_on(async move {
        pool.close().await;
        drop(pg);
    });
}

criterion_group!(benches, claim);
criterion_main!(benches);
