//! The job queue (D6: global table, not per tenant).
//!
//! Four properties matter, and each has a failure mode that only shows up under
//! load — which is why they are tested against a real Postgres rather than reasoned
//! about:
//!
//! 1. **No double-claim.** Two workers must never run the same job.
//! 2. **Leases, not locks.** A worker that dies must have its work reclaimed with no
//!    reaper process running.
//! 3. **Fairness.** One tenant with a large backlog must not starve the others.
//! 4. **Dedupe.** Enqueueing the same logical work twice while it is pending is a
//!    no-op, not two jobs.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::result_large_err)]

use dam_core::TenantSlug;
use dam_db::{
    jobs::{self, ClaimOptions, JobSpec},
    migrate, provision,
    testing::PostgresHarness,
};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

/// The storage pool a provisioned tenant gets.
///
/// Every field is a placeholder: these tests do not write objects, and provisioning only records where objects
/// *would* go. `credentials_ref` is a reference by design — a credential in this column would be a credential
/// in every backup.
fn test_pool() -> dam_db::provision::StoragePool<'static> {
    dam_db::provision::StoragePool {
        endpoint: Some("http://127.0.0.1:1"),
        region: "us-east-1",
        bucket: "damrs-test",
        force_path_style: true,
        credentials_ref: "test",
    }
}

async fn queue_db(slugs: &[&str]) -> (PostgresHarness, PgPool, Vec<Uuid>) {
    let pg = PostgresHarness::start().await.expect("start");
    migrate::global(&pg.url()).await.expect("global");
    let pool = pg.pool().clone();
    let mut ids = Vec::new();
    for s in slugs {
        let slug = TenantSlug::new(s).expect("slug");
        let t = provision::tenant(&pool, &pg.url(), &slug, s, &test_pool())
            .await
            .expect("provision");
        ids.push(t.id);
    }
    (pg, pool, ids)
}

fn spec(tenant: Uuid, kind: &str) -> JobSpec {
    JobSpec::new(tenant, kind)
}

#[tokio::test]
async fn a_claimed_job_comes_back_with_its_payload() {
    let (_pg, pool, t) = queue_db(&["acme"]).await;
    let id = jobs::enqueue(
        &pool,
        spec(t[0], "derive_thumbnail").payload(serde_json::json!({"asset_id": "abc"})),
    )
    .await
    .expect("enqueue");

    let claimed = jobs::claim(&pool, "worker-1", ClaimOptions::default())
        .await
        .expect("claim");
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, id);
    assert_eq!(claimed[0].kind, "derive_thumbnail");
    assert_eq!(claimed[0].payload["asset_id"], "abc");
    assert_eq!(claimed[0].attempts, 1, "claiming counts as an attempt");
}

#[tokio::test]
async fn concurrent_workers_never_claim_the_same_job() {
    // The property that matters most. Ten workers, fifty jobs, no job run twice and
    // none lost.
    let (_pg, pool, t) = queue_db(&["acme"]).await;
    for i in 0..50 {
        jobs::enqueue(&pool, spec(t[0], "work").dedupe_key(format!("k{i}")))
            .await
            .expect("enqueue");
    }

    let mut tasks = Vec::new();
    for w in 0..10 {
        let p = pool.clone();
        tasks.push(tokio::spawn(async move {
            let mut mine = Vec::new();
            loop {
                let batch = jobs::claim(&p, &format!("worker-{w}"), ClaimOptions::default())
                    .await
                    .expect("claim");
                if batch.is_empty() {
                    break;
                }
                mine.extend(batch.into_iter().map(|j| j.id));
            }
            mine
        }));
    }

    let mut all = Vec::new();
    for t in tasks {
        all.extend(t.await.expect("task"));
    }
    let unique: std::collections::HashSet<_> = all.iter().copied().collect();
    assert_eq!(all.len(), unique.len(), "a job was claimed twice");
    assert_eq!(unique.len(), 50, "jobs were lost: got {}", unique.len());
}

