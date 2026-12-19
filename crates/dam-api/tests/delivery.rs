//! Signed delivery (3.1) — the one chokepoint every download passes through.
//!
//! D12 says rights are enforced at the point of distribution rather than recorded and hoped for. The
//! property that makes that true is not that the handler checks rights — it is **when** it checks them.
//!
//! A signed URL proves we issued this exact request unaltered. It does not prove entitlement. Rights are
//! evaluated at delivery, so a URL issued on Monday under a valid licence stops working on Tuesday when the
//! licence lapses. If the signature authorised, every URL ever issued would be an outstanding grant that
//! nothing could withdraw — and the same mechanism is what 3.3's revocation-on-an-issued-URL depends on.
//!
//! One container; the cases are functions over a borrowed fixture.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{DateTime, Duration, TimeZone, Utc};
use dam_api::delivery::{self, DeliveryState};
use dam_core::Secret;
use dam_core::rights_eval::Usage;
use dam_core::signed_url::Keyring;
use dam_db::{migrate, testing::PostgresHarness};
use dam_store::{BlobStore, FakeS3Store, Key};
use sqlx::PgPool;
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 8, 18, 12, 0, 0).unwrap()
}
/// The delivery tenant these tests run as.
///
/// A constant rather than a literal in two places: the fixture builds `DeliveryState` with it and the
/// helpers below mint tokens claiming it, and since G22 put the tenant *inside* the signature those two
/// have to agree or every token in this file verifies against the wrong library.
const TENANT: Uuid = Uuid::from_u128(0xacc0);

struct Fixture {
    _pg: PostgresHarness,
    pool: PgPool,
    state: DeliveryState,
    app: axum::Router,
    tenant_id: Uuid,
    /// The harness URL, so a case that needs a *second* tenant can migrate its schema.
    url: String,
}

async fn fixture() -> Fixture {
    let pg = PostgresHarness::start().await.expect("start postgres");
    let url = pg.url();
    migrate::global(&url).await.expect("global");
    migrate::tenant(&url, "t_acme").await.expect("tenant");
    let pool = pg.pool_for_schema("t_acme").await.expect("pool");

    // A real control-plane row, which delivery now requires: since G22b it reads the tenant out of the
    // signed claim and resolves the slug through `provision::slug_of`, so a tenant that exists only as a
    // constant in this file gets a flat refusal — correctly, and that is what a suspended tenant gets too.
    sqlx::query(
        "INSERT INTO dam_global.tenants \
         (id, slug, schema_name, display_name, storage_prefix, status) \
         VALUES ($1, 'acme', 't_acme', 'Acme', 'acme/', 'active')",
    )
    .bind(TENANT)
    .execute(&pool)
    .await
    .expect("tenant row");

    let store: Arc<dyn BlobStore> = Arc::new(FakeS3Store::with_test_clock().0);
    let keyring = Keyring::single("k1", Secret::new("a-signing-key".to_owned()));
    let tenant_id = TENANT;
    // A fixed clock, so "expired" and "lapsed" mean the same thing to the test and the handler. With the
    // handler reading the wall clock, a token minted one second before the fixture's `now()` was still in
    // the *future* in real time, and the expiry case passed a 302 while claiming to test a 404.
    let clock = Arc::new(dam_core::TestClock::new());
    clock.set(now());
    let state = DeliveryState::new(pool.clone(), store, keyring).with_clock(clock.clone());
    let app = delivery::router(state.clone());

    Fixture {
        _pg: pg,
        pool,
        state,
        app,
        tenant_id,
        url,
    }
}

/// An asset with an original object and a `web-2048` derivative, both present in the store.
async fn asset_with_bytes(f: &Fixture, label: &str) -> Uuid {
    let id = Uuid::new_v4();
    // A real BLAKE3 hex digest, because `Key::original` validates it — the key is *derived* from the hash
    // rather than stored, which is what makes a delivery URL unable to name an object the hash does not
    // account for.
    let content_hash = blake3::hash(label.as_bytes()).to_hex().to_string();
    sqlx::query(
        "INSERT INTO assets (id, content_hash, filename, mime, bytes, version_group_id) \
         VALUES ($1, $2, $3, 'image/jpeg', 10, $1)",
    )
    .bind(id)
    .bind(&content_hash)
    .bind(format!("{label}.jpg"))
    .execute(&f.pool)
    .await
    .expect("asset");

    // The `op_hash` must be the profile's real one. Delivery resolves name -> profile -> op_hash -> row, so
    // a fixture inventing a hash is a fixture whose derivative is correctly never served — which is how
    // this test caught the change.
    let profile = dam_media::profiles::by_name("web-2048").expect("a built-in profile");
    let derivative = format!("acme/p/{label}-2048");
    sqlx::query(
        "INSERT INTO derivatives (id, asset_id, role, profile, op_hash, object_key, mime, bytes) \
         VALUES (gen_random_uuid(), $1, $2, $3, $4, $5, 'image/jpeg', 5)",
    )
    .bind(id)
    .bind(profile.role)
    .bind(profile.name)
    .bind(profile.op_hash())
    .bind(&derivative)
    .execute(&f.pool)
    .await
    .expect("derivative");
    id
}

/// Records the original's placement in an archive class, as the lifecycle engine would.
async fn archive_the_original(f: &Fixture, asset_id: Uuid, class: &str) {
    let content_hash: String = sqlx::query_scalar("SELECT content_hash FROM assets WHERE id = $1")
        .bind(asset_id)
        .fetch_one(&f.pool)
        .await
        .expect("hash");
    let pool_id: Uuid = sqlx::query_scalar(
        "INSERT INTO dam_global.storage_pools \
           (id, tenant_id, name, driver, bucket, credentials_ref, storage_class, latency_class) \
         VALUES (gen_random_uuid(), NULL, $1, 's3', 'b', 'test', $2, 'hours') RETURNING id",
    )
    .bind(format!("cold-{asset_id}"))
    .bind(class)
    .fetch_one(&f.pool)
    .await
    .expect("pool");
    sqlx::query(
        "INSERT INTO object_placements \
           (object_key, pool_id, asset_id, size_bytes, checksum, storage_class, state) \
         VALUES ($1, $2, $3, 10, 'x', $4, 'present')",
    )
    .bind(format!(
        "acme/o/{}/{}",
        &content_hash[..2],
        &content_hash[2..4]
    ))
    .bind(pool_id)
    .bind(asset_id)
    .bind(class)
    .execute(&f.pool)
    .await
    .expect("placement");
}

/// §6.5: cold bytes are a `202` with an ETA, not an error and not a redirect to a failing GET.
///
/// Before this, the redirect was minted regardless and S3 answered the browser with an
/// `InvalidObjectState` XML document — a failure that happened after the hand-off, in a response damrs never
/// saw and no amount of reading our own logs would explain.
async fn an_archived_original_is_a_202_with_an_eta(f: &Fixture) {
    let id = asset_with_bytes(f, "in-deep-archive").await;
    licence(f, id, None).await;
    archive_the_original(f, id, "DEEP_ARCHIVE").await;

    let token = delivery::issue(
        &f.state,
        delivery::Scope {
            tenant_id: f.tenant_id,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        dam_media::profiles::ORIGINAL,
        &web(),
        None,
        Duration::hours(1),
        now(),
    )
    .await
    .expect("issue");

    let response = get(&f.app, &token).await;
    assert_eq!(
        response.status(),
        StatusCode::ACCEPTED,
        "the asset exists and the caller is entitled to it — what is missing is time, so a 404 would be a \
         lie and a 503 would invite retrying for forty-eight hours",
    );
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .expect("body"),
    )
    .expect("json");
    assert_eq!(body["storage_class"], "DEEP_ARCHIVE", "{body}");
    assert_eq!(
        body["restore_url"],
        format!("/assets/{id}/restore"),
        "and where to ask, so a client does not have to know the URL shape: {body}",
    );
}

