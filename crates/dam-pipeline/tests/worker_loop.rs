//! The worker loop's own guarantees, separate from what any stage does.
//!
//! Four properties, each of which the loop once lacked:
//!
//! 1. **A running job keeps its lease.** Only the bulk executor used to renew, so any job that outlived the
//!    120 s lease — a model call can take five minutes, a video render hours — was reclaimed and run a second
//!    time by another worker while the first was still at it: a second render, a second paid model call.
//! 2. **A dead worker's job still comes back.** Renewal must stop with the worker, or a crash leaves the job
//!    held forever.
//! 3. **Claimed jobs run side by side.** The loop claimed four and ran them one after another, so the last of
//!    a batch could sit unstarted while its lease ran out.
//! 4. **A panic fails one job, not the worker.** A handler that panicked unwound through the loop.
//!
//! The handlers here are stand-ins that sleep, block or panic on purpose, which is why `run_with` takes the
//! dispatcher as a parameter: no real stage does any of that on demand.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use dam_db::jobs::{self, ClaimOptions, Job, JobSpec};
use dam_db::{migrate, testing::PostgresHarness};
use dam_pipeline::worker::{Context, Options};
use sqlx::PgPool;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use uuid::Uuid;

struct Fixture {
    _pg: PostgresHarness,
    index: tempfile::TempDir,
    global: PgPool,
    tenant_id: Uuid,
}

async fn fixture() -> Fixture {
    let pg = PostgresHarness::start().await.expect("start postgres");
    migrate::global(&pg.url()).await.expect("global");
    let global = pg.pool().clone();
    // A tenant row is all the queue needs: the handlers below never touch a tenant schema.
    let tenant_id: Uuid = sqlx::query_scalar(
        "INSERT INTO dam_global.tenants \
         (id, slug, schema_name, display_name, storage_prefix, status) \
         VALUES (gen_random_uuid(), 'acme', 't_acme', 'Acme', 'acme/', 'active') RETURNING id",
    )
    .fetch_one(&global)
    .await
    .expect("tenant row");
    Fixture {
        _pg: pg,
        index: tempfile::tempdir().expect("index dir"),
        global,
        tenant_id,
    }
}

fn context(f: &Fixture, worker: &str) -> Arc<Context> {
    let (store, _clock) = dam_store::FakeS3Store::with_test_clock();
    Arc::new(Context {
        global: f.global.clone(),
        store: Arc::new(store),
        indexes: Arc::new(dam_search::IndexPool::new(dam_search::PoolConfig::new(
            f.index.path(),
        ))),
        scanner: None,
        signing_identity: None,
        ai: None,
        sealing: None,
        worker: worker.to_owned(),
        http: reqwest::Client::new(),
    })
}

/// A running worker and the means to stop it.
struct Worker {
    task: JoinHandle<()>,
    stop: oneshot::Sender<()>,
}

fn start<H, F>(context: Arc<Context>, options: Options, handler: H) -> Worker
where
    H: Fn(Arc<Context>, Job) -> F + Clone + Send + Sync + 'static,
    F: std::future::Future<Output = dam_pipeline::Result<()>> + Send + 'static,
{
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(dam_pipeline::worker::run_with(
        context,
        options,
        handler,
        async move {
            let _ = stopped.await;
        },
    ));
    Worker { task, stop }
}

async fn enqueue(f: &Fixture, kind: &str, max_attempts: i32) -> Uuid {
    jobs::enqueue(
        &f.global,
        JobSpec::new(f.tenant_id, kind).max_attempts(max_attempts),
    )
    .await
    .expect("enqueue")
}

async fn row(global: &PgPool, id: Uuid) -> (String, i32, Option<String>) {
    sqlx::query_as("SELECT state, attempts, last_error FROM dam_global.jobs WHERE id = $1")
        .bind(id)
        .fetch_one(global)
        .await
        .expect("job row")
}