#[tokio::test]
async fn a_dead_workers_lease_is_reclaimed_without_a_reaper() {
    let (_pg, pool, t) = queue_db(&["acme"]).await;
    let id = jobs::enqueue(&pool, spec(t[0], "work"))
        .await
        .expect("enqueue");

    let claimed = jobs::claim(&pool, "doomed", ClaimOptions::default())
        .await
        .expect("claim");
    assert_eq!(claimed.len(), 1);

    // Nothing else can claim it while the lease holds.
    assert!(
        jobs::claim(&pool, "other", ClaimOptions::default())
            .await
            .expect("claim")
            .is_empty(),
        "a live lease must not be stealable"
    );

    // Simulate the worker dying: expire the lease directly rather than sleeping.
    sqlx::query(
        "UPDATE dam_global.jobs SET lease_expires_at = now() - interval '1 minute' WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .expect("expire lease");

    // Reclaim happens inside claim(), so no separate reaper process is required.
    let reclaimed = jobs::claim(&pool, "worker-2", ClaimOptions::default())
        .await
        .expect("claim");
    assert_eq!(reclaimed.len(), 1, "an expired lease must be reclaimable");
    assert_eq!(reclaimed[0].id, id);
    assert_eq!(
        reclaimed[0].attempts, 2,
        "the retry counts as a second attempt"
    );
}

#[tokio::test]
async fn one_tenants_backlog_does_not_starve_another() {
    // The fairness property. Without it, a tenant that bulk-imports 100k assets
    // stalls every other tenant's thumbnails behind their backlog.
    let (_pg, pool, t) = queue_db(&["flood", "quiet"]).await;
    for i in 0..200 {
        jobs::enqueue(&pool, spec(t[0], "work").dedupe_key(format!("f{i}")))
            .await
            .expect("enqueue flood");
    }
    // The quiet tenant enqueues last, so a strictly FIFO queue would put it behind
    // all 200.
    jobs::enqueue(&pool, spec(t[1], "work").dedupe_key("q0"))
        .await
        .expect("enqueue quiet");

    let batch = jobs::claim(
        &pool,
        "worker-1",
        ClaimOptions {
            limit: 10,
            ..Default::default()
        },
    )
    .await
    .expect("claim");

    assert_eq!(
        batch.len(),
        10,
        "rank ordering must still fill the batch — fairness should not cost throughput"
    );
    assert!(
        batch.iter().any(|j| j.tenant_id == t[1]),
        "the quiet tenant's single job must appear in the first batch of 10, \
         not behind 200 from the flooding tenant"
    );
}

#[tokio::test]
async fn a_single_tenant_cannot_take_the_whole_batch_when_others_are_waiting() {
    let (_pg, pool, t) = queue_db(&["aa", "bb", "cc"]).await;
    for (n, tenant) in t.iter().enumerate() {
        for i in 0..20 {
            jobs::enqueue(&pool, spec(*tenant, "work").dedupe_key(format!("t{n}-{i}")))
                .await
                .expect("enqueue");
        }
    }
    let batch = jobs::claim(
        &pool,
        "w",
        ClaimOptions {
            limit: 9,
            ..Default::default()
        },
    )
    .await
    .expect("claim");

    let mut per_tenant = std::collections::HashMap::new();
    for j in &batch {
        *per_tenant.entry(j.tenant_id).or_insert(0usize) += 1;
    }
    assert_eq!(
        per_tenant.len(),
        3,
        "all three tenants should be represented"
    );
    for (tenant, n) in per_tenant {
        assert_eq!(
            n, 3,
            "tenant {tenant} took {n} of 9; round-robin over 3 tenants should give 3 each"
        );
    }
}

#[tokio::test]
async fn dedupe_prevents_a_duplicate_while_one_is_pending() {
    let (_pg, pool, t) = queue_db(&["acme"]).await;
    let a = jobs::enqueue(&pool, spec(t[0], "derive").dedupe_key("asset-1"))
        .await
        .expect("first");
    let b = jobs::enqueue(&pool, spec(t[0], "derive").dedupe_key("asset-1"))
        .await
        .expect("second must be a no-op, not an error");
    assert_eq!(a, b, "the existing job's id must be returned");

    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM dam_global.jobs")
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(n, 1);
}

#[tokio::test]
async fn dedupe_allows_a_new_job_once_the_previous_one_finished() {
    // The partial unique index covers queued+running only. Re-deriving a thumbnail
    // after the first derive completed is legitimate work, not a duplicate.
    let (_pg, pool, t) = queue_db(&["acme"]).await;
    let a = jobs::enqueue(&pool, spec(t[0], "derive").dedupe_key("asset-1"))
        .await
        .expect("first");
    let claimed = jobs::claim(&pool, "w", ClaimOptions::default())
        .await
        .expect("claim");
    jobs::complete(&pool, &claimed[0], "w")
        .await
        .expect("complete");

    let b = jobs::enqueue(&pool, spec(t[0], "derive").dedupe_key("asset-1"))
        .await
        .expect("second after completion");
    assert_ne!(a, b, "a new job should be created once the first finished");
}

#[tokio::test]
async fn a_failure_backs_off_and_eventually_goes_dead() {
    let (_pg, pool, t) = queue_db(&["acme"]).await;
    jobs::enqueue(&pool, spec(t[0], "flaky").max_attempts(3))
        .await
        .expect("enqueue");

    for attempt in 1..=3 {
        // Clear any backoff so the test does not have to wait for it.
        sqlx::query("UPDATE dam_global.jobs SET run_after = now() - interval '1 hour'")
            .execute(&pool)
            .await
            .expect("clear backoff");

        let batch = jobs::claim(&pool, "w", ClaimOptions::default())
            .await
            .expect("claim");
        assert_eq!(batch.len(), 1, "attempt {attempt} should be claimable");
        jobs::fail(&pool, &batch[0], "w", "boom")
            .await
            .expect("fail");
    }

    let (state, last_error): (String, Option<String>) =
        sqlx::query_as("SELECT state, last_error FROM dam_global.jobs")
            .fetch_one(&pool)
            .await
            .expect("read state");
    assert_eq!(state, "dead", "a job past max_attempts must go dead");
    assert_eq!(last_error.as_deref(), Some("boom"));

    assert!(
        jobs::claim(&pool, "w", ClaimOptions::default())
            .await
            .expect("claim")
            .is_empty(),
        "a dead job must not be claimable"
    );
}

#[tokio::test]
async fn backoff_delays_the_retry() {
    let (_pg, pool, t) = queue_db(&["acme"]).await;
    jobs::enqueue(&pool, spec(t[0], "flaky"))
        .await
        .expect("enqueue");
    let batch = jobs::claim(&pool, "w", ClaimOptions::default())
        .await
        .expect("claim");
    jobs::fail(&pool, &batch[0], "w", "boom")
        .await
        .expect("fail");

    assert!(
        jobs::claim(&pool, "w", ClaimOptions::default())
            .await
            .expect("claim")
            .is_empty(),
        "the retry must be delayed, not immediate"
    );

    let due_in: f64 = sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM (run_after - now()))::double precision \
         FROM dam_global.jobs",
    )
    .fetch_one(&pool)
    .await
    .expect("read run_after");
    assert!(
        due_in > 0.0,
        "run_after should be in the future, got {due_in}"
    );
}