/// The grid must still look like a grid.
///
/// A derivative is its own object in its own namespace and `Key::is_tier_exempt` keeps the lifecycle engine
/// off it, so a thumbnail is deliverable whatever the original's class.
///
/// This case exists because the first version of the archival check ignored the claim's transform and read
/// the original's placement for *every* delivery — so archiving one asset turned its grid cell into a
/// placeholder while the badge beside it said Archived. Found by archiving one real asset and looking at the
/// screen; no test would have caught it, because no test archived anything.
async fn a_derivative_of_an_archived_asset_is_still_delivered(f: &Fixture) {
    let id = asset_with_bytes(f, "cold-original-warm-proxy").await;
    licence(f, id, None).await;
    archive_the_original(f, id, "GLACIER").await;

    let token = delivery::issue(
        &f.state,
        delivery::Scope {
            tenant_id: f.tenant_id,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "web-2048",
        &web(),
        None,
        Duration::hours(1),
        now(),
    )
    .await
    .expect("issue");

    assert_eq!(
        get(&f.app, &token).await.status(),
        StatusCode::FOUND,
        "the proxy is warm and the grid depends on it; only a claim on the original can be archived",
    );
}

/// A restored copy delivers, and an expired one stops.
///
/// The trap the schema comments warn about twice: `restore_state` and the storage class are independent, so a
/// row still saying `available` past its window would mint a URL that 403s at S3 with nothing on our side
/// explaining it. The expiry is the authority, not the state.
async fn a_restored_copy_is_delivered_until_it_lapses(f: &Fixture) {
    let id = asset_with_bytes(f, "thawed").await;
    licence(f, id, None).await;
    archive_the_original(f, id, "GLACIER").await;
    sqlx::query(
        "UPDATE object_placements \
         SET restore_state = 'available', restore_expires_at = $2 \
         WHERE asset_id = $1",
    )
    .bind(id)
    .bind(now() + Duration::days(3))
    .execute(&f.pool)
    .await
    .expect("a warm copy");

    let token = delivery::issue(
        &f.state,
        delivery::Scope {
            tenant_id: f.tenant_id,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        dam_media::profiles::ORIGINAL,
        &web(),
        None,
        Duration::hours(1),
        now(),
    )
    .await
    .expect("issue");
    assert_eq!(
        get(&f.app, &token).await.status(),
        StatusCode::FOUND,
        "a restored copy is the whole point of restoring: it must deliver",
    );

    // Past the window. The class never changed, so the asset is archived again.
    sqlx::query("UPDATE object_placements SET restore_expires_at = $2 WHERE asset_id = $1")
        .bind(id)
        .bind(now() - Duration::hours(1))
        .execute(&f.pool)
        .await
        .expect("lapse it");
    assert_eq!(
        get(&f.app, &token).await.status(),
        StatusCode::ACCEPTED,
        "and once the copy has lapsed the same URL must say so rather than 403 from someone else's API",
    );
}

/// Attaches a perpetual worldwide licence, optionally ending at `ends_at`.
async fn licence(f: &Fixture, asset_id: Uuid, ends_at: Option<DateTime<Utc>>) {
    let license_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO licenses (id, name, license_type, perpetual, ends_at) \
         VALUES ($1, 'worldwide', 'royalty_free', $2, $3)",
    )
    .bind(license_id)
    .bind(ends_at.is_none())
    .bind(ends_at)
    .execute(&f.pool)
    .await
    .expect("licence");
    sqlx::query(
        "INSERT INTO license_scopes (id, license_id, territories) \
         VALUES (gen_random_uuid(), $1, '{WORLD}')",
    )
    .bind(license_id)
    .execute(&f.pool)
    .await
    .expect("scope");
    sqlx::query("INSERT INTO asset_licenses (asset_id, license_id) VALUES ($1, $2)")
        .bind(asset_id)
        .bind(license_id)
        .execute(&f.pool)
        .await
        .expect("attach");
}

fn web() -> Usage {
    Usage {
        channel: "web".to_owned(),
        territory: "WORLD".to_owned(),
    }
}

async fn get(app: &axum::Router, token: &str) -> axum::http::Response<Body> {
    app.clone()
        .oneshot(
            Request::get(format!("/d/{token}"))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("router")
}

// ─── the happy path ─────────────────────────────────────────────────────────

async fn a_signed_url_for_a_licensed_asset_redirects_to_the_object(f: &Fixture) {
    let id = asset_with_bytes(f, "allowed").await;
    licence(f, id, None).await;

    let token = delivery::issue(
        &f.state,
        delivery::Scope {
            tenant_id: f.tenant_id,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "web-2048",
        &web(),
        None,
        Duration::minutes(10),
        now(),
    )
    .await
    .expect("issue");

    let response = get(&f.app, &token).await;
    assert_eq!(response.status(), StatusCode::FOUND);
    let location = response
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .expect("a Location header");
    assert!(
        location.contains("acme/p/allowed-2048"),
        "the redirect must point at the derivative, got {location}"
    );

    // Never cached by a shared cache: the URL embeds a credential and the verdict behind it can change at
    // any moment, so a proxy holding this redirect would serve access after it was withdrawn.
    let cache = response
        .headers()
        .get("cache-control")
        .and_then(|v| v.to_str().ok())
        .expect("Cache-Control");
    assert!(
        cache.contains("no-store") && cache.contains("private"),
        "got {cache}"
    );
}

async fn the_transform_selects_which_object_is_served(f: &Fixture) {
    // The transform is part of the signature and is resolved against `derivatives` rather than trusted as
    // a path. A transform that reached the key builder directly would be a path-traversal parameter that
    // *we had signed* — the signature would make it harder to notice, not safer.
    let id = asset_with_bytes(f, "transforms").await;
    licence(f, id, None).await;

    let original_key = Key::original(f.tenant_id, &blake3::hash(b"transforms").to_hex())
        .expect("a derived original key");
    for (transform, expected) in [
        ("original", original_key.as_str().to_owned()),
        ("web-2048", "acme/p/transforms-2048".to_owned()),
    ] {
        let token = delivery::issue(
            &f.state,
            delivery::Scope {
                tenant_id: f.tenant_id,
                slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
            },
            id,
            transform,
            &web(),
            None,
            Duration::minutes(10),
            now(),
        )
        .await
        .expect("issue");
        let response = get(&f.app, &token).await;
        assert_eq!(response.status(), StatusCode::FOUND, "{transform}");
        let location = response
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .expect("location");
        assert!(
            location.contains(&expected),
            "{transform} gave {location}, expected it to name {expected}"
        );
    }
}

async fn a_redefined_profile_misses_the_cache_instead_of_serving_stale_bytes(f: &Fixture) {
    // The property 3.2 exists for, and the bug 3.1 shipped with. `op_hash` covers size, format, quality,
    // fit, background, colour profile and rendering intent (§18.1). A lookup by profile *name* would keep
    // serving bytes rendered under the old definition forever — no error, nothing in a log, and a customer
    // seeing yesterday's quality setting indefinitely.
    //
    // Simulated by storing a derivative under a *different* recipe's hash, which is what an existing row
    // becomes the moment a profile is redefined.
    let id = asset_with_bytes(f, "redefined").await;
    licence(f, id, None).await;

    // Serving works while the recipe matches.
    let token = delivery::issue(
        &f.state,
        delivery::Scope {
            tenant_id: f.tenant_id,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "web-2048",
        &web(),
        None,
        Duration::minutes(10),
        now(),
    )
    .await
    .expect("issue");
    assert_eq!(get(&f.app, &token).await.status(), StatusCode::FOUND);

    // Now the profile changes. The stored row keeps its old hash, so the current recipe has no derivative.
    let profile = dam_media::profiles::by_name("web-2048").expect("profile");
    let mut redefined = *profile;
    redefined.revision += 1;
    assert_ne!(
        redefined.op_hash(),
        profile.op_hash(),
        "a revision bump must move the hash, or this test proves nothing"
    );

    sqlx::query("UPDATE derivatives SET op_hash = $2 WHERE asset_id = $1")
        .bind(id)
        .bind(redefined.op_hash())
        .execute(&f.pool)
        .await
        .expect("simulate a redefinition");

    assert_eq!(
        get(&f.app, &token).await.status(),
        StatusCode::NOT_FOUND,
        "a derivative rendered under a superseded recipe must not be served"
    );
}

async fn a_serve_is_recorded_at_most_once_an_hour(f: &Fixture) {
    // The lifecycle engine reads `last_served_at` to decide what is cold enough to evict. Writing it on
    // every delivery turns the hottest read path in the system into a write, costing a row of WAL per
    // download — the same argument `auth::LAST_USED_RESOLUTION` makes about API keys.
    let id = asset_with_bytes(f, "served").await;
    licence(f, id, None).await;
    let token = delivery::issue(
        &f.state,
        delivery::Scope {
            tenant_id: f.tenant_id,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "web-2048",
        &web(),
        None,
        Duration::minutes(10),
        now(),
    )
    .await
    .expect("issue");

    for _ in 0..3 {
        assert_eq!(get(&f.app, &token).await.status(), StatusCode::FOUND);
    }

    let served: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT last_served_at FROM derivatives WHERE asset_id = $1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .expect("last_served_at");
    assert_eq!(
        served,
        Some(now()),
        "the first delivery records the serve at the clock's instant"
    );

    // A second write inside the window is refused, which is what makes the throttle observable.
    let derivative_id: Uuid = sqlx::query_scalar("SELECT id FROM derivatives WHERE asset_id = $1")
        .bind(id)
        .fetch_one(&f.pool)
        .await
        .expect("id");
    assert!(
        !dam_db::derivatives::mark_served(&f.pool, derivative_id, now())
            .await
            .expect("mark"),
        "a second serve inside the resolution window must not write"
    );
    assert!(
        dam_db::derivatives::mark_served(
            &f.pool,
            derivative_id,
            now() + dam_db::derivatives::SERVED_RESOLUTION + Duration::seconds(1)
        )
        .await
        .expect("mark"),
        "and a serve past the window must"
    );
}

async fn an_unknown_transform_is_not_deliverable(f: &Fixture) {
    // `print-a3` is not a built-in profile and not one of this tenant's conversions, so there is nothing for a
    // token to name. It is refused at the *mint*, which is the change a live portal forced: a URL that cannot
    // resolve is a broken image on somebody's page, and issuing one and letting the fetch 404 put the discovery
    // in a browser rather than in the call that asked.
    let id = asset_with_bytes(f, "no-such-profile").await;
    licence(f, id, None).await;

    let refused = delivery::issue(
        &f.state,
        delivery::Scope {
            tenant_id: f.tenant_id,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "print-a3",
        &web(),
        None,
        Duration::minutes(10),
        now(),
    )
    .await;
    assert!(
        matches!(refused, Err(delivery::Refusal::NotDeliverable)),
        "an unknown transform must not mint a URL: {refused:?}"
    );

    // And the fetch still refuses a name that stopped resolving *after* a token was issued — a stale URL, which
    // is the only way this branch is now reachable. A deleted conversion is that: `by_key` covers a withdrawn
    // one on purpose, but a row that is gone resolves to nothing.
    sqlx::query(
        "INSERT INTO conversions \
         (id, key, label, description, media_class, max_width, max_height, format, quality, fit) \
         VALUES (gen_random_uuid(), 'poster-a2', 'Poster', 'For a wall.', 'image', 3000, 3000, \
                 'jpeg', 90, 'contain')",
    )
    .execute(&f.pool)
    .await
    .expect("conversion");
    let conversion =
        dam_db::conversions::by_key(&mut f.pool.acquire().await.expect("conn"), "poster-a2")
            .await
            .expect("read")
            .expect("present");
    sqlx::query(
        "INSERT INTO derivatives (id, asset_id, role, profile, op_hash, object_key, mime, bytes) \
         VALUES (gen_random_uuid(), $1, 'rendition', 'poster-a2', $2, $3, 'image/jpeg', 5)",
    )
    .bind(id)
    .bind(conversion.op_hash().expect("renderable"))
    .bind("acme/p/no-such-profile-a2")
    .execute(&f.pool)
    .await
    .expect("derivative");

    let token = delivery::issue(
        &f.state,
        delivery::Scope {
            tenant_id: f.tenant_id,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "poster-a2",
        &web(),
        None,
        Duration::minutes(10),
        now(),
    )
    .await
    .expect("issue");
    assert_eq!(get(&f.app, &token).await.status(), StatusCode::FOUND);

    sqlx::query("DELETE FROM conversions WHERE key = 'poster-a2'")
        .execute(&f.pool)
        .await
        .expect("delete");
    assert_eq!(
        get(&f.app, &token).await.status(),
        StatusCode::NOT_FOUND,
        "a token naming a transform that no longer resolves must answer like an unsigned one"
    );
}

async fn a_tenant_conversion_resolves_like_a_built_in(f: &Fixture) {
    // The gap only a live run found. The download endpoint minted a perfectly good signed URL for a tenant
    // format and this route 404'd it, because the transform was resolved against the built-in set alone. An API
    // test that asserted "a URL came back" could not see it; following the URL is what did.
    let id = asset_with_bytes(f, "tenant-format").await;
    licence(f, id, None).await;

    sqlx::query(
        "INSERT INTO conversions \
         (id, key, label, description, media_class, max_width, max_height, format, quality, fit) \
         VALUES (gen_random_uuid(), 'web-1600', 'Web JPEG', 'For a web page.', 'image', 1600, 1600, \
                 'jpeg', 82, 'contain')",
    )
    .execute(&f.pool)
    .await
    .expect("conversion");

    let conversion =
        dam_db::conversions::by_key(&mut f.pool.acquire().await.expect("conn"), "web-1600")
            .await
            .expect("read")
            .expect("present");
    // The conversion's own `op_hash`, as the worker records it. A fixture inventing a hash would record a
    // derivative that is correctly never found, which would make this case pass for the wrong reason.
    sqlx::query(
        "INSERT INTO derivatives (id, asset_id, role, profile, op_hash, object_key, mime, bytes) \
         VALUES (gen_random_uuid(), $1, 'rendition', 'web-1600', $2, $3, 'image/jpeg', 5)",
    )
    .bind(id)
    .bind(conversion.op_hash().expect("renderable"))
    .bind("acme/p/tenant-format-1600")
    .execute(&f.pool)
    .await
    .expect("derivative");
    // No object is written: delivery presigns a key rather than reading it, which is what the other cases in
    // this suite rely on too. What is being tested here is the *resolution* of a name to a key.

    let token = delivery::issue(
        &f.state,
        delivery::Scope {
            tenant_id: f.tenant_id,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "web-1600",
        &web(),
        None,
        Duration::minutes(10),
        now(),
    )
    .await
    .expect("issue");
    assert_eq!(
        get(&f.app, &token).await.status(),
        StatusCode::FOUND,
        "a tenant conversion's URL does not resolve"
    );

    // Withdrawing it does not break the link. The token carries the key, and a link issued while the format was
    // offered was a promise; an administrator tidying a list must not retract it.
    sqlx::query("UPDATE conversions SET is_active = false WHERE key = 'web-1600'")
        .execute(&f.pool)
        .await
        .expect("withdraw");
    assert_eq!(
        get(&f.app, &token).await.status(),
        StatusCode::FOUND,
        "withdrawing a format broke a link that was already issued"
    );
}

// ─── the D12 property ───────────────────────────────────────────────────────

async fn a_valid_signature_over_an_unlicensed_asset_is_still_refused(f: &Fixture) {
    // The heart of it. The signature is ours and unaltered; the asset has no licence. If the signature
    // authorised, this would serve bytes.
    let id = asset_with_bytes(f, "unlicensed").await;
    // No licence attached.

    // Issuing already refuses, which is the first half — a link that looks valid in an email and fails when
    // clicked is worse than an error in front of the person who can fix it.
    let refused = delivery::issue(
        &f.state,
        delivery::Scope {
            tenant_id: f.tenant_id,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "web-2048",
        &web(),
        None,
        Duration::minutes(10),
        now(),
    )
    .await;
    assert!(
        matches!(refused, Err(delivery::Refusal::RightsDenied { .. })),
        "issuing must refuse an unlicensed asset: {refused:?}"
    );

    // And it refuses the same way when the rendition is missing too. Rights are checked first on purpose: a
    // caller with no licence must not be able to tell from the refusal whether the bytes exist, which is what
    // they would learn if the cheaper check ran first.
    sqlx::query("DELETE FROM derivatives WHERE asset_id = $1")
        .bind(id)
        .execute(&f.pool)
        .await
        .expect("delete the rendition");
    let still_rights = delivery::issue(
        &f.state,
        delivery::Scope {
            tenant_id: f.tenant_id,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "web-2048",
        &web(),
        None,
        Duration::minutes(10),
        now(),
    )
    .await;
    assert!(
        matches!(still_rights, Err(delivery::Refusal::RightsDenied { .. })),
        "a missing rendition must not shadow the rights refusal: {still_rights:?}"
    );

    // And a token minted directly — as one issued before the licence was removed would be — is refused at
    // delivery. This is the half that matters.
    let token = mint_directly(f, id, "web-2048", &web(), now() + Duration::minutes(10));
    let response = get(&f.app, &token).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let body = body_json(response).await;
    assert_eq!(body["error"], "rights_denied");
    assert_eq!(body["rights_state"], "unknown");
    assert_eq!(
        body["reasons"][0], "no_license",
        "a customer who cannot download their own asset needs to know why: {body}"
    );
}

async fn a_licence_that_lapses_after_issue_stops_an_already_issued_url(f: &Fixture) {
    // The property revocation depends on. The URL was valid when minted and the licence ends before it is
    // used — nothing about the token changes, and it must stop working.
    let id = asset_with_bytes(f, "lapsing").await;
    licence(f, id, Some(now() + Duration::days(2))).await;

    // Valid at issue.
    let token = delivery::issue(
        &f.state,
        delivery::Scope {
            tenant_id: f.tenant_id,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "web-2048",
        &web(),
        None,
        // Deliberately outliving the licence, which is exactly the case that must not work later.
        Duration::hours(20),
        now(),
    )
    .await
    .expect("issue");
    assert_eq!(get(&f.app, &token).await.status(), StatusCode::FOUND);

    // Now expire the licence by moving it into the past, which is what a lapse looks like to the evaluator.
    sqlx::query("UPDATE licenses SET ends_at = $1, perpetual = false")
        .bind(now() - Duration::days(1))
        .execute(&f.pool)
        .await
        .expect("lapse");
    dam_db::rights::invalidate(&f.pool, id)
        .await
        .expect("invalidate");

    let response = get(&f.app, &token).await;
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "the same token, unchanged, must stop working once the licence has lapsed"
    );
    let body = body_json(response).await;
    assert_eq!(body["rights_state"], "denied");
}

async fn a_legal_hold_stops_delivery_of_an_already_issued_url(f: &Fixture) {
    // A legal hold arrives as an instruction to stop distributing *now*, so it has to bite on URLs already
    // in circulation. This is the same mechanism as a lapse, reached a different way.
    let id = asset_with_bytes(f, "held").await;
    licence(f, id, None).await;
    let token = delivery::issue(
        &f.state,
        delivery::Scope {
            tenant_id: f.tenant_id,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "web-2048",
        &web(),
        None,
        Duration::hours(20),
        now(),
    )
    .await
    .expect("issue");
    assert_eq!(get(&f.app, &token).await.status(), StatusCode::FOUND);

    sqlx::query("UPDATE assets SET legal_hold = true WHERE id = $1")
        .bind(id)
        .execute(&f.pool)
        .await
        .expect("hold");
    dam_db::rights::invalidate(&f.pool, id)
        .await
        .expect("invalidate");

    let response = get(&f.app, &token).await;
    assert_eq_forbidden(&response);
    let body = body_json(response).await;
    assert_eq!(body["reasons"][0], "legal_hold");
}

async fn the_channel_in_the_token_selects_which_licence_terms_apply(f: &Fixture) {
    // Signed, so it cannot be edited — and it decides the answer. A licence scoped to editorial must not
    // deliver an advertising request, and the only reason it cannot is that the channel is inside the
    // signature.
    let id = asset_with_bytes(f, "editorial-only").await;
    let license_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO licenses (id, name, license_type, perpetual) \
         VALUES ($1, 'editorial', 'editorial_only', true)",
    )
    .bind(license_id)
    .execute(&f.pool)
    .await
    .expect("licence");
    sqlx::query(
        "INSERT INTO license_scopes (id, license_id, territories, channels) \
         VALUES (gen_random_uuid(), $1, '{WORLD}', '{editorial}')",
    )
    .bind(license_id)
    .execute(&f.pool)
    .await
    .expect("scope");
    sqlx::query("INSERT INTO asset_licenses (asset_id, license_id) VALUES ($1, $2)")
        .bind(id)
        .bind(license_id)
        .execute(&f.pool)
        .await
        .expect("attach");

    let editorial = Usage {
        channel: "editorial".to_owned(),
        territory: "WORLD".to_owned(),
    };
    let allowed = delivery::issue(
        &f.state,
        delivery::Scope {
            tenant_id: f.tenant_id,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "web-2048",
        &editorial,
        None,
        Duration::minutes(10),
        now(),
    )
    .await
    .expect("editorial is licensed");
    assert_eq!(get(&f.app, &allowed).await.status(), StatusCode::FOUND);

    // The advertising request is refused, and a token minted for it directly is refused at delivery too.
    let advertising = Usage {
        channel: "advertising".to_owned(),
        territory: "WORLD".to_owned(),
    };
    assert!(
        delivery::issue(
            &f.state,
            delivery::Scope {
                tenant_id: f.tenant_id,
                slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
            },
            id,
            "web-2048",
            &advertising,
            None,
            Duration::minutes(10),
            now()
        )
        .await
        .is_err()
    );
    let forged_channel = mint_directly(
        f,
        id,
        "web-2048",
        &advertising,
        now() + Duration::minutes(10),
    );
    assert_eq_forbidden(&get(&f.app, &forged_channel).await);
}

// ─── share links ────────────────────────────────────────────────────────────

async fn revoking_a_share_stops_a_url_it_already_issued(f: &Fixture) {
    // The requirement TASKS.md names for 3.3, and the reason the share id is inside the signature.
    //
    // Resolving the share token per request makes revoking the *share page* immediate. But a share mints
    // delivery URLs, and one of those is valid for its own TTL — so without re-checking, revoking a share
    // would leave every outstanding download URL working for up to a day. "Revoke" would mean "revoke,
    // eventually", which is not what anybody means when they revoke a link they sent to the wrong client.
    let id = asset_with_bytes(f, "shared").await;
    licence(f, id, None).await;

    let share = dam_db::shares::create(
        &mut f.pool.acquire().await.expect("conn"),
        &dam_db::shares::ShareSpec {
            kind: "asset",
            target_id: Some(id),
            search_query: None,
            passcode: None,
            expires_at: None,
            max_downloads: None,
            allow_original: false,
            requires_eula: false,
            created_by: None,
        },
    )
    .await
    .expect("create a share");

    let token = delivery::issue_for_share(
        &f.state,
        delivery::Scope {
            tenant_id: TENANT,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "web-2048",
        &web(),
        None,
        Some(share.id),
        // Deliberately long-lived, which is exactly the case revocation has to reach.
        Duration::hours(20),
        now(),
    )
    .await
    .expect("issue");

    assert_eq!(
        get(&f.app, &token).await.status(),
        StatusCode::FOUND,
        "the URL works while the share is live"
    );

    dam_db::shares::revoke(&mut f.pool.acquire().await.expect("conn"), share.id, now())
        .await
        .expect("revoke");

    assert_eq!(
        get(&f.app, &token).await.status(),
        StatusCode::NOT_FOUND,
        "the same URL, unchanged, must stop working the moment the share is revoked"
    );
}

async fn an_exhausted_share_stops_its_issued_urls_too(f: &Fixture) {
    // Same mechanism, different reason. A share with a download limit that has been spent is no longer live,
    // so URLs it issued stop — otherwise the limit bounds how many times the *share page* is opened rather
    // than how many times the asset leaves.
    let id = asset_with_bytes(f, "share-limited").await;
    licence(f, id, None).await;

    let share = dam_db::shares::create(
        &mut f.pool.acquire().await.expect("conn"),
        &dam_db::shares::ShareSpec {
            kind: "asset",
            target_id: Some(id),
            search_query: None,
            passcode: None,
            expires_at: None,
            max_downloads: Some(1),
            allow_original: false,
            requires_eula: false,
            created_by: None,
        },
    )
    .await
    .expect("create a share");

    let token = delivery::issue_for_share(
        &f.state,
        delivery::Scope {
            tenant_id: TENANT,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "web-2048",
        &web(),
        None,
        Some(share.id),
        Duration::hours(20),
        now(),
    )
    .await
    .expect("issue");
    assert_eq!(get(&f.app, &token).await.status(), StatusCode::FOUND);

    dam_db::shares::consume_download(&mut f.pool.acquire().await.expect("conn"), share.id, now())
        .await
        .expect("spend the one download");

    assert_eq!(
        get(&f.app, &token).await.status(),
        StatusCode::NOT_FOUND,
        "a spent limit must stop the URL, not just the share page"
    );
}

async fn an_expired_share_stops_its_issued_urls_too(f: &Fixture) {
    // The third way a share ends, and the one nothing asserted. Revocation and exhaustion were both covered;
    // expiry was not — and it is the commonest of the three, because an expiry date is what somebody sets when
    // they send a link to a client for a campaign. A mutation that made `is_live` ignore `expires_at` passed the
    // whole suite.
    //
    // The property is 3.3's: a share mints delivery URLs valid for their own TTL, so without re-checking the
    // share at delivery, an expiry date would mean "expires, and then keeps working for up to a day".
    let id = asset_with_bytes(f, "share-expiring").await;
    licence(f, id, None).await;

    let share = dam_db::shares::create(
        &mut f.pool.acquire().await.expect("conn"),
        &dam_db::shares::ShareSpec {
            kind: "asset",
            target_id: Some(id),
            search_query: None,
            passcode: None,
            // Live now, expired in an hour — so the URL below is legitimately issued and then goes stale.
            expires_at: Some(now() + Duration::hours(1)),
            max_downloads: None,
            allow_original: false,
            requires_eula: false,
            created_by: None,
        },
    )
    .await
    .expect("create a share");

    let token = delivery::issue_for_share(
        &f.state,
        delivery::Scope {
            tenant_id: TENANT,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "web-2048",
        &web(),
        None,
        Some(share.id),
        Duration::hours(12),
        now(),
    )
    .await
    .expect("issue through a live share");

    assert_eq!(
        get(&f.app, &token).await.status(),
        StatusCode::FOUND,
        "the premise: the URL works while the share is live"
    );

    // The share expires. The *token* has not — it was minted for twelve hours — so anything that stops it now
    // has to be the share check rather than the token's own expiry.
    sqlx::query("UPDATE share_links SET expires_at = $2 WHERE id = $1")
        .bind(share.id)
        .bind(now() - Duration::minutes(1))
        .execute(&f.pool)
        .await
        .expect("expire the share");

    assert_eq!(
        get(&f.app, &token).await.status(),
        StatusCode::NOT_FOUND,
        "an expired share must stop the URLs it already issued, not merely stop issuing new ones"
    );
}

async fn a_url_with_no_share_is_unaffected_by_share_state(f: &Fixture) {
    // The share check must be scoped to tokens that carry one. A URL issued to a logged-in user has no share
    // link, and must not be refused because some unrelated share was revoked.
    let id = asset_with_bytes(f, "no-share").await;
    licence(f, id, None).await;
    let token = delivery::issue(
        &f.state,
        delivery::Scope {
            tenant_id: f.tenant_id,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "web-2048",
        &web(),
        None,
        Duration::hours(1),
        now(),
    )
    .await
    .expect("issue");
    assert_eq!(get(&f.app, &token).await.status(), StatusCode::FOUND);
}

// ─── tokens that should get nowhere ─────────────────────────────────────────

async fn an_expiring_licence_still_delivers(f: &Fixture) {
    // `Expiring` is a warning with a deadline, not a refusal. A warning that blocks is a denial with extra
    // steps, and people route around it — which is how a licence reaches its end date with nobody having
    // renewed it. Made explicit rather than left incidental to another case.
    let id = asset_with_bytes(f, "expiring").await;
    licence(f, id, Some(now() + Duration::days(3))).await;

    let verdict = dam_db::rights::effective(&f.pool, id, &web(), now())
        .await
        .expect("evaluate");
    assert_eq!(
        verdict,
        dam_core::rights::RightsState::Expiring,
        "three days out is inside the notice window, so the fixture must actually be expiring"
    );

    let token = delivery::issue(
        &f.state,
        delivery::Scope {
            tenant_id: f.tenant_id,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "web-2048",
        &web(),
        None,
        Duration::minutes(10),
        now(),
    )
    .await
    .expect("an expiring licence must still issue");
    assert_eq!(get(&f.app, &token).await.status(), StatusCode::FOUND);
}

async fn a_tampered_or_unsigned_token_is_a_flat_404(f: &Fixture) {
    // Every signature failure answers identically. Distinguishing "bad signature" from "expired" tells a
    // forger their attempt was otherwise accepted, and 404 rather than 403 avoids confirming the asset
    // exists at all.
    let id = asset_with_bytes(f, "tamper").await;
    licence(f, id, None).await;
    let good = delivery::issue(
        &f.state,
        delivery::Scope {
            tenant_id: f.tenant_id,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "web-2048",
        &web(),
        None,
        Duration::minutes(10),
        now(),
    )
    .await
    .expect("issue");

    let (payload, signature) = good.split_once('.').expect("two parts");
    let candidates = vec![
        ("empty", String::new()),
        ("nonsense", "not-a-token".to_owned()),
        ("payload only", payload.to_owned()),
        ("signature only", signature.to_owned()),
        ("swapped halves", format!("{signature}.{payload}")),
        (
            "truncated signature",
            format!("{payload}.{}", &signature[..signature.len() - 4]),
        ),
    ];
    for (name, token) in candidates {
        let response = get(&f.app, &token).await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "{name} must be a flat 404, got {}",
            response.status()
        );
    }
}

async fn an_expired_token_is_refused_even_though_the_rights_are_fine(f: &Fixture) {
    let id = asset_with_bytes(f, "expired-token").await;
    licence(f, id, None).await;
    let token = mint_directly(f, id, "web-2048", &web(), now() - Duration::seconds(1));
    assert_eq!(get(&f.app, &token).await.status(), StatusCode::NOT_FOUND);
}

async fn a_deleted_asset_is_not_deliverable(f: &Fixture) {
    // Soft-deleted, licence intact, token valid. The delete is the answer, and it is a 404 — a 403 would
    // confirm the asset had existed.
    let id = asset_with_bytes(f, "deleted").await;
    licence(f, id, None).await;
    let token = delivery::issue(
        &f.state,
        delivery::Scope {
            tenant_id: f.tenant_id,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "web-2048",
        &web(),
        None,
        Duration::hours(1),
        now(),
    )
    .await
    .expect("issue");
    assert_eq!(get(&f.app, &token).await.status(), StatusCode::FOUND);

    sqlx::query("UPDATE assets SET deleted_at = now() WHERE id = $1")
        .bind(id)
        .execute(&f.pool)
        .await
        .expect("delete");
    assert_eq!(get(&f.app, &token).await.status(), StatusCode::NOT_FOUND);
}

async fn a_token_ttl_is_clamped_rather_than_refused(f: &Fixture) {
    // A caller asking for a year is asking for a share link. Answering with a 24-hour URL is more useful
    // than an error about a constant they cannot see — and 3.3 is the supported way to publish a URL.
    let id = asset_with_bytes(f, "clamped").await;
    licence(f, id, None).await;
    let token = delivery::issue(
        &f.state,
        delivery::Scope {
            tenant_id: f.tenant_id,
            slug: &dam_core::TenantSlug::new("acme").expect("a slug"),
        },
        id,
        "web-2048",
        &web(),
        None,
        Duration::days(365),
        now(),
    )
    .await
    .expect("issue");

    let claim = dam_core::signed_url::verify(
        &Keyring::single("k1", Secret::new("a-signing-key".to_owned())),
        &token,
        now(),
    )
    .expect("verifies");
    assert_eq!(
        claim.expires_at,
        now() + delivery::MAX_TOKEN_TTL,
        "a year must be clamped to the maximum, not honoured"
    );
}

// ─── helpers ────────────────────────────────────────────────────────────────

/// Signs a claim without going through `issue`, so a token can exist for a state `issue` would refuse.
///
/// That is the whole point of the D12 tests: the interesting case is a token that *was* legitimately issued
/// and whose asset has since changed, and this is how that state is reached in a test.
fn mint_directly(
    f: &Fixture,
    asset_id: Uuid,
    transform: &str,
    usage: &Usage,
    expires_at: DateTime<Utc>,
) -> String {
    dam_core::signed_url::sign(
        &Keyring::single("k1", Secret::new("a-signing-key".to_owned())),
        &dam_core::signed_url::DeliveryClaim {
            purpose: dam_core::signed_url::Purpose::Distribution,
            tenant_id: f.tenant_id,
            asset_id,
            transform: transform.to_owned(),
            channel: usage.channel.clone(),
            territory: usage.territory.clone(),
            identity_id: None,
            share_link_id: None,
            expires_at,
            key_id: String::new(),
        },
    )
    .expect("sign")
}

/// A token whose claim names a tenant other than the one this process serves.
///
/// Signed with the *same* keyring, which is the case that matters: a forged tenant is refused by the
/// signature and needs no handler check, so the only interesting token is one that verifies cleanly and
/// still names the wrong library. Two deployments sharing a signing key produce exactly that — a restored
/// backup, a staging environment cloned from production.
fn mint_for_another_tenant(
    asset_id: Uuid,
    transform: &str,
    usage: &Usage,
    tenant_id: Uuid,
) -> String {
    dam_core::signed_url::sign(
        &Keyring::single("k1", Secret::new("a-signing-key".to_owned())),
        &dam_core::signed_url::DeliveryClaim {
            purpose: dam_core::signed_url::Purpose::Distribution,
            // Not `TENANT`. Everything else about this token is valid.
            tenant_id,
            asset_id,
            transform: transform.to_owned(),
            channel: usage.channel.clone(),
            territory: usage.territory.clone(),
            identity_id: None,
            share_link_id: None,
            expires_at: now() + Duration::minutes(10),
            key_id: String::new(),
        },
    )
    .expect("sign")
}

async fn a_preview_token_claims_the_tenant_that_owns_the_asset(f: &Fixture) {
    // `sign_preview` used to stamp `DeliveryState::tenant_id` — whichever tenant *this process* delivers
    // for — rather than the tenant that owns the asset. Identical in a single-tenant deployment, and wrong
    // in the shape the API already supports: one process answering the asset endpoints for every tenant
    // while delivery serves one. A preview URL for an asset in tenant B then asserted it belonged to
    // tenant A.
    //
    // Found by decoding a token the running dev stack had just minted: an asset in `initech` carrying
    // `acme`'s id in its claim. Nothing observable changed, because a claim naming a tenant this process
    // does not serve 404s either way — it stops being harmless when G22b resolves the library from the
    // claim instead of from configuration.
    let id = asset_with_bytes(f, "preview-tenant").await;
    let other = Uuid::from_u128(0xbeef);

    let url = f
        .state
        .sign_preview(
            other,
            id,
            "web-2048",
            Uuid::from_u128(0x1de),
            Duration::minutes(10),
            now(),
        )
        .expect("mint");

    let token = url.rsplit('/').next().expect("a token in the url");
    let claim = dam_core::signed_url::verify(
        &Keyring::single("k1", Secret::new("a-signing-key".to_owned())),
        token,
        now(),
    )
    .expect("the mint signs with the fixture keyring");

    assert_eq!(
        claim.tenant_id, other,
        "the claim carries the tenant passed in, not the one this process delivers for"
    );
    assert_ne!(
        claim.tenant_id, f.tenant_id,
        "and the two are genuinely different here, or this test asserts nothing"
    );
}

async fn a_token_for_another_tenant_is_refused_however_valid_it_is(f: &Fixture) {
    // G22 put the tenant inside the signature. Before that a delivery URL named an asset and no tenant, so
    // a process could only ever serve the one tenant its configuration named — and a token from a
    // deployment sharing its signing key would be answered out of *this* library, hitting either a 404 for
    // the wrong reason or, if the two happened to share an asset id, the wrong asset.
    let id = asset_with_bytes(f, "cross-tenant").await;
    licence(f, id, None).await;

    // The premise: the same asset, same transform, same keyring, differing only in the tenant, is served.
    let ours = mint_directly(f, id, "web-2048", &web(), now() + Duration::minutes(10));
    assert_eq!(
        get(&f.app, &ours).await.status(),
        StatusCode::FOUND,
        "the control: this token differs from the one below only in which tenant it names"
    );

    // A tenant that does not exist: `provision::slug_of` finds nothing and the request stops before any
    // library is opened. Flat 404, saying nothing about which ids exist.
    let unknown = mint_for_another_tenant(id, "web-2048", &web(), Uuid::from_u128(0xbeef));
    assert_eq!(
        get(&f.app, &unknown).await.status(),
        StatusCode::NOT_FOUND,
        "a token naming no active tenant is not deliverable, and says nothing about why"
    );

    // And the case that matters more, now that G22b resolves the library *from* the claim: a tenant that
    // genuinely exists and is active. Nothing refuses this token on tenant grounds — instead every read is
    // scoped to that tenant's schema, the asset is not in it, and the refusal comes from the library
    // itself. That is the protection being structural rather than a comparison: there is no longer a code
    // path on which a token could be answered out of the wrong library, so there is nothing to forget.
    let other_id: Uuid = sqlx::query_scalar(
        "INSERT INTO dam_global.tenants \
         (id, slug, schema_name, display_name, storage_prefix, status) \
         VALUES (gen_random_uuid(), 'globex', 't_globex', 'Globex', 'globex/', 'active') \
         RETURNING id",
    )
    .fetch_one(&f.pool)
    .await
    .expect("a second tenant");
    migrate::tenant(&f.url, "t_globex")
        .await
        .expect("its schema");

    let theirs = mint_for_another_tenant(id, "web-2048", &web(), other_id);
    assert_eq!(
        get(&f.app, &theirs).await.status(),
        StatusCode::NOT_FOUND,
        "an active tenant's token asks that tenant's library, which does not hold this asset"
    );
}

// ─── the internal-preview purpose (A.7) ─────────────────────────────────────

/// A live share link over `asset_id`.
///
/// Live matters: the delivery handler re-checks the share before anything else, so a share that does not exist
/// refuses the token for a reason that has nothing to do with what a test is asserting.
async fn live_share(f: &Fixture, asset_id: Uuid) -> Uuid {
    dam_db::shares::create(
        &mut f.pool.acquire().await.expect("conn"),
        &dam_db::shares::ShareSpec {
            kind: "asset",
            target_id: Some(asset_id),
            search_query: None,
            passcode: None,
            expires_at: None,
            max_downloads: None,
            allow_original: false,
            requires_eula: false,
            created_by: None,
        },
    )
    .await
    .expect("create a share")
    .id
}

/// A preview token minted the way the asset endpoints mint one.
fn mint_preview(asset_id: Uuid, transform: &str, identity: Option<Uuid>) -> String {
    dam_core::signed_url::sign(
        &Keyring::single("k1", Secret::new("a-signing-key".to_owned())),
        &dam_core::signed_url::DeliveryClaim {
            purpose: dam_core::signed_url::Purpose::InternalPreview,
            tenant_id: TENANT,
            asset_id,
            transform: transform.to_owned(),
            channel: "internal".to_owned(),
            territory: "WORLD".to_owned(),
            identity_id: identity,
            share_link_id: None,
            expires_at: now() + Duration::hours(1),
            key_id: String::new(),
        },
    )
    .expect("sign")
}

async fn a_preview_of_an_unlicensed_asset_is_delivered(f: &Fixture) {
    // The whole point of A.7. An asset with no licence is `RightsState::Unknown` and unknown denies, so a
    // *download* of this asset is refused — the case below asserts that has not changed. A thumbnail in the
    // DAM's own grid is internal cataloguing rather than distribution, and this is what makes a fresh library
    // show anything at all.
    let asset_id = asset_with_bytes(f, "preview-unlicensed").await;

    // The distribution path still says no, on the same asset, in the same test.
    let download = mint_directly(
        f,
        asset_id,
        "web-2048",
        &web(),
        now() + Duration::minutes(5),
    );
    assert_eq_forbidden(&get(&f.app, &download).await);

    let preview = mint_preview(asset_id, "web-2048", Some(Uuid::from_u128(0x1de)));
    let response = get(&f.app, &preview).await;
    assert_eq!(
        response.status(),
        StatusCode::FOUND,
        "an internal preview of an unlicensed asset is delivered; a download of it is not"
    );
}

/// The `X-Amz-Expires` a presigned redirect carries, from the fake store's URL shape.
fn presigned_for(response: &axum::http::Response<Body>) -> u64 {
    let location = response
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .expect("a Location header");
    location
        .split(['?', '&'])
        .find_map(|pair| pair.strip_prefix("X-Amz-Expires="))
        .and_then(|secs| secs.parse().ok())
        .unwrap_or_else(|| panic!("no X-Amz-Expires in {location}"))
}

fn cache_control(response: &axum::http::Response<Body>) -> String {
    response
        .headers()
        .get("cache-control")
        .and_then(|v| v.to_str().ok())
        .expect("Cache-Control")
        .to_owned()
}

async fn a_preview_redirect_may_be_kept_by_the_browser_that_asked(f: &Fixture) {
    // A grid revisited is sixty thumbnails the browser drew seconds ago. With the redirect `no-store`, every one
    // was a fresh delivery; a preview may now be kept, privately and briefly, and the presigned URL it points at
    // outlives the cache entry so a reused redirect still lands.
    let asset_id = asset_with_bytes(f, "preview-cached").await;
    let preview = mint_preview(asset_id, "web-2048", Some(Uuid::from_u128(0x1de)));
    let response = get(&f.app, &preview).await;
    assert_eq!(response.status(), StatusCode::FOUND);
    let max_age = delivery::PREVIEW_MAX_AGE.as_secs();
    assert_eq!(
        cache_control(&response),
        format!("private, max-age={max_age}")
    );
    assert!(
        presigned_for(&response) > max_age,
        "a cached redirect must not outlive the URL it points at"
    );

    // Never past the token: one with five minutes left is kept for five minutes.
    let ending = dam_core::signed_url::sign(
        &Keyring::single("k1", Secret::new("a-signing-key".to_owned())),
        &dam_core::signed_url::DeliveryClaim {
            purpose: dam_core::signed_url::Purpose::InternalPreview,
            tenant_id: TENANT,
            asset_id,
            transform: "web-2048".to_owned(),
            channel: "internal".to_owned(),
            territory: "WORLD".to_owned(),
            identity_id: Some(Uuid::from_u128(0x1de)),
            share_link_id: None,
            expires_at: now() + Duration::minutes(5),
            key_id: String::new(),
        },
    )
    .expect("sign");
    let response = get(&f.app, &ending).await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(cache_control(&response), "private, max-age=300");

    // A download is unchanged: not kept, and a presignature of seconds.
    licence(f, asset_id, None).await;
    let download = mint_directly(
        f,
        asset_id,
        "web-2048",
        &web(),
        now() + Duration::minutes(5),
    );
    let response = get(&f.app, &download).await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(cache_control(&response), "private, no-store");
    assert_eq!(presigned_for(&response), delivery::PRESIGN_TTL.as_secs());
}

async fn a_preview_of_the_original_is_refused(f: &Fixture) {
    // Restriction one. The original is the thing a licence is *about*, so an internal preview may never name
    // it — and this is checked at delivery as well as at the mint, because a token minted before a restriction
    // tightened must stop working.
    let asset_id = asset_with_bytes(f, "preview-original").await;
    let token = mint_preview(asset_id, "original", Some(Uuid::from_u128(0x1de)));

    let response = get(&f.app, &token).await;
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "a preview token naming the original must be refused, not served"
    );
}

async fn a_preview_with_no_identity_is_refused(f: &Fixture) {
    // Restriction three. "Internal" means a member of the tenant; an anonymous internal preview is a
    // contradiction, and the audit trail needs to say which person a preview was issued to.
    let asset_id = asset_with_bytes(f, "preview-anonymous").await;
    let token = mint_preview(asset_id, "web-2048", None);

    assert_eq!(
        get(&f.app, &token).await.status(),
        StatusCode::NOT_FOUND,
        "a preview with no identity must be refused"
    );
}

async fn a_preview_token_cannot_carry_a_share_link(f: &Fixture) {
    // Restriction two, and the sharpest of the three: a share is distribution by definition, so an external
    // recipient looking at a thumbnail of an unlicensed asset is exactly the exposure the rights model exists
    // to prevent. Minted by hand, because nothing in the codebase will produce this combination.
    //
    // The share is **live**, and that matters: an earlier version of this case invented a share id that did not
    // exist, so `shares::is_live` refused the token before the preview restriction was ever consulted. The case
    // passed and proved nothing — a mutation allowing a shared preview survived it.
    let asset_id = asset_with_bytes(f, "preview-shared").await;
    let share_id = live_share(f, asset_id).await;

    let token = dam_core::signed_url::sign(
        &Keyring::single("k1", Secret::new("a-signing-key".to_owned())),
        &dam_core::signed_url::DeliveryClaim {
            purpose: dam_core::signed_url::Purpose::InternalPreview,
            tenant_id: f.tenant_id,
            asset_id,
            transform: "web-2048".to_owned(),
            channel: "internal".to_owned(),
            territory: "WORLD".to_owned(),
            identity_id: Some(Uuid::from_u128(0x1de)),
            share_link_id: Some(share_id),
            expires_at: now() + Duration::hours(1),
            key_id: String::new(),
        },
    )
    .expect("sign");

    assert_eq!(
        get(&f.app, &token).await.status(),
        StatusCode::NOT_FOUND,
        "a preview issued through a live share link must still be refused"
    );
}

async fn a_preview_of_a_name_that_is_not_a_profile_is_refused(f: &Fixture) {
    // The other half of restriction one. `original` is not a profile, and neither is a typo or a future
    // tenant-defined render — all three land here, and all three are refused rather than approximated.
    let asset_id = asset_with_bytes(f, "preview-unknown-profile").await;
    for transform in ["original", "thumb-512", "tenant-hero-banner"] {
        let token = mint_preview(asset_id, transform, Some(Uuid::from_u128(0x1de)));
        assert_eq!(
            get(&f.app, &token).await.status(),
            StatusCode::NOT_FOUND,
            "{transform} is not a built-in profile and must not be previewable"
        );
    }
}

async fn a_distribution_token_cannot_be_edited_into_a_preview(f: &Fixture) {
    // The forgery this design has to survive. If the purpose were outside the signature, anyone holding a
    // refused download URL could turn it into a preview and skip the rights check — strictly worse than not
    // having the feature at all.
    let asset_id = asset_with_bytes(f, "preview-forged").await;
    let download = mint_directly(
        f,
        asset_id,
        "web-2048",
        &web(),
        now() + Duration::minutes(5),
    );
    assert_eq_forbidden(&get(&f.app, &download).await);

    // The payload's purpose byte flipped from `Distribution` (1) to `InternalPreview` (2), signature untouched.
    let encoder = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let (payload_b64, signature_b64) = download.split_once('.').expect("two parts");
    let mut payload = base64::Engine::decode(&encoder, payload_b64).expect("decodes");
    // Version byte, a 4-byte length, then the purpose.
    assert_eq!(payload[5], 1, "the premise: this is a distribution token");
    payload[5] = 2;
    let forged = format!(
        "{}.{}",
        base64::Engine::encode(&encoder, &payload),
        signature_b64
    );

    assert_eq!(
        get(&f.app, &forged).await.status(),
        StatusCode::NOT_FOUND,
        "flipping the purpose must break the signature, not the rights check"
    );
}

fn assert_eq_forbidden(response: &axum::http::Response<Body>) {
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

async fn body_json(response: axum::http::Response<Body>) -> serde_json::Value {
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("body");
    serde_json::from_slice(&bytes).expect("json")
}

#[tokio::test]
async fn the_delivery_chokepoint_holds() {
    let f = fixture().await;

    a_signed_url_for_a_licensed_asset_redirects_to_the_object(&f).await;
    a_token_for_another_tenant_is_refused_however_valid_it_is(&f).await;
    a_preview_token_claims_the_tenant_that_owns_the_asset(&f).await;
    the_transform_selects_which_object_is_served(&f).await;
    an_unknown_transform_is_not_deliverable(&f).await;
    a_tenant_conversion_resolves_like_a_built_in(&f).await;
    a_redefined_profile_misses_the_cache_instead_of_serving_stale_bytes(&f).await;
    a_serve_is_recorded_at_most_once_an_hour(&f).await;

    a_valid_signature_over_an_unlicensed_asset_is_still_refused(&f).await;
    the_channel_in_the_token_selects_which_licence_terms_apply(&f).await;
    a_legal_hold_stops_delivery_of_an_already_issued_url(&f).await;

    an_expiring_licence_still_delivers(&f).await;
    revoking_a_share_stops_a_url_it_already_issued(&f).await;
    an_exhausted_share_stops_its_issued_urls_too(&f).await;
    an_expired_share_stops_its_issued_urls_too(&f).await;
    a_url_with_no_share_is_unaffected_by_share_state(&f).await;
    a_tampered_or_unsigned_token_is_a_flat_404(&f).await;
    an_expired_token_is_refused_even_though_the_rights_are_fine(&f).await;
    a_deleted_asset_is_not_deliverable(&f).await;
    a_token_ttl_is_clamped_rather_than_refused(&f).await;

    a_preview_of_an_unlicensed_asset_is_delivered(&f).await;
    a_preview_redirect_may_be_kept_by_the_browser_that_asked(&f).await;
    a_preview_of_the_original_is_refused(&f).await;
    a_preview_with_no_identity_is_refused(&f).await;
    a_preview_token_cannot_carry_a_share_link(&f).await;
    a_preview_of_a_name_that_is_not_a_profile_is_refused(&f).await;
    a_distribution_token_cannot_be_edited_into_a_preview(&f).await;

    an_archived_original_is_a_202_with_an_eta(&f).await;
    a_derivative_of_an_archived_asset_is_still_delivered(&f).await;
    a_restored_copy_is_delivered_until_it_lapses(&f).await;

    // Last: it edits every licence row, so it must not run before the cases above.
    a_licence_that_lapses_after_issue_stops_an_already_issued_url(&f).await;
}
