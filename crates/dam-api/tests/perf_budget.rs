//! Statement budgets for the requests a grid page makes, and the shape of the grid query's plan.
//!
//! The performance audit (2026-12-18) found the read path's cost was in round trips and in row visits, not in
//! anything a profiler would show on one request: authorisation is about eight statements before a handler
//! runs, a ranked search page hydrates its results one query at a time, every grid tile is a fresh delivery
//! round, and the grid query counts the whole library on every page. None of those is a wall-clock number a
//! test could assert on without flaking, and all of them are *properties*: how many statements a request
//! sends, and whether the plan visits rows in proportion to the page or to the library.
//!
//! ## How statements are counted
//!
//! At the wire. The app's pool connects through a small TCP relay ([`wire`]) that reads the frontend protocol
//! and records every statement the server was asked to run: a simple-protocol `Query` message, or an
//! extended-protocol `Execute`. That is the number the database sees, so it includes what sqlx's own query log
//! does not — sqlx sends `BEGIN` and the rollback of a dropped transaction outside its logger — and it is
//! independent of the statement cache, because a `Parse` that a cache miss adds is not counted. A
//! `test_before_acquire` ping is a bare `Sync` and is not a statement either.
//!
//! Each request is warmed before it is measured (the first request on a key also stamps `last_used_at`, and a
//! fresh connection may look up type OIDs), then measured twice; the two counts must agree, so a budget never
//! rests on a lucky run.
//!
//! ## The budgets are a ratchet
//!
//! Each one is today's measured count, and the comparison is exact. A request that costs more fails as a
//! regression; one that costs less fails too, asking for the budget to be lowered, so an improvement is kept
//! rather than quietly spent by the next change. Each budget names the target the audit set for it.
//!
//! ## Plan shape
//!
//! On a tenant seeded with 100,000 assets, with `auto_explain` loaded into the app's own connections, so the
//! plan asserted on is the one the handler's actual statement got with its actual parameters, not a
//! reconstruction of the SQL. The assertions that fail today are `#[ignore]`d with the branch that fixes them:
//! they are the acceptance test for that change, and removing the `ignore` is part of it.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use dam_db::{auth, migrate, testing::PostgresHarness};
use serde_json::Value;
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
use std::str::FromStr;
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

/// Rows the web grid asks for per page (`web/src/routes/assets/+page.svelte`).
const PAGE: usize = 60;

/// Assets in the tenant the statement budgets run against. Enough that a search fills a page and a per-row
/// query shows up as a count proportional to the page; small enough to seed in milliseconds.
const BUDGET_ASSETS: i64 = 200;

/// Assets in the tenant the plan assertions run against: the size at which the audit's grid query is half a
/// second a page.
const PLAN_ASSETS: i64 = 100_000;

/// A route's statement count, as measured on `main` when this file was written.
struct Budget {
    route: &'static str,
    statements: usize,
}

// The budgets. Each is today's count; the comment is the target from the audit and what stands between.
//
// Lower a number when a change makes a request cheaper (the test says by how much). Raise one only with a
// sentence in the PR saying why the extra statement is worth it.
const BUDGETS: &[Budget] = &[
    // Target ≤ 5 (audit P1, P4). Today: 7 to authorise (key, membership, a TenantConn of BEGIN + namespace
    // check + SET LOCAL, membership again, COMMIT), then a second TenantConn of 3, the page, which have
    // thumbnails, engagement, which have attachments, and COMMIT.
    Budget {
        route: "grid page",
        statements: 15,
    },
    // Target ≤ 5 (audit P2, P4). The grid's shape plus the plan reads (field definitions twice, aliases,
    // category paths), the visibility re-check of the ranked ids, and then one `assets::detail` per result:
    // 60 of the 78 are that N+1.
    Budget {
        route: "search page",
        statements: 78,
    },
    // No separate audit target. Authorisation (7), a second TenantConn (3), the row, its renditions, its
    // engagement and COMMIT. Held so it cannot grow quietly.
    Budget {
        route: "asset detail",
        statements: 14,
    },
    // Per tile, on first view (audit P7): the tenant's slug, a TenantConn (3), the derivative, the
    // served-at stamp, COMMIT. Target: the slug cached in process, and the namespace check and SET LOCAL
    // folded into one statement.
    Budget {
        route: "thumbnail (/d/)",
        statements: 7,
    },
    // Target ~0 (audit P7), met. What a revisited grid costs per tile: zero when the grid hands back the URL
    // the browser already has and the redirect may be cached, and a full delivery otherwise. Was 7: the token
    // was minted from `now` and the redirect was `no-store`, so every revisit paid the first-view cost again.
    // Now a preview URL is minted from the hour and versioned by its rendition, and its redirect is
    // `private, max-age` (`delivery::PREVIEW_MAX_AGE`).
    Budget {
        route: "thumbnail revisit",
        statements: 0,
    },
    // Target ≤ 5 (audit P4): `caller::authorize` alone is 7 for an administrator, and `/me` adds the one
    // identity read.
    Budget {
        route: "auth: /me as admin",
        statements: 8,
    },
    // The same for a caller scoped to an asset group, which is most callers: the role read and
    // `check_groups_are_renderable` are two statements an administrator's shortcut skips.
    Budget {
        route: "auth: /me as group member",
        statements: 10,
    },
    // Audit P6: one statement per facet, in sequence — two fields and four built-ins here, so a tenant with
    // more facetable fields pays one more per field. Target: one statement for the rail. This is the rail
    // the grid draws beside an empty query.
    Budget {
        route: "facet rail (browse)",
        statements: 23,
    },
    // The rail beside a ranked search: one more, the visibility re-check of the index's ids, which are then
    // bound into every facet statement.
    Budget {
        route: "facet rail (search)",
        statements: 24,
    },
];