#[tokio::test]
async fn a_scheduled_job_is_not_claimable_before_its_time() {
    let (_pg, pool, t) = queue_db(&["acme"]).await;
    jobs::enqueue(
        &pool,
        spec(t[0], "nightly").run_after(chrono::Utc::now() + chrono::Duration::hours(1)),
    )
    .await
    .expect("enqueue");
    assert!(
        jobs::claim(&pool, "w", ClaimOptions::default())
            .await
            .expect("claim")
            .is_empty()
    );
}

#[tokio::test]
async fn interactive_work_that_keeps_arriving_does_not_starve_the_background() {
    // The bug a load run found, reduced, and at the batch size the worker actually claims. Every
    // upload fans out into `derive` jobs at priority 40, so on a busy tenant that band is never
    // empty; the `index` jobs behind it at priority 50 were claimed *zero* times in thirty-five
    // minutes, leaving half the library — 1,280 assets sitting in `assets` the whole time —
    // invisible to text search.
    let (_pg, pool, t) = queue_db(&["acme"]).await;
    for i in 0..100 {
        jobs::enqueue(
            &pool,
            spec(t[0], "derive")
                .dedupe_key(format!("d{i}"))
                .priority(40),
        )
        .await
        .expect("derive");
    }
    for i in 0..100 {
        jobs::enqueue(
            &pool,
            spec(t[0], "index").dedupe_key(format!("i{i}")).priority(50),
        )
        .await
        .expect("index");
    }

    // The urgent band is refilled after every batch, so it never empties — the condition the
    // load run held continuously for thirty-five minutes.
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for round in 0..10 {
        let batch = jobs::claim(
            &pool,
            "w",
            ClaimOptions {
                limit: 4,
                ..Default::default()
            },
        )
        .await
        .expect("claim");
        assert_eq!(
            batch.len(),
            4,
            "the reserve must not cost throughput — the batch still fills"
        );
        for j in &batch {
            *seen.entry(j.kind.clone()).or_default() += 1;
        }
        for i in 0..4 {
            jobs::enqueue(
                &pool,
                spec(t[0], "derive")
                    .dedupe_key(format!("r{round}-{i}"))
                    .priority(40),
            )
            .await
            .expect("refill");
        }
    }

    let derive = seen.get("derive").copied().unwrap_or(0);
    let index = seen.get("index").copied().unwrap_or(0);
    assert_eq!(
        index, 10,
        "one slot in four is reserved, so the background band advances in every batch \
         instead of never: {index} of 40"
    );
    assert_eq!(
        derive, 30,
        "and interactive work keeps the other three: {derive} of 40"
    );
}