/// Polls until the job reaches `state`, or panics after `within`.
async fn wait_for(global: &PgPool, id: Uuid, state: &str, within: Duration) {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let (now, _, last_error) = row(global, id).await;
        if now == state {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "job {id} still {now} after {within:?}, not {state} (last error: {last_error:?})"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn a_job_longer_than_its_lease_is_not_reclaimed_while_its_worker_lives() {
    let f = fixture().await;
    let lease = Duration::from_secs(2);
    let id = enqueue(&f, "slow", 5).await;

    let runs = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&runs);
    let worker = start(
        context(&f, "w-a"),
        Options {
            lease,
            concurrency: 1,
            ..Default::default()
        },
        move |_context, job: Job| {
            let counted = Arc::clone(&counted);
            async move {
                if job.kind == "slow" {
                    counted.fetch_add(1, Ordering::SeqCst);
                    // Two and a half leases.
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                Ok::<(), dam_pipeline::Error>(())
            }
        },
    );

    wait_for(&f.global, id, "running", Duration::from_secs(10)).await;

    // A second worker asks for work the whole time the first is running. `claim` reclaims expired leases
    // first, so a lease left to lapse is handed straight to it.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let stolen = jobs::claim(
            &f.global,
            "w-b",
            ClaimOptions {
                limit: 10,
                per_tenant: None,
                lease,
            },
        )
        .await
        .expect("claim");
        assert!(
            stolen.iter().all(|job| job.id != id),
            "a job whose worker is alive and running it was reclaimed by another worker"
        );
        if row(&f.global, id).await.0 == "succeeded" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the slow job never finished"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let (_, attempts, _) = row(&f.global, id).await;
    assert_eq!(attempts, 1, "one claim, one run");
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    let _ = worker.stop.send(());
    worker.task.await.expect("worker stops cleanly");
}

#[tokio::test]
async fn a_dead_workers_job_is_reclaimed_once_its_lease_lapses() {
    let f = fixture().await;
    let lease = Duration::from_secs(1);
    let id = enqueue(&f, "stuck", 5).await;

    let started = Arc::new(tokio::sync::Notify::new());
    let signal = Arc::clone(&started);
    let doomed = start(
        context(&f, "w-a"),
        Options {
            lease,
            concurrency: 1,
            ..Default::default()
        },
        move |_context, job: Job| {
            let signal = Arc::clone(&signal);
            async move {
                if job.kind == "stuck" {
                    signal.notify_one();
                    std::future::pending::<()>().await;
                }
                Ok::<(), dam_pipeline::Error>(())
            }
        },
    );
    tokio::time::timeout(Duration::from_secs(10), started.notified())
        .await
        .expect("the first worker starts the job");

    // The process dies: the loop, its lease keepers and its handlers all stop at once.
    doomed.task.abort();
    let _ = doomed.task.await;

    let survivor = start(
        context(&f, "w-b"),
        Options {
            lease,
            concurrency: 1,
            ..Default::default()
        },
        |_context, _job: Job| async { Ok::<(), dam_pipeline::Error>(()) },
    );
    wait_for(&f.global, id, "succeeded", Duration::from_secs(15)).await;
    let (_, attempts, _) = row(&f.global, id).await;
    assert_eq!(attempts, 2, "the survivor's claim is the second");

    let _ = survivor.stop.send(());
    survivor.task.await.expect("worker stops cleanly");
}

#[tokio::test]
async fn claimed_jobs_run_at_the_same_time() {
    let f = fixture().await;
    let concurrency = 4;
    let mut ids = Vec::new();
    for _ in 0..concurrency {
        ids.push(enqueue(&f, "together", 1).await);
    }

    // Each job waits for all the others to be running. Run one after another, the first waits alone until it
    // gives up, and fails — with one attempt, for good.
    let barrier = Arc::new(tokio::sync::Barrier::new(concurrency));
    let shared = Arc::clone(&barrier);
    let worker = start(
        context(&f, "w-a"),
        Options {
            lease: Duration::from_secs(30),
            concurrency,
            ..Default::default()
        },
        move |_context, job: Job| {
            let barrier = Arc::clone(&shared);
            async move {
                if job.kind == "together" {
                    tokio::time::timeout(Duration::from_secs(5), barrier.wait())
                        .await
                        .map_err(|_| {
                            dam_pipeline::Error::Permanent(
                                "ran alone: the other claimed jobs were not running".into(),
                            )
                        })?;
                }
                Ok::<(), dam_pipeline::Error>(())
            }
        },
    );

    for id in &ids {
        wait_for(&f.global, *id, "succeeded", Duration::from_secs(20)).await;
    }

    let _ = worker.stop.send(());
    worker.task.await.expect("worker stops cleanly");
}

#[tokio::test]
async fn a_panicking_job_fails_and_the_worker_keeps_going() {
    let f = fixture().await;
    // One attempt, so the failure is terminal and the assertion does not wait out a backoff.
    let boom = enqueue(&f, "boom", 1).await;
    let fine = enqueue(&f, "fine", 1).await;

    let worker = start(
        context(&f, "w-a"),
        Options {
            lease: Duration::from_secs(30),
            // One slot: the second job can only run if the worker survived the first.
            concurrency: 1,
            ..Default::default()
        },
        |_context, job: Job| async move {
            if job.kind == "boom" {
                panic!("deliberate");
            }
            Ok::<(), dam_pipeline::Error>(())
        },
    );

    wait_for(&f.global, boom, "dead", Duration::from_secs(15)).await;
    let (_, _, last_error) = row(&f.global, boom).await;
    let last_error = last_error.expect("the failure is recorded");
    assert!(
        last_error.contains("panicked: deliberate"),
        "the panic is what the row says: {last_error}"
    );

    wait_for(&f.global, fine, "succeeded", Duration::from_secs(15)).await;
    assert!(!worker.task.is_finished(), "the worker is still running");

    let _ = worker.stop.send(());
    worker.task.await.expect("worker stops cleanly");
}

#[tokio::test]
async fn the_worker_prunes_finished_jobs_past_their_retention() {
    // Finished jobs were never deleted, so the queue table only grew. The worker now prunes on the sweep it
    // already runs, starting at boot, so no cron has to exist for the table to stay bounded.
    let f = fixture().await;
    let finished = |age: &'static str| {
        let global = f.global.clone();
        let tenant_id = f.tenant_id;
        async move {
            sqlx::query_scalar::<_, Uuid>(
                "INSERT INTO dam_global.jobs (id, tenant_id, kind, state, finished_at) \
                 VALUES (gen_random_uuid(), $1, 'derive', 'succeeded', now() - $2::interval) RETURNING id",
            )
            .bind(tenant_id)
            .bind(age)
            .fetch_one(&global)
            .await
            .expect("finished job")
        }
    };
    let old = finished("30 days").await;
    let recent = finished("1 hour").await;

    let worker = start(
        context(&f, "w-prune"),
        Options::default(),
        |_context, _job: Job| async { Ok::<(), dam_pipeline::Error>(()) },
    );

    let gone = async {
        loop {
            let left: i64 =
                sqlx::query_scalar("SELECT count(*) FROM dam_global.jobs WHERE id = $1")
                    .bind(old)
                    .fetch_one(&f.global)
                    .await
                    .expect("count");
            if left == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), gone)
        .await
        .expect("a job finished thirty days ago is still there; the worker never pruned it");

    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM dam_global.jobs WHERE id = $1")
        .bind(recent)
        .fetch_one(&f.global)
        .await
        .expect("count");
    assert_eq!(
        kept, 1,
        "a job finished an hour ago is inside the retention"
    );

    let _ = worker.stop.send(());
    let _ = worker.task.await;
}
