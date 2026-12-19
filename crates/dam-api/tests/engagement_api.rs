//! The engagement endpoints (Q.5b).
//!
//! `dam_db`'s suite proves the access rules and the arithmetic. What only exists here is the HTTP contract, and
//! three things that are decisions about the *interface*:
//!
//! - **A key with no person behind it is refused.** A rating is somebody's opinion; a machine key has none, and
//!   recording one against it would write a row nobody can ever own or clear. 403, because the caller is the
//!   problem rather than the request. Note that `caller::authorize` is what enforces this, for every endpoint —
//!   the check inside the engagement handlers is a fail-closed unwrap behind it, so mutating that unwrap does not
//!   change this suite's outcome. Asserted here anyway, because it is the contract this endpoint promises.
//! - **Read is enough.** Whoever may look at an asset may have an opinion about it. Requiring Manage would mean
//!   only administrators could favourite anything.
//! - **A hidden asset is 404, exactly like an absent one.** Two statuses would rebuild the existence oracle the
//!   db layer collapses.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use dam_api::engagement::{EngagementState, router};
use dam_db::{auth, migrate, testing::PostgresHarness};
use dam_search::{IndexPool, PoolConfig};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

struct Fixture {
    _pg: PostgresHarness,
    /// Held so the index directory outlives the fixture.
    _index_dir: tempfile::TempDir,
    /// The same pool the search router reads through, so a case can populate it.
    indexes: std::sync::Arc<IndexPool>,
    app: axum::Router,
    acme: PgPool,
    /// A tenant admin, with a person behind it.
    key: String,
    /// A second person, so "my rating" can be shown to be per-caller over HTTP too.
    other_key: String,
    /// A key with no identity: a service credential.
    machine_key: String,
    /// A person who may see only `group`.
    scoped_key: String,
    group: Uuid,
    /// The clock every preview token here is minted against, so a case can move it.
    clock: dam_core::TestClock,
}

async fn fixture() -> Fixture {
    let pg = PostgresHarness::start().await.expect("start postgres");
    let url = pg.url();
    migrate::global(&url).await.expect("global");
    migrate::tenant(&url, "t_acme").await.expect("acme");
    let global = pg.pool().clone();
    let acme = pg.pool_for_schema("t_acme").await.expect("acme pool");

    let key = provision(&global, "acme", "ada@example.com").await;
    let other_key = person_key(&global, "acme", "grace@example.com", &[], true).await;
    let machine_key = machine_key(&global, "acme").await;

    let group: Uuid = sqlx::query_scalar(
        "INSERT INTO asset_groups (id, key, label) VALUES (gen_random_uuid(), 'visible', 'Visible') \
         RETURNING id",
    )
    .fetch_one(&acme)
    .await
    .expect("group");
    // Group scoping lives on a role, and a tenant admin bypasses it — so the scoped caller needs a non-admin
    // membership naming a role bound to that one group.
    sqlx::query(
        "INSERT INTO roles (id, key, label, permissions, asset_group_ids, all_asset_groups) \
         VALUES (gen_random_uuid(), 'visible_only', 'Visible only', '{asset:read}', ARRAY[$1], false)",
    )
    .bind(group)
    .execute(&acme)
    .await
    .expect("role");
    let scoped_key = person_key(
        &global,
        "acme",
        "scoped@example.com",
        &["visible_only"],
        false,
    )
    .await;

    // The search router is mounted alongside, because the question this slice raises is whether `/search`
    // *answers* `is:favourite` rather than refusing it — the parser and the renderer are proven elsewhere, and
    // routing between them is what was untested.
    let index_dir = tempfile::tempdir().expect("index dir");
    let indexes = std::sync::Arc::new(IndexPool::new(PoolConfig::new(index_dir.path())));
    // A signer on both, because "the grid and the search results agree" turned out to include the *picture*,
    // and with no keyring neither side can mint one — so the disagreement was unassertable here.
    let clock = dam_core::TestClock::new();
    let delivery = std::sync::Arc::new(
        dam_api::delivery::DeliveryState::new(
            acme.clone(),
            std::sync::Arc::new(dam_store::FakeS3Store::with_test_clock().0),
            dam_core::signed_url::Keyring::single(
                "k1",
                dam_core::Secret::new("a-signing-key".to_owned()),
            ),
        )
        // A fixed clock, so every preview token this fixture mints uses the same `now`. The panel and the
        // ranked-search path must produce byte-identical thumbnail URLs; on the system clock they mint
        // microseconds apart and occasionally straddle a tick, which is the flake this removes.
        .with_clock(std::sync::Arc::new(clock.clone())),
    );
    let app = router(EngagementState {
        global: global.clone(),
        delivery: Some(std::sync::Arc::clone(&delivery)),
    })
    .merge(dam_api::search::router(dam_api::search::SearchState {
        global: global.clone(),
        indexes: std::sync::Arc::clone(&indexes),
        delivery: Some(std::sync::Arc::clone(&delivery)),
    }))
    // The asset routes too, because half of this slice is about engagement arriving *on the asset payload* —
    // and "the grid and the search results agree" is only checkable with both mounted.
    .merge(dam_api::assets::router(dam_api::assets::AssetState {
        global: global.clone(),
        delivery: Some(delivery),
    }));

    Fixture {
        _pg: pg,
        _index_dir: index_dir,
        indexes,
        app,
        acme,
        key,
        other_key,
        machine_key,
        scoped_key,
        group,
        clock,
    }
}