#[tokio::test]
async fn the_reserved_slot_goes_to_the_oldest_background_work_whatever_its_band() {
    // The reserve is pooled and ordered by age rather than split per band, which is what bounds
    // how long any one background job waits: a band's head advances every time it is picked, so
    // a job in a small band waits for the background work older than it and no longer. Split
    // per band instead and the worker's four-job batch could not cover seven bands, so the
    // lowest ones would starve exactly as before.
    let (_pg, pool, t) = queue_db(&["acme"]).await;
    let past = chrono::Utc::now() - chrono::Duration::hours(1);

    // A crowd of newer background work in the band directly above interactive.
    for i in 0..50 {
        jobs::enqueue(
            &pool,
            spec(t[0], "index").dedupe_key(format!("i{i}")).priority(50),
        )
        .await
        .expect("index");
    }
    // One job from the lowest band of all, eligible an hour before any of them.
    jobs::enqueue(
        &pool,
        spec(t[0], "usage_rollup")
            .dedupe_key("u0")
            .priority(95)
            .run_after(past),
    )
    .await
    .expect("rollup");
    // And interactive work, so the reserve is the only way anything else is claimed.
    for i in 0..50 {
        jobs::enqueue(
            &pool,
            spec(t[0], "derive")
                .dedupe_key(format!("d{i}"))
                .priority(40),
        )
        .await
        .expect("derive");
    }

    let batch = jobs::claim(
        &pool,
        "w",
        ClaimOptions {
            limit: 4,
            ..Default::default()
        },
    )
    .await
    .expect("claim");

    assert!(
        batch.iter().any(|j| j.kind == "usage_rollup"),
        "the oldest background job takes the reserved slot even from the bottom band — \
         priority orders the batch, age decides the reserve"
    );
    assert_eq!(
        batch.iter().filter(|j| j.kind == "derive").count(),
        3,
        "and it costs interactive work exactly the one reserved slot"
    );
}

#[tokio::test]
async fn priority_orders_within_a_tenant() {
    let (_pg, pool, t) = queue_db(&["acme"]).await;
    jobs::enqueue(&pool, spec(t[0], "low").dedupe_key("l").priority(200))
        .await
        .expect("low");
    jobs::enqueue(&pool, spec(t[0], "high").dedupe_key("h").priority(10))
        .await
        .expect("high");

    let batch = jobs::claim(
        &pool,
        "w",
        ClaimOptions {
            limit: 1,
            ..Default::default()
        },
    )
    .await
    .expect("claim");
    assert_eq!(batch[0].kind, "high", "lower priority number runs first");
}

#[tokio::test]
async fn deleting_a_tenant_removes_its_jobs() {
    // `jobs.tenant_id` cascades. A deprovisioned tenant must not leave work behind
    // that a worker then tries to run against a dropped schema.
    let (_pg, pool, t) = queue_db(&["acme"]).await;
    jobs::enqueue(&pool, spec(t[0], "work"))
        .await
        .expect("enqueue");
    sqlx::query("DELETE FROM dam_global.tenants WHERE id = $1")
        .bind(t[0])
        .execute(&pool)
        .await
        .expect("delete tenant");
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM dam_global.jobs")
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(n, 0);
}