#[tokio::test]
async fn read_paths_stay_within_their_statement_budgets() {
    let f = Fixture::start(BUDGET_ASSETS, Explain::Off).await;
    index_the_library(&f).await;

    let mut measured: Vec<(&'static str, Measured)> = Vec::new();

    let grid = format!("/assets?limit={PAGE}");
    measured.push(("grid page", f.measure(&grid, &f.admin).await));
    measured.push((
        "search page",
        f.measure(&format!("/search?q=harbour&limit={PAGE}"), &f.admin)
            .await,
    ));
    measured.push((
        "asset detail",
        f.measure(&format!("/assets/{}", f.newest), &f.admin).await,
    ));

    // A thumbnail as the grid hands it out: the first tile of the page above.
    let first = f.first_thumbnail(&grid).await;
    let thumbnail = f.measure_public(&first).await;
    // A revisit, a wall-clock second later: tokens carry their expiry to the second, so any sooner and a
    // freshly minted URL would match by coincidence rather than by design.
    let start = chrono::Utc::now().timestamp();
    while chrono::Utc::now().timestamp() == start {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let again = f.first_thumbnail(&grid).await;
    let revisit = if again == first && thumbnail.browser_may_reuse {
        // The browser has this URL's redirect and may use it: nothing reaches the server.
        Measured::nothing()
    } else {
        f.measure_public(&again).await
    };
    measured.push(("thumbnail (/d/)", thumbnail));
    measured.push(("thumbnail revisit", revisit));

    measured.push(("auth: /me as admin", f.measure("/me", &f.admin).await));
    measured.push((
        "auth: /me as group member",
        f.measure("/me", &f.member).await,
    ));
    measured.push((
        "facet rail (browse)",
        f.measure("/search/facets?q=", &f.admin).await,
    ));
    measured.push((
        "facet rail (search)",
        f.measure("/search/facets?q=harbour", &f.admin).await,
    ));

    // The table first, every route, so one failure does not hide the rest — and so `--nocapture` prints the
    // numbers a PR quoting them needs.
    println!("\n{:<28} {:>8} {:>8}", "route", "budget", "measured");
    let mut failures = Vec::new();
    for (route, m) in &measured {
        let budget = BUDGETS
            .iter()
            .find(|b| b.route == *route)
            .unwrap_or_else(|| panic!("no budget for {route}"));
        println!("{route:<28} {:>8} {:>8}", budget.statements, m.count());
        if m.count() > budget.statements {
            failures.push(format!(
                "{route}: {} statements, budget {} — a regression. It ran:\n{}",
                m.count(),
                budget.statements,
                m.listing()
            ));
        } else if m.count() < budget.statements {
            failures.push(format!(
                "{route}: {} statements, budget {} — cheaper than the budget. Lower it to {} in BUDGETS so \
                 the improvement is kept.",
                m.count(),
                budget.statements,
                m.count()
            ));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n\n"));
}

/// Proves the plan capture works, on every run, so the ignored shape assertions below cannot pass vacuously
/// the day they are switched on — and so a change that breaks the capture is caught by CI rather than by the
/// person who next runs `--ignored`.
#[tokio::test]
async fn the_grid_query_plan_is_captured_from_the_handler() {
    let f = Fixture::start(PLAN_ASSETS, Explain::On).await;
    let plans = f.grid_plans().await;
    assert!(
        plans.iter().any(|p| scans(p, "assets")),
        "no captured plan scans `assets`, so auto_explain did not reach the grid query; captured:\n{}",
        plans.iter().map(query_text).collect::<Vec<_>>().join("\n")
    );
}

/// The grid page visits rows in proportion to the page, not to the library (audit P1).
///
/// Three properties of every statement the grid request runs, on 100,000 assets:
///
/// - no `WindowAgg`: `count(*) OVER ()` forces every matching row through the joins before `LIMIT` applies;
/// - no sequential scan of `assets`: paging is an index walk, not a sort of the library;
/// - no plan node produces more than ten pages' worth of rows, counting every loop. This is the one that
///   catches a fix which moves the full count into a second statement instead of removing it.
#[tokio::test]
#[ignore = "fixed by grid-keyset-paging: count(*) OVER () still pushes every asset through the placement join"]
async fn the_grid_query_visits_a_page_of_rows_not_the_library() {
    let f = Fixture::start(PLAN_ASSETS, Explain::On).await;
    let plans = f.grid_plans().await;
    assert!(
        plans.iter().any(|p| scans(p, "assets")),
        "no captured plan scans `assets`; the capture is broken, not the query"
    );

    let mut problems = Vec::new();
    let ceiling = (PAGE * 10) as f64;
    for plan in &plans {
        for node in nodes(plan) {
            let kind = node["Node Type"].as_str().unwrap_or_default();
            if kind == "WindowAgg" {
                problems.push(format!("a WindowAgg in: {}", query_text(plan)));
            }
            if kind == "Seq Scan" && node["Relation Name"] == "assets" {
                problems.push(format!(
                    "a sequential scan of assets in: {}",
                    query_text(plan)
                ));
            }
            let rows = node["Actual Rows"].as_f64().unwrap_or(0.0)
                * node["Actual Loops"].as_f64().unwrap_or(1.0);
            if rows > ceiling {
                problems.push(format!(
                    "{kind}{} produced {rows} rows (ceiling {ceiling}) in: {}",
                    node["Relation Name"]
                        .as_str()
                        .map(|r| format!(" on {r}"))
                        .unwrap_or_default(),
                    query_text(plan)
                ));
            }
        }
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

// ─── fixture ────────────────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum Explain {
    Off,
    On,
}

struct Fixture {
    _pg: PostgresHarness,
    wire: wire::Wire,
    /// Scoped to the tenant schema, for seeding. Connects directly, not through the relay.
    tenant: PgPool,
    app: axum::Router,
    indexes: Arc<dam_search::IndexPool>,
    /// A tenant administrator's key.
    admin: String,
    /// A key for a member whose role reads one asset group, which holds the whole library.
    member: String,
    /// The most recently created asset.
    newest: Uuid,
}

impl Fixture {
    async fn start(assets: i64, explain: Explain) -> Self {
        let pg = PostgresHarness::start().await.expect("start postgres");
        let url = pg.url();
        migrate::global(&url).await.expect("global");
        migrate::tenant(&url, "t_acme").await.expect("tenant");
        let global = pg.pool().clone();
        let tenant = pg.pool_for_schema("t_acme").await.expect("tenant pool");

        let tenant_id: Uuid = sqlx::query_scalar(
            "INSERT INTO dam_global.tenants \
             (id, slug, schema_name, display_name, storage_prefix, status) \
             VALUES (gen_random_uuid(), 'acme', 't_acme', 'Acme', 'acme/', 'active') RETURNING id",
        )
        .fetch_one(&global)
        .await
        .expect("tenant");

        let newest = seed(&tenant, assets).await;

        let admin = member(&global, tenant_id, "admin@example.com", &[], true).await;
        sqlx::query(
            "INSERT INTO roles (id, key, label, permissions, asset_group_ids, all_asset_groups) \
             SELECT gen_random_uuid(), 'viewer', 'Viewer', '{asset:read}', ARRAY[id], false \
             FROM asset_groups WHERE key = 'library'",
        )
        .execute(&tenant)
        .await
        .expect("role");
        let member = member(&global, tenant_id, "viewer@example.com", &["viewer"], false).await;

        // The app's pool reaches Postgres through the relay, and is otherwise what `damd` builds.
        let wire = wire::Wire::start(pg.port()).await;
        let mut options = PgConnectOptions::from_str(&url)
            .expect("url")
            .port(wire.port())
            // The relay reads the protocol in the clear. TLS would also put an untyped byte in the backend
            // stream that the reader would have to special-case for no benefit on a loopback socket.
            .ssl_mode(PgSslMode::Disable);
        if explain == Explain::On {
            // Loaded per session through the startup packet, so no server configuration is needed and the
            // shared-server mode (`DAM_TEST_PG_URL`) works too. `notice` sends each plan to the client, where
            // the relay reads it; `log_analyze` adds actual row counts, `log_timing` off keeps it cheap.
            options = options.options([
                ("session_preload_libraries", "auto_explain"),
                ("auto_explain.log_min_duration", "0"),
                ("auto_explain.log_format", "json"),
                ("auto_explain.log_level", "notice"),
                ("auto_explain.log_analyze", "on"),
                ("auto_explain.log_timing", "off"),
            ]);
        }
        let app_pool = PgPoolOptions::new()
            .max_connections(4)
            .min_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(10))
            .connect_with(options)
            .await
            .expect("app pool");

        let indexes = Arc::new(dam_search::IndexPool::new(dam_search::PoolConfig::new(
            tempfile::tempdir().expect("tempdir").keep(),
        )));
        let app = dam_api::app::router(
            &dam_core::config::Config::default(),
            dam_api::app::AppDeps {
                global: app_pool,
                store: Arc::new(dam_store::FakeS3Store::with_test_clock().0),
                delivery_store: Arc::new(dam_store::FakeS3Store::with_test_clock().0),
                indexes: Arc::clone(&indexes),
                keyring: dam_core::signed_url::Keyring::single(
                    "k1",
                    dam_core::Secret::new("perf-budget".to_owned()),
                ),
                model_transport: Arc::new(dam_ai::testing::Recorded::always(
                    200,
                    serde_json::json!({}),
                )),
                protocols: None,
            },
        );

        Self {
            _pg: pg,
            wire,
            tenant,
            app,
            indexes,
            admin,
            member,
            newest,
        }
    }

    async fn get(&self, path: &str, key: Option<&str>) -> axum::response::Response {
        let mut request = Request::get(path);
        if let Some(key) = key {
            request = request.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        self.app
            .clone()
            .oneshot(request.body(Body::empty()).expect("request"))
            .await
            .expect("response")
    }

    /// Warms, then measures twice and insists the two agree.
    async fn measure(&self, path: &str, key: &str) -> Measured {
        self.measure_with(path, Some(key)).await
    }

    /// The same for a public route, which authenticates by its token.
    async fn measure_public(&self, path: &str) -> Measured {
        self.measure_with(path, None).await
    }

    async fn measure_with(&self, path: &str, key: Option<&str>) -> Measured {
        // Warm-up, enough to put the request on every pooled connection: the first use of a connection can
        // add a type lookup, and the first use of a key stamps `last_used_at`.
        for _ in 0..6 {
            self.get(path, key).await;
        }
        let (response, first) = self.wire.record(self.get(path, key)).await;
        let status = response.status();
        assert!(
            status == StatusCode::OK || status == StatusCode::FOUND,
            "{path} answered {status}; a budget measured on an error path measures the wrong thing"
        );
        let browser_may_reuse = browser_may_reuse(&response);
        let (_, second) = self.wire.record(self.get(path, key)).await;
        assert_eq!(
            first.statements, second.statements,
            "{path} ran different statements on two identical requests, so its count is not a budget"
        );
        Measured {
            statements: first.statements,
            browser_may_reuse,
        }
    }

    /// The first tile's thumbnail URL, as a path this router answers.
    async fn first_thumbnail(&self, grid: &str) -> String {
        let response = self.get(grid, Some(&self.admin)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let page = json(response).await;
        let url = page["items"][0]["thumbnail_url"]
            .as_str()
            .unwrap_or_else(|| panic!("the first tile has no thumbnail_url: {page}"));
        // `server.public_url` is unset in the default config, so this is already a path; the strip is for the
        // day that changes.
        url.find("/d/")
            .map(|at| url[at..].to_owned())
            .expect("a delivery URL")
    }

    /// Every plan auto_explain reported while the grid page was answered.
    async fn grid_plans(&self) -> Vec<Value> {
        let grid = format!("/assets?limit={PAGE}");
        // Warm once, so the plans below are not the first use of each statement on its connection.
        self.get(&grid, Some(&self.admin)).await;
        let (response, tape) = self.wire.record(self.get(&grid, Some(&self.admin))).await;
        assert_eq!(response.status(), StatusCode::OK);
        tape.plans
    }
}

async fn json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    serde_json::from_slice(&bytes).expect("json")
}

/// Whether a browser may answer the next request for this URL from its own cache.
///
/// A private cache may reuse a response that says `max-age` greater than zero and neither `no-store` nor
/// `no-cache`. That is all a grid revisit needs: the redirect, and the presigned URL behind it, come from the
/// browser instead of from us.
fn browser_may_reuse(response: &axum::response::Response) -> bool {
    let Some(value) = response
        .headers()
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let directives: Vec<String> = value
        .split(',')
        .map(|d| d.trim().to_ascii_lowercase())
        .collect();
    let forbidden = directives
        .iter()
        .any(|d| d == "no-store" || d == "no-cache");
    let fresh = directives.iter().any(|d| {
        d.strip_prefix("max-age=")
            .and_then(|s| s.parse::<u64>().ok())
            .is_some_and(|age| age > 0)
    });
    fresh && !forbidden
}

struct Measured {
    statements: Vec<String>,
    browser_may_reuse: bool,
}

impl Measured {
    fn nothing() -> Self {
        Self {
            statements: Vec::new(),
            browser_may_reuse: true,
        }
    }

    fn count(&self) -> usize {
        self.statements.len()
    }

    fn listing(&self) -> String {
        self.statements
            .iter()
            .enumerate()
            .map(|(i, sql)| {
                let one_line: String = sql.split_whitespace().collect::<Vec<_>>().join(" ");
                let short: String = one_line.chars().take(160).collect();
                format!("  {:>3}. {short}", i + 1)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// A tenant administrator or role-holding member, with a key.
async fn member(
    global: &PgPool,
    tenant_id: Uuid,
    email: &str,
    roles: &[&str],
    admin: bool,
) -> String {
    let identity: Uuid = sqlx::query_scalar(
        "INSERT INTO dam_global.identities (id, email, display_name) \
         VALUES (gen_random_uuid(), $1, $1) RETURNING id",
    )
    .bind(email)
    .fetch_one(global)
    .await
    .expect("identity");
    sqlx::query(
        "INSERT INTO dam_global.tenant_members (tenant_id, identity_id, role_names, is_tenant_admin) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(tenant_id)
    .bind(identity)
    .bind(roles.iter().map(|r| (*r).to_owned()).collect::<Vec<_>>())
    .bind(admin)
    .execute(global)
    .await
    .expect("membership");
    let key = auth::ApiKey::generate();
    sqlx::query(
        "INSERT INTO dam_global.api_keys \
         (id, tenant_id, identity_id, name, key_prefix, key_hash, scopes) \
         VALUES (gen_random_uuid(), $1, $2, 'perf', $3, $4, '{}')",
    )
    .bind(tenant_id)
    .bind(identity)
    .bind(key.prefix())
    .bind(key.hash())
    .execute(global)
    .await
    .expect("api key");
    key.into_plaintext()
}

/// Seeds `n` assets in set-based statements, returning the newest.
///
/// `generate_series`, never the API: a hundred thousand uploads would be minutes of pipeline for rows whose
/// only job is to exist. Each asset gets what a derived image has — metadata, a placement for its original, a
/// thumbnail — because the grid joins all three, and a library without them has a cheaper plan than any real
/// one. Half are named `harbour-*` so a search fills a page with room to spare.
async fn seed(tenant: &PgPool, n: i64) -> Uuid {
    for field in [("brand", "select", false), ("subject", "multiselect", true)] {
        sqlx::query(
            "INSERT INTO field_defs (id, key, label, kind, multivalued, facetable, display_order) \
             VALUES (gen_random_uuid(), $1, $1, $2, $3, true, 1)",
        )
        .bind(field.0)
        .bind(field.1)
        .bind(field.2)
        .execute(tenant)
        .await
        .expect("field def");
    }

    sqlx::query(
        "INSERT INTO assets \
           (id, content_hash, filename, mime, bytes, width, height, version_group_id, created_at) \
         SELECT id, encode(sha256(convert_to(id::text, 'UTF8')), 'hex'), \
                CASE WHEN i % 2 = 0 THEN 'harbour-' ELSE 'street-' END || i || '.jpg', \
                'image/jpeg', 2000000 + i, 4000, 3000, id, \
                now() - make_interval(secs => i) \
         FROM (SELECT i, gen_random_uuid() AS id FROM generate_series(1, $1) AS i) AS s",
    )
    .bind(n)
    .execute(tenant)
    .await
    .expect("assets");

    sqlx::query(
        "INSERT INTO asset_metadata (asset_id, values) \
         SELECT id, jsonb_build_object( \
                  'brand', (ARRAY['acme', 'globex', 'initech'])[(1 + bytes % 3)::int], \
                  'subject', jsonb_build_array((ARRAY['boat', 'quay', 'gull', 'net'])[(1 + bytes % 4)::int])) \
         FROM assets",
    )
    .execute(tenant)
    .await
    .expect("metadata");

    let pool_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO object_placements (object_key, pool_id, asset_id, size_bytes, checksum) \
         SELECT 'acme/o/' || content_hash, $1, id, bytes, content_hash FROM assets",
    )
    .bind(pool_id)
    .execute(tenant)
    .await
    .expect("placements");

    let thumb = &dam_media::profiles::THUMB_256;
    sqlx::query(
        "INSERT INTO derivatives (id, asset_id, role, profile, op_hash, object_key, mime, bytes) \
         SELECT gen_random_uuid(), id, $1, $2, $3, 'acme/t/' || content_hash, 'image/webp', 9000 \
         FROM assets",
    )
    .bind(thumb.role)
    .bind(thumb.name)
    .bind(thumb.op_hash())
    .execute(tenant)
    .await
    .expect("thumbnails");

    sqlx::query(
        "INSERT INTO asset_groups (id, key, label) VALUES (gen_random_uuid(), 'library', 'Library')",
    )
    .execute(tenant)
    .await
    .expect("group");
    sqlx::query(
        "INSERT INTO asset_group_members (group_id, asset_id) \
         SELECT g.id, a.id FROM asset_groups g CROSS JOIN assets a WHERE g.key = 'library'",
    )
    .execute(tenant)
    .await
    .expect("membership");

    // Statistics, so the planner sees the library it would in production rather than an empty-table guess.
    sqlx::query("ANALYZE")
        .execute(tenant)
        .await
        .expect("analyze");

    sqlx::query_scalar("SELECT id FROM assets ORDER BY created_at DESC, id DESC LIMIT 1")
        .fetch_one(tenant)
        .await
        .expect("newest")
}

/// Builds the tenant's search index from the seeded rows, with the schema the search handler will ask for.
async fn index_the_library(f: &Fixture) {
    let slug = dam_core::TenantSlug::new("acme").expect("slug");
    let defs = dam_db::fields::load(&f.tenant).await.expect("field defs");
    let schema = dam_search::schema::IndexSchema::new(defs);
    let stats = dam_search::reindex::tenant(
        &f.tenant,
        &f.indexes,
        &slug,
        &schema,
        dam_search::reindex::DEFAULT_BATCH,
    )
    .await
    .expect("reindex");
    assert_eq!(stats.indexed, usize::try_from(BUDGET_ASSETS).unwrap());
}

// ─── plan helpers ───────────────────────────────────────────────────────────────────────────────────────

/// Every node of an auto_explain plan, depth first.
fn nodes(plan: &Value) -> Vec<&Value> {
    fn walk<'a>(node: &'a Value, out: &mut Vec<&'a Value>) {
        out.push(node);
        if let Some(children) = node["Plans"].as_array() {
            for child in children {
                walk(child, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(&plan["Plan"], &mut out);
    out
}

fn scans(plan: &Value, relation: &str) -> bool {
    nodes(plan)
        .iter()
        .any(|node| node["Relation Name"] == relation)
}

fn query_text(plan: &Value) -> String {
    let text = plan["Query Text"].as_str().unwrap_or("<no query text>");
    let one_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    one_line.chars().take(200).collect()
}

// ─── the relay ──────────────────────────────────────────────────────────────────────────────────────────

/// A TCP relay between the app's pool and Postgres that records what the server is asked to do.
///
/// Reads the frontend/backend protocol (PostgreSQL docs, "Message Formats") without changing a byte. Only
/// what a budget needs is decoded: `Query`, and `Parse`/`Bind`/`Execute` to name the statement an `Execute`
/// ran, from the frontend; `NoticeResponse` from the backend, because that is where auto_explain at
/// `log_level = notice` puts a plan.
mod wire {
    use serde_json::Value;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, PoisonError};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
    use tokio::net::{TcpListener, TcpStream};

    /// What the server was asked while recording.
    #[derive(Debug, Default)]
    pub struct Tape {
        /// One entry per statement run, as SQL text.
        pub statements: Vec<String>,
        /// One entry per plan auto_explain reported. Empty unless the session loaded it.
        pub plans: Vec<Value>,
    }

    #[derive(Debug, Default)]
    struct Shared {
        recording: bool,
        tape: Tape,
        /// Set when the relay saw something it cannot read, so a broken count fails loudly instead of
        /// reading as a cheap request.
        broken: Option<String>,
    }

    #[derive(Debug)]
    pub struct Wire {
        port: u16,
        shared: Arc<Mutex<Shared>>,
    }

    impl Wire {
        /// Listens on a free loopback port and relays each connection to `upstream` on loopback.
        pub async fn start(upstream: u16) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
            let port = listener.local_addr().expect("local addr").port();
            let shared = Arc::new(Mutex::new(Shared::default()));
            let accepting = Arc::clone(&shared);
            tokio::spawn(async move {
                while let Ok((client, _)) = listener.accept().await {
                    let shared = Arc::clone(&accepting);
                    tokio::spawn(async move {
                        let Ok(server) = TcpStream::connect(("127.0.0.1", upstream)).await else {
                            return;
                        };
                        let (client_read, client_write) = client.into_split();
                        let (server_read, server_write) = server.into_split();
                        let up = pump(
                            client_read,
                            server_write,
                            Parser::new(Side::Frontend),
                            Arc::clone(&shared),
                        );
                        let down = pump(
                            server_read,
                            client_write,
                            Parser::new(Side::Backend),
                            shared,
                        );
                        tokio::join!(up, down);
                    });
                }
            });
            Self { port, shared }
        }

        pub fn port(&self) -> u16 {
            self.port
        }

        /// Runs `work` and returns what the server was asked to do meanwhile.
        pub async fn record<F: Future>(&self, work: F) -> (F::Output, Tape) {
            {
                let mut shared = self.lock();
                shared.tape = Tape::default();
                shared.recording = true;
            }
            let output = work.await;
            // A transaction dropped without a commit queues its ROLLBACK and sends it when the connection is
            // next touched, which can be just after the response. A moment's grace attributes it to the
            // request that caused it rather than to whichever one comes next.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let mut shared = self.lock();
            shared.recording = false;
            if let Some(reason) = shared.broken.take() {
                panic!("the relay could not read the protocol: {reason}");
            }
            (output, std::mem::take(&mut shared.tape))
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
            self.shared.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }

    async fn pump(
        mut from: OwnedReadHalf,
        mut to: OwnedWriteHalf,
        mut parser: Parser,
        shared: Arc<Mutex<Shared>>,
    ) {
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let n = match from.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            // Recorded before it is forwarded, so a statement the server has answered is always on the tape
            // by the time its answer reaches the app.
            parser.feed(&chunk[..n], &shared);
            if to.write_all(&chunk[..n]).await.is_err() {
                break;
            }
        }
        let _ = to.shutdown().await;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Side {
        Frontend,
        Backend,
    }

    /// Protocol 3.0's startup code, and the two negotiation requests that precede a startup message.
    const PROTOCOL_3: u32 = 196_608;
    const SSL_REQUEST: u32 = 80_877_103;
    const GSSENC_REQUEST: u32 = 80_877_104;

    struct Parser {
        side: Side,
        buffer: Vec<u8>,
        /// The frontend's first message has no type byte. The backend's are all typed.
        started: bool,
        /// Prepared statement name → SQL, per connection. The unnamed statement is `""`.
        prepared: HashMap<String, String>,
        /// Portal name → statement name.
        portals: HashMap<String, String>,
    }

    impl Parser {
        fn new(side: Side) -> Self {
            Self {
                side,
                buffer: Vec::new(),
                started: side == Side::Backend,
                prepared: HashMap::new(),
                portals: HashMap::new(),
            }
        }

        fn feed(&mut self, bytes: &[u8], shared: &Mutex<Shared>) {
            self.buffer.extend_from_slice(bytes);
            loop {
                if !self.started {
                    let Some(len) = be_len(&self.buffer, 0) else {
                        return;
                    };
                    if self.buffer.len() < len || len < 8 {
                        return;
                    }
                    let code = u32::from_be_bytes([
                        self.buffer[4],
                        self.buffer[5],
                        self.buffer[6],
                        self.buffer[7],
                    ]);
                    match code {
                        PROTOCOL_3 => self.started = true,
                        SSL_REQUEST | GSSENC_REQUEST => {
                            lock(shared).broken = Some(
                                "the client asked for TLS or GSS; connect with sslmode=disable"
                                    .to_owned(),
                            );
                        }
                        _ => {}
                    }
                    self.buffer.drain(..len);
                    continue;
                }
                if self.buffer.len() < 5 {
                    return;
                }
                let tag = self.buffer[0];
                let Some(len) = be_len(&self.buffer, 1) else {
                    return;
                };
                if self.buffer.len() < 1 + len || len < 4 {
                    return;
                }
                let body: Vec<u8> = self.buffer[5..1 + len].to_vec();
                self.buffer.drain(..1 + len);
                self.message(tag, &body, shared);
            }
        }

        fn message(&mut self, tag: u8, body: &[u8], shared: &Mutex<Shared>) {
            match (self.side, tag) {
                (Side::Frontend, b'Q') => {
                    let (sql, _) = cstr(body, 0);
                    record(shared, |tape| tape.statements.push(sql));
                }
                (Side::Frontend, b'P') => {
                    let (name, at) = cstr(body, 0);
                    let (sql, _) = cstr(body, at);
                    self.prepared.insert(name, sql);
                }
                (Side::Frontend, b'B') => {
                    let (portal, at) = cstr(body, 0);
                    let (statement, _) = cstr(body, at);
                    self.portals.insert(portal, statement);
                }
                (Side::Frontend, b'E') => {
                    let (portal, _) = cstr(body, 0);
                    let sql = self
                        .portals
                        .get(&portal)
                        .and_then(|statement| self.prepared.get(statement))
                        .cloned()
                        .unwrap_or_else(|| {
                            "<a statement prepared before recording began>".to_owned()
                        });
                    record(shared, |tape| tape.statements.push(sql));
                }
                (Side::Backend, b'N') => {
                    if let Some(plan) = notice_plan(body) {
                        record(shared, |tape| tape.plans.push(plan));
                    }
                }
                _ => {}
            }
        }
    }

    /// The plan in an auto_explain notice: `duration: … ms  plan:\n{json}`.
    fn notice_plan(body: &[u8]) -> Option<Value> {
        let mut at = 0;
        while at < body.len() && body[at] != 0 {
            let field = body[at];
            let (value, next) = cstr(body, at + 1);
            at = next;
            if field == b'M' {
                let (_, json) = value.split_once("plan:\n")?;
                return serde_json::from_str(json).ok();
            }
        }
        None
    }

    fn record(shared: &Mutex<Shared>, write: impl FnOnce(&mut Tape)) {
        let mut shared = lock(shared);
        if shared.recording {
            write(&mut shared.tape);
        }
    }

    fn lock(shared: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
        shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A message length at `at`, which counts itself but not the type byte.
    fn be_len(buffer: &[u8], at: usize) -> Option<usize> {
        let bytes: [u8; 4] = buffer.get(at..at + 4)?.try_into().ok()?;
        usize::try_from(u32::from_be_bytes(bytes)).ok()
    }

    /// A NUL-terminated string at `at`, and the offset after its terminator.
    fn cstr(body: &[u8], at: usize) -> (String, usize) {
        let rest = body.get(at..).unwrap_or_default();
        let end = rest.iter().position(|b| *b == 0).unwrap_or(rest.len());
        (
            String::from_utf8_lossy(&rest[..end]).into_owned(),
            at + end + 1,
        )
    }
}