async fn provision(global: &PgPool, slug: &str, email: &str) -> String {
    let tenant_id: Uuid = sqlx::query_scalar(
        "INSERT INTO dam_global.tenants \
         (id, slug, schema_name, display_name, storage_prefix, status) \
         VALUES (gen_random_uuid(), $1, 't_' || $1, $1, $1 || '/', 'active') RETURNING id",
    )
    .bind(slug)
    .fetch_one(global)
    .await
    .expect("tenant");
    let identity = identity(global, email).await;
    sqlx::query(
        "INSERT INTO dam_global.tenant_members (tenant_id, identity_id, role_names, is_tenant_admin) \
         VALUES ($1, $2, '{}', true)",
    )
    .bind(tenant_id)
    .bind(identity)
    .execute(global)
    .await
    .expect("membership");
    issue(global, tenant_id, Some(identity), &[]).await
}

async fn identity(global: &PgPool, email: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO dam_global.identities (id, email, display_name) \
         VALUES (gen_random_uuid(), $1, $1) RETURNING id",
    )
    .bind(email)
    .fetch_one(global)
    .await
    .expect("identity")
}

async fn person_key(
    global: &PgPool,
    slug: &str,
    email: &str,
    roles: &[&str],
    admin: bool,
) -> String {
    let tenant_id: Uuid = sqlx::query_scalar("SELECT id FROM dam_global.tenants WHERE slug = $1")
        .bind(slug)
        .fetch_one(global)
        .await
        .expect("tenant");
    let identity = identity(global, email).await;
    sqlx::query(
        "INSERT INTO dam_global.tenant_members (tenant_id, identity_id, role_names, is_tenant_admin) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(tenant_id)
    .bind(identity)
    .bind(roles.iter().map(|r| (*r).to_owned()).collect::<Vec<String>>())
    .bind(admin)
    .execute(global)
    .await
    .expect("membership");
    issue(global, tenant_id, Some(identity), &[]).await
}

/// A key belonging to the tenant but to nobody in it.
///
/// This is the shape a service credential has, and building one is the only way to test the identity rule — no
/// other suite had needed a key with a null `identity_id`.
async fn machine_key(global: &PgPool, slug: &str) -> String {
    let tenant_id: Uuid = sqlx::query_scalar("SELECT id FROM dam_global.tenants WHERE slug = $1")
        .bind(slug)
        .fetch_one(global)
        .await
        .expect("tenant");
    issue(global, tenant_id, None, &["asset:read"]).await
}

async fn issue(global: &PgPool, tenant: Uuid, identity: Option<Uuid>, scopes: &[&str]) -> String {
    let api_key = auth::ApiKey::generate();
    sqlx::query(
        "INSERT INTO dam_global.api_keys \
         (id, tenant_id, identity_id, name, key_prefix, key_hash, scopes) \
         VALUES (gen_random_uuid(), $1, $2, 'test', $3, $4, $5)",
    )
    .bind(tenant)
    .bind(identity)
    .bind(api_key.prefix())
    .bind(api_key.hash())
    .bind(
        scopes
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<Vec<String>>(),
    )
    .execute(global)
    .await
    .expect("key");
    api_key.into_plaintext()
}

async fn asset(f: &Fixture, label: &str, in_group: bool) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO assets (id, content_hash, filename, mime, bytes, version_group_id) \
         VALUES ($1, $2, $3, 'image/jpeg', 10, $1)",
    )
    .bind(id)
    .bind(blake3::hash(label.as_bytes()).to_hex().to_string())
    .bind(format!("{label}.jpg"))
    .execute(&f.acme)
    .await
    .expect("asset");
    if in_group {
        sqlx::query("INSERT INTO asset_group_members (asset_id, group_id) VALUES ($1, $2)")
            .bind(id)
            .bind(f.group)
            .execute(&f.acme)
            .await
            .expect("membership");
    }
    id
}

/// Percent-encodes a query string value.
///
/// `stars:>=4` contains characters a URI will not carry raw, and a real client encodes them. Doing it here rather
/// than writing the encoded form into each case keeps the queries readable as the things a user types.
fn encode(q: &str) -> String {
    q.chars()
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '~' | ':' => c.to_string(),
            other => other
                .to_string()
                .bytes()
                .map(|b| format!("%{b:02X}"))
                .collect(),
        })
        .collect()
}