#[tokio::test]
async fn a_lease_can_be_extended_by_the_worker_holding_it() {
    // Long jobs — a 200 GB transcode — must be able to renew rather than be
    // reclaimed mid-flight.
    let (_pg, pool, t) = queue_db(&["acme"]).await;
    jobs::enqueue(&pool, spec(t[0], "transcode"))
        .await
        .expect("enqueue");
    let batch = jobs::claim(&pool, "w1", ClaimOptions::default())
        .await
        .expect("claim");

    jobs::heartbeat(&pool, &batch[0], "w1", Duration::from_secs(600))
        .await
        .expect("heartbeat");

    // A different worker must not be able to extend someone else's lease.
    let stolen = jobs::heartbeat(&pool, &batch[0], "w2", Duration::from_secs(600)).await;
    assert!(
        stolen.is_err(),
        "a lease must only be extendable by its holder"
    );
}

/// Expires every running lease now, as if the holder had stalled past it.
async fn expire_leases(pool: &PgPool) {
    sqlx::query(
        "UPDATE dam_global.jobs SET lease_expires_at = now() - interval '1 second' \
         WHERE state = 'running'",
    )
    .execute(pool)
    .await
    .expect("expire leases");
}

#[tokio::test]
async fn a_worker_that_lost_its_lease_cannot_finish_the_job() {
    // The duplicate-run bug's last step. A model call outlives the lease, another worker reclaims the job and
    // starts it again, and then the first finishes. Its `complete` must not mark the job succeeded under the
    // second worker, and its `fail` must not send the job back to the queue while the second is mid-run —
    // either would hand the row to the wrong run.
    let (_pg, pool, t) = queue_db(&["acme"]).await;
    let id = jobs::enqueue(&pool, spec(t[0], "enrich"))
        .await
        .expect("enqueue");
    let first = jobs::claim(&pool, "w1", ClaimOptions::default())
        .await
        .expect("claim")
        .remove(0);

    expire_leases(&pool).await;
    let second = jobs::claim(&pool, "w2", ClaimOptions::default())
        .await
        .expect("reclaim")
        .remove(0);
    assert_eq!(second.id, id, "the expired job is the one reclaimed");

    for (what, outcome) in [
        ("complete", jobs::complete(&pool, &first, "w1").await),
        ("fail", jobs::fail(&pool, &first, "w1", "late").await),
        (
            "heartbeat",
            jobs::heartbeat(&pool, &first, "w1", Duration::from_secs(60)).await,
        ),
    ] {
        assert!(
            matches!(outcome, Err(dam_db::Error::LeaseLost { .. })),
            "{what} by the old holder must be refused: {outcome:?}"
        );
    }

    let (state, locked_by): (String, Option<String>) =
        sqlx::query_as("SELECT state, locked_by FROM dam_global.jobs WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .expect("row");
    assert_eq!(
        state, "running",
        "the new holder's run is still in progress"
    );
    assert_eq!(locked_by.as_deref(), Some("w2"));

    jobs::complete(&pool, &second, "w2")
        .await
        .expect("the new holder finishes its own claim");
}

#[tokio::test]
async fn the_fence_is_the_claim_not_the_worker() {
    // One process can lose a lease and reclaim the same job into another of its own slots. Both runs then carry
    // the same `locked_by`, so a fence on the worker alone would let the stale run renew and finish the new
    // one's claim. `attempts` is what tells the two claims apart.
    let (_pg, pool, t) = queue_db(&["acme"]).await;
    jobs::enqueue(&pool, spec(t[0], "derive"))
        .await
        .expect("enqueue");
    let stale = jobs::claim(&pool, "w1", ClaimOptions::default())
        .await
        .expect("claim")
        .remove(0);
    expire_leases(&pool).await;
    let current = jobs::claim(&pool, "w1", ClaimOptions::default())
        .await
        .expect("reclaim")
        .remove(0);
    assert_eq!(current.attempts, stale.attempts + 1);

    assert!(matches!(
        jobs::heartbeat(&pool, &stale, "w1", Duration::from_secs(60)).await,
        Err(dam_db::Error::LeaseLost { .. })
    ));
    assert!(matches!(
        jobs::complete(&pool, &stale, "w1").await,
        Err(dam_db::Error::LeaseLost { .. })
    ));
    jobs::heartbeat(&pool, &current, "w1", Duration::from_secs(60))
        .await
        .expect("the current claim renews");
}

#[tokio::test]
async fn a_permanent_failure_dead_letters_in_one_step() {
    // Collapsing the remaining attempts used to be a separate `UPDATE` before `fail`. With `fail` fenced on
    // `attempts`, that order would fence the holder off from its own job, so it is one statement now.
    let (_pg, pool, t) = queue_db(&["acme"]).await;
    let id = jobs::enqueue(&pool, spec(t[0], "finalise_upload"))
        .await
        .expect("enqueue");
    let job = jobs::claim(&pool, "w", ClaimOptions::default())
        .await
        .expect("claim")
        .remove(0);
    jobs::fail_permanently(&pool, &job, "w", "not an image")
        .await
        .expect("fail");

    let (state, attempts, max_attempts, last_error): (String, i32, i32, Option<String>) =
        sqlx::query_as(
            "SELECT state, attempts, max_attempts, last_error FROM dam_global.jobs WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .expect("row");
    assert_eq!(state, "dead");
    assert_eq!(attempts, max_attempts, "no attempts left to spend");
    assert_eq!(last_error.as_deref(), Some("not an image"));
}

/// Queues `n` jobs for `tenant` in one statement, older than anything enqueued after, spread over the priority
/// bands the pipeline uses. One `INSERT` rather than `n` enqueues, because the backlogs these tests need are the
/// size at which a claim that reads the backlog shows it.
async fn backlog(pool: &PgPool, tenant: Uuid, n: i64) {
    sqlx::query(
        "INSERT INTO dam_global.jobs (id, tenant_id, kind, priority, run_after) \
         SELECT gen_random_uuid(), $1, 'derive', (ARRAY[10, 40, 50, 100])[(1 + i % 4)::int]::smallint, \
                now() - interval '1 hour' - make_interval(secs => i) \
         FROM generate_series(1, $2) AS i",
    )
    .bind(tenant)
    .bind(n)
    .execute(pool)
    .await
    .expect("backlog");
    sqlx::query("ANALYZE dam_global.jobs")
        .execute(pool)
        .await
        .expect("analyze");
}

#[tokio::test]
async fn a_claim_in_flight_does_not_block_another() {
    // Two workers claiming at the same instant. Without `SKIP LOCKED` the second one's `UPDATE` reached the
    // first one's rows, waited on their row locks until that claim committed, then found them taken: workers
    // queued behind each other, and the more of them there were the longer each claim took.
    let (_pg, pool, t) = queue_db(&["acme"]).await;
    for i in 0..12 {
        jobs::enqueue(&pool, spec(t[0], "work").dedupe_key(format!("k{i}")))
            .await
            .expect("enqueue");
    }

    // The first claim, held open: it has locked the four jobs any claim would take first.
    let mut first = pool.begin().await.expect("begin");
    let held: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM dam_global.jobs WHERE state = 'queued' \
         ORDER BY priority, run_after, id LIMIT 4 FOR UPDATE",
    )
    .fetch_all(&mut *first)
    .await
    .expect("lock the first claim's rows");

    let second = tokio::time::timeout(
        Duration::from_secs(5),
        jobs::claim(
            &pool,
            "worker-2",
            ClaimOptions {
                limit: 4,
                ..Default::default()
            },
        ),
    )
    .await
    .expect("the second claim waited on the first one's row locks instead of skipping them")
    .expect("claim");

    assert_eq!(
        second.len(),
        4,
        "the second claim takes a full batch from what the first has not locked"
    );
    assert!(
        second.iter().all(|job| !held.contains(&job.id)),
        "the second claim took a job the first one holds"
    );
    first.rollback().await.expect("rollback");
}

#[tokio::test]
async fn a_quiet_tenant_gets_the_next_free_slot_however_deep_the_backlog() {
    // The worker claims into whichever slots are free, so in steady state it asks for one job at a time. A
    // claim that was round-robin only inside its own batch gave every one of those single-job claims to the
    // oldest head in the fleet — the flooding tenant's, all 5,000 times, while the quiet tenant's one job
    // waited for the whole import.
    let (_pg, pool, t) = queue_db(&["flood", "quiet"]).await;
    backlog(&pool, t[0], 5_000).await;
    let quiet = jobs::enqueue(&pool, spec(t[1], "derive").priority(40))
        .await
        .expect("enqueue quiet");

    let one = ClaimOptions {
        limit: 1,
        ..Default::default()
    };
    let first = jobs::claim(&pool, "w", one).await.expect("claim");
    assert_eq!(first.len(), 1);
    assert_eq!(
        first[0].tenant_id, t[0],
        "the flood's head is older and outranks it, so the flood goes first"
    );

    let second = jobs::claim(&pool, "w", one).await.expect("claim");
    assert_eq!(
        second.iter().map(|job| job.id).collect::<Vec<_>>(),
        vec![quiet],
        "with a flood job already running, the next free slot goes to the tenant running nothing"
    );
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
async fn the_claim_reads_the_indexes_not_the_backlog() {
    // The claim used to rank every eligible row with a window function before taking four: a sequential scan
    // of the queue on every claim, 434 ms at 500k queued in the criterion bench. What it reads now is a probe
    // per busy tenant and a few rows each, so against 30,000 queued jobs no node may touch more than a few
    // dozen rows, and none may scan the table.
    let (_pg, pool, t) = queue_db(&["aa", "bb", "cc"]).await;
    for tenant in &t {
        backlog(&pool, *tenant, 10_000).await;
    }
    let mut problems = Vec::new();

    // As executed, with the parameters the worker passes.
    let mut tx = pool.begin().await.expect("begin");
    let explained: serde_json::Value = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, FORMAT JSON) {}",
        jobs::CLAIM_SQL
    )))
    .bind("w")
    .bind(120.0_f64)
    .bind(None::<i64>)
    .bind(4_i64)
    .bind(1_i64)
    .bind(4_i64)
    .fetch_one(&mut *tx)
    .await
    .expect("explain analyze");
    for node in plan_nodes(&explained[0]["Plan"]) {
        let rows = node["Actual Rows"].as_f64().unwrap_or(0.0)
            * node["Actual Loops"].as_f64().unwrap_or(1.0);
        if node["Relation Name"] == "jobs" && node["Node Type"] == "Seq Scan" {
            problems.push("executed: a sequential scan of jobs".to_owned());
        }
        if rows > 100.0 {
            problems.push(format!(
                "executed: {} produced {rows} rows against a batch of 4",
                node["Node Type"]
            ));
        }
    }
    tx.rollback().await.expect("rollback");

    // And as a generic plan, which a prepared statement switches to after five runs and which knows none of
    // the parameters — a `LIMIT $n` it cannot see is a guess of a tenth of the table.
    let mut conn = pool.acquire().await.expect("acquire");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "PREPARE claim_probe (text, float8, bigint, bigint, bigint, bigint) AS {}",
        jobs::CLAIM_SQL
    )))
    .execute(&mut *conn)
    .await
    .expect("prepare");
    sqlx::raw_sql("SET plan_cache_mode = force_generic_plan")
        .execute(&mut *conn)
        .await
        .expect("force a generic plan");
    let generic: serde_json::Value =
        sqlx::query_scalar("EXPLAIN (FORMAT JSON) EXECUTE claim_probe ('w', 120, NULL, 4, 1, 4)")
            .fetch_one(&mut *conn)
            .await
            .expect("explain generic");
    for node in plan_nodes(&generic[0]["Plan"]) {
        if node["Relation Name"] == "jobs" && node["Node Type"] == "Seq Scan" {
            problems.push("generic: a sequential scan of jobs".to_owned());
        }
    }
    // A generic plan that estimates itself expensive is JIT-compiled on every execution once it passes
    // `jit_above_cost` (100,000 by default): measured at 160 ms a claim against a 0.4 ms plan. The estimate is
    // all it takes, whatever the plan actually reads.
    let cost = generic[0]["Plan"]["Total Cost"]
        .as_f64()
        .unwrap_or(f64::MAX);
    if cost >= 100_000.0 {
        problems.push(format!(
            "generic: estimated at {cost}, past jit_above_cost, so every claim would be JIT-compiled"
        ));
    }
    sqlx::raw_sql("DEALLOCATE claim_probe; RESET plan_cache_mode")
        .execute(&mut *conn)
        .await
        .expect("reset");

    assert!(
        problems.is_empty(),
        "the claim reads the backlog:\n{}",
        problems.join("\n")
    );
}