async fn call(
    f: &Fixture,
    method: &str,
    path: &str,
    key: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .header(header::CONTENT_TYPE, "application/json");
    let request = match &body {
        Some(json) => request.body(Body::from(json.to_string())).expect("request"),
        None => request.body(Body::empty()).expect("request"),
    };
    let response = f.app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn the_engagement_http_contract_holds() {
    let f = fixture().await;
    let visible = asset(&f, "visible", true).await;
    let hidden = asset(&f, "hidden", false).await;

    a_rating_comes_back_with_the_average_it_produced(&f, visible).await;
    my_stars_is_per_caller_over_http_too(&f, visible).await;
    stars_outside_one_to_five_are_422(&f, visible).await;
    clearing_is_delete_and_is_idempotent(&f, visible).await;
    favouriting_and_watching_are_idempotent_toggles(&f, visible).await;
    a_key_with_no_person_behind_it_is_forbidden(&f, visible).await;
    a_hidden_asset_is_404_exactly_like_an_absent_one(&f, hidden).await;
    the_private_lists_are_the_callers_own(&f, visible).await;
    a_scoped_caller_sees_only_what_they_may(&f, visible, hidden).await;
    search_answers_the_engagement_selectors_through_sql(&f, visible).await;
    engagement_reaches_the_grid_and_the_panel_in_one_request(&f, visible).await;
    favourites_first_puts_them_first_and_leaves_the_rest_alone(&f).await;
    a_ranked_search_result_carries_engagement_too(&f, visible).await;
    a_private_list_is_ordered_by_when_the_caller_added_each_one(&f).await;
    the_private_lists_carry_the_same_thumbnail_the_grid_does(&f, visible).await;
    the_rail_counts_what_the_grid_shows_for_every_syntax(&f).await;
    // Last: it moves the clock and re-renders the thumbnail the cases above compare.
    a_thumbnail_url_holds_until_the_hour_turns_or_the_rendition_changes(&f, visible).await;
}

/// The thumbnail URL a page hands out is the same on every request until the hour turns or the thumbnail is
/// re-rendered, and different after either.
///
/// Both halves matter because delivery lets the browser keep a preview's redirect. Same URL is what makes a
/// revisited grid cost nothing: a URL minted from `now` was new on every request, so nothing could be cached
/// on it. Different URL on a re-render is what stops that cache serving the old picture.
async fn a_thumbnail_url_holds_until_the_hour_turns_or_the_rendition_changes(
    f: &Fixture,
    visible: Uuid,
) {
    async fn thumbnail(f: &Fixture, asset: Uuid) -> String {
        let (_, panel) = call(f, "GET", &format!("/assets/{asset}"), &f.key, None).await;
        panel["thumbnail_url"]
            .as_str()
            .unwrap_or_else(|| panic!("an earlier case rendered a thumbnail: {panel}"))
            .to_owned()
    }

    let hour = chrono::DateTime::parse_from_rfc3339("2026-03-01T10:00:00Z")
        .expect("an instant")
        .with_timezone(&chrono::Utc);
    f.clock.set(hour + chrono::Duration::minutes(1));
    let first = thumbnail(f, visible).await;
    f.clock.set(hour + chrono::Duration::minutes(59));
    assert_eq!(
        thumbnail(f, visible).await,
        first,
        "within the hour the same rendition must be the same URL, or no browser can cache it"
    );

    f.clock.set(hour + chrono::Duration::minutes(61));
    let next_hour = thumbnail(f, visible).await;
    assert_ne!(next_hour, first, "the token turns over with the hour");

    // Re-rendered: the row is replaced, as an eviction and a re-render would, under the same recipe.
    let profile = &dam_media::profiles::THUMB_256;
    sqlx::query("DELETE FROM derivatives WHERE asset_id = $1 AND op_hash = $2")
        .bind(visible)
        .bind(profile.op_hash())
        .execute(&f.acme)
        .await
        .expect("the old thumbnail evicted");
    let rendition: Uuid = sqlx::query_scalar(
        "INSERT INTO derivatives (id, asset_id, role, profile, op_hash, object_key, mime, bytes) \
         VALUES (gen_random_uuid(), $1, $2, $3, $4, 'thumb/rerendered.jpg', 'image/jpeg', 5) RETURNING id",
    )
    .bind(visible)
    .bind(profile.role)
    .bind(profile.name)
    .bind(profile.op_hash())
    .fetch_one(&f.acme)
    .await
    .expect("a re-rendered thumbnail");
    let rerendered = thumbnail(f, visible).await;
    assert_ne!(
        rerendered, next_hour,
        "a new rendition must be a new URL, or a browser keeps drawing the old one"
    );
    assert!(
        rerendered.ends_with(&format!("?v={}", rendition.simple())),
        "the URL names the rendition it is for: {rerendered}"
    );
}

/// The rail and the grid must be the same answer, for every query syntax.
///
/// Two bugs lived here, both invisible to a facet suite that only ever asked empty queries.
///
/// The first was three-valued logic: each text field's clause is a `bool_or`, which is `NULL` over an unset
/// field, so `NOT (false OR NULL)` dropped every row and the rail went empty on any negated query.
///
/// The second was deeper and is why this test is here rather than in the SQL suite. The grid comes from the
/// search index; the rail was rendering the same query string to SQL a second time. `"hyphen split"` matches
/// `hyphen-split.jpg` in the index because it tokenises on the hyphen, and cannot match
/// `ILIKE '%hyphen split%'`. No amount of care in the SQL closes that — the two are different engines — so
/// the rail now counts the ids the index chose.
///
/// Asserted as equality between the two endpoints rather than against fixed numbers: the property is that
/// they agree, and a test pinning counts would keep passing if both drifted together.
async fn the_rail_counts_what_the_grid_shows_for_every_syntax(f: &Fixture) {
    // A hyphen in the name is the whole point of the phrase case: it is what the index splits and a substring
    // match cannot. `bare` carries no metadata at all, which is the unset-field case the negation bug needed.
    let _split = asset(f, "hyphen-split", true).await;
    let _other = asset(f, "plainname", true).await;
    let _bare = asset(f, "rail-bare", true).await;

    let defs = dam_db::fields::load(&mut *f.acme.acquire().await.expect("conn"))
        .await
        .expect("defs");
    let schema = dam_search::IndexSchema::new(defs);
    let slug = dam_core::TenantSlug::new("acme").expect("slug");
    dam_search::reindex::tenant(&f.acme, &f.indexes, &slug, &schema, 500)
        .await
        .expect("reindex");

    for query in [
        "hyphen",            // a plain term: the case that always worked
        "-hyphen",           // negation: the NULL bug
        "\"hyphen split\"",  // a phrase over a hyphen: the tokenisation bug
        "plainname -hyphen", // both at once
    ] {
        let encoded = encode(query);
        let (status, results) = call(f, "GET", &format!("/search?q={encoded}"), &f.key, None).await;
        assert_eq!(status, StatusCode::OK, "{query}: {results}");
        let total = results["total"].as_i64().expect("total");

        let (status, rail) = call(
            f,
            "GET",
            &format!("/search/facets?q={encoded}"),
            &f.key,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{query}: {rail}");

        // `status` is a built-in facet every library has, and every asset here is active — so its buckets
        // must sum to exactly the number of results the grid is showing.
        let counted: i64 = rail
            .as_array()
            .expect("array")
            .iter()
            .find(|facet| facet["key"] == json!("status"))
            .unwrap_or_else(|| panic!("{query}: no status facet in {rail}"))["buckets"]
            .as_array()
            .expect("buckets")
            .iter()
            .filter_map(|bucket| bucket["count"].as_i64())
            .sum();

        assert_eq!(
            counted, total,
            "the rail and the grid disagree for {query:?}: grid {total}, rail {counted} \u{2014} {rail}"
        );
    }
}

/// The same asset must draw the same picture in the grid, in search, and in the private lists.
///
/// The third occurrence of one bug. `/assets` filled `thumbnail_url`, `/search` did not, and that was fixed;
/// `/favourites` and `/watches` still did not, because `EngagementState` was the one state built without a
/// keyring — so an asset had a thumbnail until you starred it, and then rendered "Preview processing" for ever
/// on a page whose whole purpose is the ones you cared about most.
///
/// Asserted as *equality with the grid* rather than as "is present", because presence is what the two earlier
/// versions of this bug already satisfied on the paths that worked. The failure was always disagreement
/// between endpoints about the same asset, so that is what this pins.
async fn the_private_lists_carry_the_same_thumbnail_the_grid_does(f: &Fixture, visible: Uuid) {
    let (_, panel) = call(f, "GET", &format!("/assets/{visible}"), &f.key, None).await;
    let from_panel = panel["thumbnail_url"]
        .as_str()
        .unwrap_or_else(|| panic!("the browse path must fill it first: {panel}"))
        .to_owned();

    // Already favourited and watched by the toggle case above, so both lists contain it.
    for path in ["/favourites", "/watches"] {
        let (_, body) = call(f, "GET", path, &f.key, None).await;
        let found = body["items"]
            .as_array()
            .expect("items")
            .iter()
            .find(|item| item["id"] == json!(visible.to_string()))
            .unwrap_or_else(|| panic!("{path} is missing the asset: {body}"))
            .clone();
        assert_eq!(
            found["thumbnail_url"].as_str(),
            Some(from_panel.as_str()),
            "{path} must carry the same thumbnail URL the grid does: {found}"
        );
    }
}

async fn a_private_list_is_ordered_by_when_the_caller_added_each_one(f: &Fixture) {
    // The reason this endpoint exists rather than `/search?q=is:favourite`: search orders by upload recency, and
    // a private list is legible in the order the person built it. Favourited *oldest asset first*, so the two
    // orders disagree and only one of them can be right.
    let older = asset(f, "list-order-older", true).await;
    let newer = asset(f, "list-order-newer", true).await;

    // Grace, so the fixtures the other cases left behind do not crowd the assertion.
    call(
        f,
        "PUT",
        &format!("/assets/{newer}/favourite"),
        &f.other_key,
        None,
    )
    .await;
    call(
        f,
        "PUT",
        &format!("/assets/{older}/favourite"),
        &f.other_key,
        None,
    )
    .await;

    let (status, body) = call(f, "GET", "/favourites", &f.other_key, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ids: Vec<String> = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["id"].as_str().expect("id").to_owned())
        .collect();
    assert_eq!(
        ids,
        vec![older.to_string(), newer.to_string()],
        "the list is not in the order they were added: {body}"
    );

    // And search really does disagree, which is what makes the ordering a decision rather than a coincidence.
    let (_, searched) = call(
        f,
        "GET",
        &format!("/search?q={}", encode("is:favourite")),
        &f.other_key,
        None,
    )
    .await;
    let search_ids: Vec<String> = searched["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["id"].as_str().expect("id").to_owned())
        .collect();
    assert_ne!(
        search_ids, ids,
        "search happens to agree, so this case proves nothing: {searched}"
    );
}

async fn a_ranked_search_result_carries_engagement_too(f: &Fixture, visible: Uuid) {
    // The ranked path is a *different* code path from the relational one — it walks its window one row at a time,
    // because the ranking is the order — so folding engagement into one of them proves nothing about the other.
    // Reaching it needs a populated index, which is why this case builds one.
    let defs = dam_db::fields::load(&mut *f.acme.acquire().await.expect("conn"))
        .await
        .expect("defs");
    let schema = dam_search::IndexSchema::new(defs);
    let slug = dam_core::TenantSlug::new("acme").expect("slug");
    dam_search::reindex::tenant(&f.acme, &f.indexes, &slug, &schema, 500)
        .await
        .expect("reindex");

    // A plain filename search: no relational clause, so it goes to the index and claims its ranking.
    let (status, body) = call(f, "GET", "/search?q=visible", &f.key, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ranked"], json!(true), "{body}");

    let found = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["id"] == json!(visible.to_string()))
        .unwrap_or_else(|| panic!("the indexed asset is missing: {body}"))
        .clone();
    assert_eq!(
        found["is_favourite"],
        json!(true),
        "a ranked result's star is empty: {found}"
    );
    assert_eq!(found["average_stars"], json!(2.0), "{found}");

    // The same argument, for the picture rather than the star. `/assets` filled `thumbnail_url` and `/search`
    // did not, so a grid lost every thumbnail the moment somebody typed a query — the star bug this case was
    // written for, one field over, and it survived here because the fixture had no signer to mint one with.
    let profile = &dam_media::profiles::THUMB_256;
    sqlx::query(
        "INSERT INTO derivatives (id, asset_id, role, profile, op_hash, object_key, mime, bytes) \
         VALUES (gen_random_uuid(), $1, $2, $3, $4, 'thumb/ranked.jpg', 'image/jpeg', 5)",
    )
    .bind(visible)
    .bind(profile.role)
    .bind(profile.name)
    .bind(profile.op_hash())
    .execute(&f.acme)
    .await
    .expect("a rendered thumbnail");

    let (_, panel) = call(f, "GET", &format!("/assets/{visible}"), &f.key, None).await;
    let from_panel = panel["thumbnail_url"]
        .as_str()
        .unwrap_or_else(|| panic!("the browse path must fill it first: {panel}"))
        .to_owned();

    let (_, body) = call(f, "GET", "/search?q=visible", &f.key, None).await;
    let ranked = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["id"] == json!(visible.to_string()))
        .unwrap_or_else(|| panic!("the indexed asset is missing: {body}"))
        .clone();
    assert_eq!(
        ranked["thumbnail_url"].as_str(),
        Some(from_panel.as_str()),
        "a ranked result must carry the same thumbnail URL the panel does: {ranked}"
    );
}

async fn engagement_reaches_the_grid_and_the_panel_in_one_request(f: &Fixture, visible: Uuid) {
    // The grid carries only what a cell draws — the filled star and the library's average — because every field
    // on a summary is multiplied by the page size.
    let (status, body) = call(f, "GET", "/assets?limit=50", &f.key, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let row = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["id"] == json!(visible.to_string()))
        .expect("the favourited asset")
        .clone();
    assert_eq!(row["is_favourite"], json!(true), "{row}");
    assert_eq!(row["average_stars"], json!(2.0), "{row}");
    // And not the rest: a grid cell draws neither the counts nor the watch state, so they would be weight.
    for absent in ["rating_count", "favourite_count", "my_stars", "is_watched"] {
        assert!(
            row.get(absent).is_none(),
            "{absent} is on the summary: {row}"
        );
    }

    // A search result draws its star exactly as a browse result does. Without the same read on that path, a
    // favourited asset appears unfavourited the moment somebody searches for it and the star flips back when
    // they clear the query — which reads as data loss rather than as a missing join.
    let (_, searched) = call(
        f,
        "GET",
        &format!("/search?q={}", encode("stars:2")),
        &f.key,
        None,
    )
    .await;
    let found = searched["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["id"] == json!(visible.to_string()))
        .expect("the rated asset")
        .clone();
    assert_eq!(
        found["is_favourite"],
        json!(true),
        "the star flipped between browse and search: {found}"
    );
    assert_eq!(found["average_stars"], json!(2.0), "{found}");

    // The panel gets the whole picture, in the same request as the asset.
    let (status, detail) = call(f, "GET", &format!("/assets/{visible}"), &f.key, None).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let engagement = detail["engagement"].clone();
    assert_eq!(engagement["is_favourite"], json!(true), "{engagement}");
    assert_eq!(engagement["is_watched"], json!(true), "{engagement}");
    assert_eq!(engagement["rating_count"], json!(1), "{engagement}");
    assert_eq!(engagement["average_stars"], json!(2.0), "{engagement}");
    // Ada cleared her own rating earlier, so the average is Grace's and her own star is absent — the two are
    // different facts and the panel needs both.
    assert_eq!(engagement["my_stars"], Value::Null, "{engagement}");
}

async fn favourites_first_puts_them_first_and_leaves_the_rest_alone(f: &Fixture) {
    // Three more assets, none favourited, created after the favourited one — so newest-first would put the
    // favourite last and any accidental no-op would be visible.
    let mut newer = Vec::new();
    for n in 0..3 {
        newer.push(asset(f, &format!("newer-{n}"), true).await);
    }

    let (status, body) = call(f, "GET", "/assets?order=favourites&limit=50", &f.key, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ids: Vec<String> = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["id"].as_str().expect("id").to_owned())
        .collect();
    let favourites: Vec<usize> = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .enumerate()
        .filter(|(_, item)| item["is_favourite"] == json!(true))
        .map(|(at, _)| at)
        .collect();
    assert!(!favourites.is_empty(), "nothing was favourited: {body}");
    assert_eq!(
        favourites,
        (0..favourites.len()).collect::<Vec<_>>(),
        "the favourites are not the leading rows: {ids:?}"
    );

    // Within the non-favourites, the default order still holds: "favourites first" changes which assets are at
    // the top and nothing else. A sort that also scrambled the rest would be two changes wearing one label.
    let (_, newest) = call(f, "GET", "/assets?order=newest&limit=50", &f.key, None).await;
    let newest_ids: Vec<String> = newest["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["id"].as_str().expect("id").to_owned())
        .collect();
    let tail: Vec<&String> = ids[favourites.len()..].iter().collect();
    let expected: Vec<&String> = newest_ids
        .iter()
        .filter(|id| !ids[..favourites.len()].contains(id))
        .collect();
    assert_eq!(tail, expected, "the tail is not in newest order");

    // And it is *this caller's* favourites. Grace favourited nothing, so her favourites-first page is simply
    // her newest page — an order keyed to the wrong person would reorder it.
    let (_, grace_favourites) = call(
        f,
        "GET",
        "/assets?order=favourites&limit=50",
        &f.other_key,
        None,
    )
    .await;
    let (_, grace_newest) = call(
        f,
        "GET",
        "/assets?order=newest&limit=50",
        &f.other_key,
        None,
    )
    .await;
    assert_eq!(
        grace_favourites["items"], grace_newest["items"],
        "favourites-first used somebody else's favourites"
    );
    assert!(!newer.is_empty());
}

async fn search_answers_the_engagement_selectors_through_sql(f: &Fixture, visible: Uuid) {
    // `is:` is per-caller and `stars:` is an aggregate, so neither can be an index field. Both therefore route
    // through SQL — and the thing that matters is that `/search` *answers* them. Refusing with 501 is what
    // happened to `in:` before it was routed, and the failure looked like a missing feature rather than a
    // missing branch.
    for q in ["is:favourite", "is:watched", "stars:>=1", "stars:-"] {
        let (status, body) =
            call(f, "GET", &format!("/search?q={}", encode(q)), &f.key, None).await;
        assert_eq!(status, StatusCode::OK, "{q}: {body}");
        assert_eq!(
            body["ranked"],
            json!(false),
            "{q} went through SQL, so it is honest about not being ranked: {body}"
        );
    }

    // And the answers are the caller's own. Ada favourited `visible` earlier; Grace favourited nothing.
    let (_, mine) = call(f, "GET", "/search?q=is:favourite", &f.key, None).await;
    let ids: Vec<&str> = mine["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["id"].as_str().expect("id"))
        .collect();
    assert!(ids.contains(&visible.to_string().as_str()), "{mine}");

    let (_, theirs) = call(f, "GET", "/search?q=is:favourite", &f.other_key, None).await;
    assert_eq!(
        theirs["items"].as_array().map(Vec::len),
        Some(0),
        "one person's favourites are not another's: {theirs}"
    );

    // A rating filter is *not* per-caller: Ada cleared her rating but Grace's 2 stars stand, so both see it.
    for (who, key) in [("ada", &f.key), ("grace", &f.other_key)] {
        let (_, body) = call(f, "GET", "/search?q=stars:2", key, None).await;
        assert_eq!(
            body["items"].as_array().map(Vec::len),
            Some(1),
            "{who} should see the asset the library rated: {body}"
        );
    }

    // An out-of-range rating is a 400 naming the problem, not an empty result set: `stars:>=9` is a mistake, and
    // an empty page would look like an answer.
    let (status, body) = call(
        f,
        "GET",
        &format!("/search?q={}", encode("stars:>=9")),
        &f.key,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = call(f, "GET", "/search?q=is:starred", &f.key, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

async fn a_rating_comes_back_with_the_average_it_produced(f: &Fixture, visible: Uuid) {
    let (status, body) = call(
        f,
        "PUT",
        &format!("/assets/{visible}/rating"),
        &f.key,
        Some(json!({ "stars": 4 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Not 204: the widget has to redraw the average, and it moved because of this request — so the number on
    // screen comes from the write rather than from a read that raced it.
    assert_eq!(body["my_stars"], json!(4), "{body}");
    assert_eq!(body["average_stars"], json!(4.0), "{body}");
    assert_eq!(body["rating_count"], json!(1), "{body}");
    assert_eq!(body["asset_id"], json!(visible.to_string()), "{body}");
}

async fn my_stars_is_per_caller_over_http_too(f: &Fixture, visible: Uuid) {
    let (status, body) = call(
        f,
        "PUT",
        &format!("/assets/{visible}/rating"),
        &f.other_key,
        Some(json!({ "stars": 2 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["my_stars"], json!(2), "grace's own: {body}");
    assert_eq!(body["average_stars"], json!(3.0), "{body}");

    // Ada's four is untouched, and she sees the moved average. A single global "stars" field would have made
    // one of these two wrong.
    let (_, body) = call(
        f,
        "PUT",
        &format!("/assets/{visible}/rating"),
        &f.key,
        Some(json!({ "stars": 4 })),
    )
    .await;
    assert_eq!(body["my_stars"], json!(4), "{body}");
    assert_eq!(body["rating_count"], json!(2), "still two people: {body}");
}

async fn stars_outside_one_to_five_are_422(f: &Fixture, visible: Uuid) {
    for bad in [0, 6, -1] {
        let (status, body) = call(
            f,
            "PUT",
            &format!("/assets/{visible}/rating"),
            &f.key,
            Some(json!({ "stars": bad })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
        // The reason says the range, because the person who clicked cannot see the enum.
        assert!(
            body["reason"]
                .as_str()
                .is_some_and(|r| r.contains("1 to 5")),
            "{body}"
        );
    }
    // Zero especially: it is the value a naive client sends to mean "clear", and accepting it would put a
    // zero-star opinion into every average.
    let (_, body) = call(
        f,
        "PUT",
        &format!("/assets/{visible}/rating"),
        &f.key,
        Some(json!({ "stars": 4 })),
    )
    .await;
    assert_eq!(
        body["my_stars"],
        json!(4),
        "unchanged by the refusals: {body}"
    );
}

async fn clearing_is_delete_and_is_idempotent(f: &Fixture, visible: Uuid) {
    let (status, body) = call(
        f,
        "DELETE",
        &format!("/assets/{visible}/rating"),
        &f.key,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["my_stars"], Value::Null, "{body}");
    // Grace's two is the only rating left, so the average is 2 — not 1, which is what treating a cleared rating
    // as a zero would give.
    assert_eq!(body["average_stars"], json!(2.0), "{body}");
    assert_eq!(body["rating_count"], json!(1), "{body}");

    // Twice is fine: the star widget is a toggle and a double click is not a fault.
    let (status, body) = call(
        f,
        "DELETE",
        &format!("/assets/{visible}/rating"),
        &f.key,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["rating_count"], json!(1), "{body}");
}

async fn favouriting_and_watching_are_idempotent_toggles(f: &Fixture, visible: Uuid) {
    for (what, flag) in [("favourite", "is_favourite"), ("watch", "is_watched")] {
        let path = format!("/assets/{visible}/{what}");
        let (status, body) = call(f, "PUT", &path, &f.key, None).await;
        assert_eq!(status, StatusCode::OK, "{what}: {body}");
        assert_eq!(body[flag], json!(true), "{what}: {body}");

        let (status, body) = call(f, "PUT", &path, &f.key, None).await;
        assert_eq!(status, StatusCode::OK, "{what} twice: {body}");
        assert_eq!(body[flag], json!(true), "{what}: {body}");

        let (status, body) = call(f, "DELETE", &path, &f.key, None).await;
        assert_eq!(status, StatusCode::OK, "{what}: {body}");
        assert_eq!(body[flag], json!(false), "{what}: {body}");
    }

    // A favourite has a public count and a watch does not — the two are not the same feature with a different
    // label. See DECISIONS.md on why nobody is told how many colleagues are watching a file.
    call(
        f,
        "PUT",
        &format!("/assets/{visible}/favourite"),
        &f.key,
        None,
    )
    .await;
    let (_, body) = call(f, "PUT", &format!("/assets/{visible}/watch"), &f.key, None).await;
    assert_eq!(body["favourite_count"], json!(1), "{body}");
    assert!(
        body.get("watch_count").is_none(),
        "there is no watch count: {body}"
    );
}

async fn a_key_with_no_person_behind_it_is_forbidden(f: &Fixture, visible: Uuid) {
    // Every route, not just the writes: a service credential has no favourites list to read either, and
    // returning an empty one would imply it could have a non-empty one.
    let attempts = [
        (
            "PUT",
            format!("/assets/{visible}/rating"),
            Some(json!({ "stars": 3 })),
        ),
        ("DELETE", format!("/assets/{visible}/rating"), None),
        ("PUT", format!("/assets/{visible}/favourite"), None),
        ("DELETE", format!("/assets/{visible}/favourite"), None),
        ("PUT", format!("/assets/{visible}/watch"), None),
        ("DELETE", format!("/assets/{visible}/watch"), None),
        ("GET", "/favourites".to_owned(), None),
        ("GET", "/watches".to_owned(), None),
    ];
    for (method, path, body) in attempts {
        let (status, response) = call(f, method, &path, &f.machine_key, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {response}");
    }

    // And nothing was recorded against a null identity, which is the row that would have been unownable.
    let orphans: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM asset_ratings WHERE identity_id IS NULL) \
              + (SELECT count(*) FROM asset_favourites WHERE identity_id IS NULL) \
              + (SELECT count(*) FROM asset_watches WHERE identity_id IS NULL)",
    )
    .fetch_one(&f.acme)
    .await
    .expect("count");
    assert_eq!(orphans, 0);
}

async fn a_hidden_asset_is_404_exactly_like_an_absent_one(f: &Fixture, hidden: Uuid) {
    // The admin key *can* see `hidden`, so this uses the scoped caller — for whom it is out of reach.
    let absent = Uuid::new_v4();
    for (label, id) in [("hidden", hidden), ("absent", absent)] {
        let (status, body) = call(
            f,
            "PUT",
            &format!("/assets/{id}/rating"),
            &f.scoped_key,
            Some(json!({ "stars": 5 })),
        )
        .await;
        // One status for both. Two would let a prober tell "exists but not yours" from "does not exist" by the
        // shape of the refusal, which is the whole disclosure the db layer collapses.
        assert_eq!(status, StatusCode::NOT_FOUND, "{label}: {body}");
    }
}

async fn the_private_lists_are_the_callers_own(f: &Fixture, visible: Uuid) {
    let (status, body) = call(f, "GET", "/favourites", &f.key, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], json!(1), "{body}");
    // Whole assets, not ids: there is no endpoint that fetches assets by id set, so ids would have meant one
    // request per row. And in the order the caller added them, which no other endpoint can produce.
    assert_eq!(body["items"].as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(body["items"][0]["id"], json!(visible.to_string()), "{body}");
    // Engagement is folded in, so the page renders with the same component the grid uses.
    assert_eq!(body["items"][0]["is_favourite"], json!(true), "{body}");

    // Grace favourited nothing, so her list is empty even though Ada's is not.
    let (status, body) = call(f, "GET", "/favourites", &f.other_key, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], json!(0), "{body}");
    assert_eq!(body["items"], json!([]), "{body}");

    // Watches are a different list, and made *observably* different: a second asset is watched but not
    // favourited, so the two lists cannot be confused for one another. With both holding the same single id, the
    // watch route could have been wired to the favourites table and this passed — mutation testing said so.
    let watched_only = asset(f, "watched-only", true).await;
    let (status, body) = call(
        f,
        "PUT",
        &format!("/assets/{watched_only}/watch"),
        &f.key,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (_, body) = call(f, "GET", "/watches", &f.key, None).await;
    let watches: Vec<Value> = body["items"]
        .as_array()
        .expect("array")
        .iter()
        .map(|item| item["id"].clone())
        .collect();
    assert!(
        watches.contains(&json!(watched_only.to_string())),
        "the watch list is missing the watched asset: {body}"
    );
    assert_eq!(body["total"], json!(2), "{body}");

    let (_, body) = call(f, "GET", "/favourites", &f.key, None).await;
    let favourites: Vec<Value> = body["items"]
        .as_array()
        .expect("array")
        .iter()
        .map(|item| item["id"].clone())
        .collect();
    assert!(
        !favourites.contains(&json!(watched_only.to_string())),
        "watching something added it to the favourites list: {body}"
    );
    assert_eq!(body["total"], json!(1), "{body}");
}

async fn a_scoped_caller_sees_only_what_they_may(f: &Fixture, visible: Uuid, hidden: Uuid) {
    // `visible` is in the group the scoped role names, so rating it is allowed — Read is enough, and requiring
    // Manage would mean only administrators could ever favourite anything.
    let (status, body) = call(
        f,
        "PUT",
        &format!("/assets/{visible}/favourite"),
        &f.scoped_key,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["is_favourite"], json!(true), "{body}");
    // The count is the asset's and includes Ada's, because it is a fact about an asset this caller can see.
    assert_eq!(body["favourite_count"], json!(2), "{body}");
    // But no rating of their own, and no hint of who else favourited it.
    assert_eq!(body["my_stars"], Value::Null, "{body}");
    assert!(
        body.get("favourited_by").is_none() && body.get("rated_by").is_none(),
        "identities are never returned: {body}"
    );

    let (_, body) = call(f, "GET", "/favourites", &f.scoped_key, None).await;
    let ids: Vec<Value> = body["items"]
        .as_array()
        .expect("array")
        .iter()
        .map(|item| item["id"].clone())
        .collect();
    assert_eq!(
        ids,
        vec![json!(visible.to_string())],
        "only the reachable one: {body}"
    );
    assert!(!ids.contains(&json!(hidden.to_string())), "{body}");
}
