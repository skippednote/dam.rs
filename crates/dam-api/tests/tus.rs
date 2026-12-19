//! The TUS upload surface (1.6).
//!
//! The protocol half of resumable upload. The engine underneath is already tested against a real S3
//! server; what is under test here is the contract a `tus-js-client` in a browser depends on, plus the
//! two properties that are about security rather than protocol:
//!
//! - an unauthenticated request gets nowhere;
//! - **another tenant's upload id returns 404, not 403** — a 403 would confirm the id exists, which is
//!   exactly the disclosure §7 forbids for assets and which applies just as much to an upload.
//!
//! The store is `FakeS3Store`. That is deliberate rather than lazy: the byte-level behaviour is covered
//! against SeaweedFS in `dam-store`, and repeating it here would test the same thing twice while making
//! the protocol suite slow enough that people stop running it.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use dam_api::tus;
use dam_db::{auth, migrate, testing::PostgresHarness};
use dam_store::FakeS3Store;
use sqlx::PgPool;
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

const TUS_VERSION: &str = "1.0.0";

/// One container per *group* of cases, not per case.
///
/// Nineteen containers for one suite exceeded what the Docker host takes: the run went from 12 s to
/// 231 s and then failed on connection timeouts. Two tidier-looking fixes do not work here. A single
/// shared `PgPool` hangs, because each `#[tokio::test]` builds its own runtime and a pool is bound to
/// the one that created it. Parking the harness in a `static` avoids that and abandons the container
/// instead of stopping it on drop, which its own contract rules out.
///
/// So the cases below are plain `async fn`s over a borrowed fixture, and three `#[tokio::test]`
/// drivers each build one. Every assertion carries its own message, so a failure still names the
/// property that broke; the cost is that a panic skips the later cases in its group.
struct Fixture {
    _pg: PostgresHarness,
    app: axum::Router,
    global: PgPool,
    /// The first tenant's own schema, for asserting on rows the API wrote.
    tenant: PgPool,
    key: String,
    other_key: String,
    /// A key on the *same* tenant and identity as `key`, scoped to reading only.
    read_only_key: String,
}

/// Two tenants, each with a key — the second exists so cross-tenant probing can be tested at all.
async fn fixture() -> Fixture {
    let pg = PostgresHarness::start().await.expect("start postgres");
    let url = pg.url();
    migrate::global(&url).await.expect("global");
    migrate::tenant(&url, "t_acme").await.expect("acme");
    migrate::tenant(&url, "t_globex").await.expect("globex");
    let global = pg.pool().clone();

    let key = provision(&global, "acme", "Acme", "a@example.com").await;
    let other_key = provision(&global, "globex", "Globex", "b@example.com").await;
    let read_only_key = scoped_key(&global, "acme", "scoped", &["asset:read"]).await;

    let store: Arc<dyn dam_store::ResumableStore> = Arc::new(FakeS3Store::with_test_clock().0);
    let app = tus::router(tus::AppState::new(global.clone(), store));

    let tenant = pg
        .pool_for_schema("t_acme")
        .await
        .expect("the first tenant's schema");

    Fixture {
        _pg: pg,
        app,
        global,
        tenant,
        key,
        other_key,
        read_only_key,
    }
}

async fn provision(global: &PgPool, slug: &str, name: &str, email: &str) -> String {
    let tenant_id: Uuid = sqlx::query_scalar(
        "INSERT INTO dam_global.tenants \
         (id, slug, schema_name, display_name, storage_prefix, status) \
         VALUES (gen_random_uuid(), $1, 't_' || $1, $2, $1 || '/', 'active') RETURNING id",
    )
    .bind(slug)
    .bind(name)
    .fetch_one(global)
    .await
    .expect("tenant");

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
         VALUES ($1, $2, '{}', true)",
    )
    .bind(tenant_id)
    .bind(identity)
    .execute(global)
    .await
    .expect("membership");

    let api_key = auth::ApiKey::generate();
    sqlx::query(
        "INSERT INTO dam_global.api_keys (id, tenant_id, identity_id, name, key_prefix, key_hash) \
         VALUES (gen_random_uuid(), $1, $2, 'test', $3, $4)",
    )
    .bind(tenant_id)
    .bind(identity)
    .bind(api_key.prefix())
    .bind(api_key.hash())
    .execute(global)
    .await
    .expect("key");
    api_key.into_plaintext()
}

/// Issues an extra key on an existing tenant, restricted to `scopes`.
///
/// Deliberately on the same identity as the unrestricted key: that is what makes the scope test about
/// the *scope* rather than about the identity's roles. An empty `scopes` means unscoped.
async fn scoped_key(global: &PgPool, slug: &str, name: &str, scopes: &[&str]) -> String {
    let (tenant_id, identity_id): (Uuid, Uuid) = sqlx::query_as(
        "SELECT t.id, m.identity_id FROM dam_global.tenants t \
         JOIN dam_global.tenant_members m ON m.tenant_id = t.id WHERE t.slug = $1",
    )
    .bind(slug)
    .fetch_one(global)
    .await
    .expect("tenant and member");

    let api_key = auth::ApiKey::generate();
    sqlx::query(
        "INSERT INTO dam_global.api_keys \
         (id, tenant_id, identity_id, name, key_prefix, key_hash, scopes) \
         VALUES (gen_random_uuid(), $1, $2, $3, $4, $5, $6)",
    )
    .bind(tenant_id)
    .bind(identity_id)
    .bind(name)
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
    .expect("scoped key");
    api_key.into_plaintext()
}

/// Sends a request, cloning the router so each call is independent.
async fn send(app: &axum::Router, request: Request<Body>) -> axum::http::Response<Body> {
    app.clone().oneshot(request).await.expect("router")
}

fn header_of(response: &axum::http::Response<Body>, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

/// Creates an upload, returning its id.
async fn create(app: &axum::Router, key: &str, length: u64) -> String {
    let response = send(
        app,
        Request::post("/uploads")
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .header("Tus-Resumable", TUS_VERSION)
            .header("Upload-Length", length.to_string())
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "create must succeed"
    );
    let location = header_of(&response, "location").expect("a Location header");
    location
        .rsplit('/')
        .next()
        .expect("an id in the Location")
        .to_owned()
}

// ─── protocol basics ────────────────────────────────────────────────────────

async fn options_advertises_the_version_and_extensions(f: &Fixture) {
    // How tus-js-client decides what it may do. An absent Tus-Extension means the client falls back to a
    // non-resumable upload, silently losing the whole point at G21 file sizes.
    let response = send(
        &f.app,
        Request::builder()
            .method("OPTIONS")
            .uri("/uploads")
            .body(Body::empty())
            .expect("request"),
    )
    .await;

    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        header_of(&response, "tus-version").as_deref(),
        Some(TUS_VERSION)
    );
    let extensions = header_of(&response, "tus-extension").expect("Tus-Extension");
    for expected in ["creation", "termination"] {
        assert!(
            extensions.contains(expected),
            "missing {expected} in {extensions}"
        );
    }
    assert!(
        header_of(&response, "tus-max-size").is_some(),
        "a client needs the cap before it starts a 200 GB upload, not after"
    );
}

async fn every_response_carries_the_protocol_version(f: &Fixture) {
    let id = create(&f.app, &f.key, 128).await;
    let response = send(
        &f.app,
        Request::head(format!("/uploads/{id}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(
        header_of(&response, "tus-resumable").as_deref(),
        Some(TUS_VERSION)
    );
}

async fn a_request_without_the_version_header_is_refused_with_412(f: &Fixture) {
    // The protocol requires it, and refusing is what stops a client written against a future version
    // from silently getting 1.0.0 semantics.
    let response = send(
        &f.app,
        Request::post("/uploads")
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Upload-Length", "10")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
}

async fn a_head_reports_the_offset_and_forbids_caching(f: &Fixture) {
    // A cached HEAD is a corrupt upload: the client reads a stale offset and resumes from the wrong
    // place, so the bytes interleave. `Cache-Control: no-store` is part of the protocol for this reason.
    let id = create(&f.app, &f.key, 64).await;
    let response = send(
        &f.app,
        Request::head(format!("/uploads/{id}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .body(Body::empty())
            .expect("request"),
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header_of(&response, "upload-offset").as_deref(), Some("0"));
    assert_eq!(header_of(&response, "upload-length").as_deref(), Some("64"));
    let cache = header_of(&response, "cache-control").expect("Cache-Control");
    assert!(cache.contains("no-store"), "got {cache}");
}

async fn a_patch_advances_the_offset_and_a_second_one_resumes_from_it(f: &Fixture) {
    let id = create(&f.app, &f.key, 10).await;

    let first = send(
        &f.app,
        Request::patch(format!("/uploads/{id}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .header(header::CONTENT_TYPE, "application/offset+octet-stream")
            .header("Upload-Offset", "0")
            .body(Body::from("hello"))
            .expect("request"),
    )
    .await;
    assert_eq!(first.status(), StatusCode::NO_CONTENT);
    assert_eq!(header_of(&first, "upload-offset").as_deref(), Some("5"));

    let second = send(
        &f.app,
        Request::patch(format!("/uploads/{id}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .header(header::CONTENT_TYPE, "application/offset+octet-stream")
            .header("Upload-Offset", "5")
            .body(Body::from("world"))
            .expect("request"),
    )
    .await;
    assert_eq!(second.status(), StatusCode::NO_CONTENT);
    assert_eq!(header_of(&second, "upload-offset").as_deref(), Some("10"));
}

async fn a_patch_at_the_wrong_offset_is_409_and_reports_the_real_one(f: &Fixture) {
    // How a client that lost its connection mid-chunk recovers. Without the authoritative offset in the
    // response it has to HEAD again, and a client that guesses instead duplicates bytes.
    let id = create(&f.app, &f.key, 10).await;
    let response = send(
        &f.app,
        Request::patch(format!("/uploads/{id}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .header(header::CONTENT_TYPE, "application/offset+octet-stream")
            .header("Upload-Offset", "7")
            .body(Body::from("nope"))
            .expect("request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(header_of(&response, "upload-offset").as_deref(), Some("0"));
}

async fn a_patch_with_the_wrong_content_type_is_415(f: &Fixture) {
    // The protocol mandates application/offset+octet-stream. Accepting anything else means a proxy that
    // rewrites the type can corrupt an upload without either end noticing.
    let id = create(&f.app, &f.key, 10).await;
    let response = send(
        &f.app,
        Request::patch(format!("/uploads/{id}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header("Upload-Offset", "0")
            .body(Body::from("hello"))
            .expect("request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

async fn an_upload_larger_than_the_cap_is_refused_before_any_bytes_arrive(f: &Fixture) {
    let response = send(
        &f.app,
        Request::post("/uploads")
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .header("Upload-Length", u64::MAX.to_string())
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

async fn terminating_an_upload_removes_it(f: &Fixture) {
    let id = create(&f.app, &f.key, 10).await;

    let deleted = send(
        &f.app,
        Request::delete(format!("/uploads/{id}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);

    let after = send(
        &f.app,
        Request::head(format!("/uploads/{id}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(
        after.status(),
        StatusCode::NOT_FOUND,
        "a terminated upload must not be resumable"
    );
}

// ─── authentication and tenancy ─────────────────────────────────────────────

async fn an_unauthenticated_request_is_refused(f: &Fixture) {
    for request in [
        Request::post("/uploads")
            .header("Tus-Resumable", TUS_VERSION)
            .header("Upload-Length", "10")
            .body(Body::empty())
            .expect("request"),
        Request::head("/uploads/anything")
            .header("Tus-Resumable", TUS_VERSION)
            .body(Body::empty())
            .expect("request"),
    ] {
        let response = send(&f.app, request).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
}

async fn a_revoked_key_stops_working_immediately(f: &Fixture) {
    let id = create(&f.app, &f.key, 10).await;

    // Its own key, revoked by name. Revocation goes through the same query authentication uses, so this
    // also proves the middleware is not caching the credential for the life of the process.
    let doomed = scoped_key(&f.global, "acme", "to-be-revoked", &[]).await;
    let before = send(
        &f.app,
        Request::head(format!("/uploads/{id}"))
            .header(header::AUTHORIZATION, format!("Bearer {doomed}"))
            .header("Tus-Resumable", TUS_VERSION)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(
        before.status(),
        StatusCode::OK,
        "the key must work before it is revoked, or the test proves nothing"
    );

    sqlx::query("UPDATE dam_global.api_keys SET revoked_at = now() WHERE name = 'to-be-revoked'")
        .execute(&f.global)
        .await
        .expect("revoke");

    let response = send(
        &f.app,
        Request::head(format!("/uploads/{id}"))
            .header(header::AUTHORIZATION, format!("Bearer {doomed}"))
            .header("Tus-Resumable", TUS_VERSION)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

async fn another_tenants_upload_is_404_and_not_403(f: &Fixture) {
    // The disclosure that matters. A 403 confirms the id exists, which lets one customer enumerate
    // another's uploads by trying ids — and an upload id is guessable if anyone ever makes it sequential.
    // §7 forbids exactly this for assets, and an upload deserves the same answer.
    let id = create(&f.app, &f.key, 10).await;

    for method in ["HEAD", "DELETE"] {
        let response = send(
            &f.app,
            Request::builder()
                .method(method)
                .uri(format!("/uploads/{id}"))
                .header(header::AUTHORIZATION, format!("Bearer {}", f.other_key))
                .header("Tus-Resumable", TUS_VERSION)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "{method} on another tenant's upload must be indistinguishable from a missing one"
        );
    }
}

async fn an_unknown_upload_id_is_also_404_so_the_two_cases_match(f: &Fixture) {
    // The other half of the same property: if a missing upload answered differently from a forbidden
    // one, the pair of responses would still disclose which ids exist.
    let response = send(
        &f.app,
        Request::head("/uploads/definitely-not-a-real-id")
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

async fn an_upload_id_that_could_escape_its_key_prefix_is_refused(f: &Fixture) {
    // The id reaches `Key::staging`, so a traversal attempt must not even reach the database.
    for hostile in ["..%2Fetc%2Fpasswd", "a/b", "has%20space", "%00"] {
        let response = send(
            &f.app,
            Request::head(format!("/uploads/{hostile}"))
                .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
                .header("Tus-Resumable", TUS_VERSION)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert!(
            response.status() == StatusCode::NOT_FOUND
                || response.status() == StatusCode::BAD_REQUEST,
            "{hostile:?} returned {}",
            response.status()
        );
    }
}

async fn a_read_only_key_cannot_start_an_upload(f: &Fixture) {
    // The reason a key has scopes at all: it is safe to paste into a read-only integration. Its owner
    // here is a tenant administrator, so the refusal comes from the scope narrowing the grant and from
    // nothing else — a union instead of an intersection would let anyone widen their own key.
    let response = send(
        &f.app,
        Request::post("/uploads")
            .header(header::AUTHORIZATION, format!("Bearer {}", f.read_only_key))
            .header("Tus-Resumable", TUS_VERSION)
            .header("Upload-Length", "10")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "asset:read must not carry ingest"
    );

    // And the unrestricted key on the same identity still works, which is what proves the refusal was
    // the scope rather than a broken fixture.
    let _ = create(&f.app, &f.key, 10).await;
}

async fn a_replayed_chunk_is_refused_rather_than_appended_twice(f: &Fixture) {
    // The failure this prevents is silent. A client whose 204 was lost retries the *same* chunk at the
    // *previous* offset; appending it would duplicate the bytes and produce an object whose digest
    // matches nothing the client can compute — discovered, if ever, long after the upload "succeeded".
    let id = create(&f.app, &f.key, 10).await;

    let mut statuses = Vec::new();
    for _ in 0..2 {
        let response = send(
            &f.app,
            Request::patch(format!("/uploads/{id}"))
                .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
                .header("Tus-Resumable", TUS_VERSION)
                .header(header::CONTENT_TYPE, "application/offset+octet-stream")
                .header("Upload-Offset", "0")
                .body(Body::from("hello"))
                .expect("request"),
        )
        .await;
        statuses.push((response.status(), header_of(&response, "upload-offset")));
    }

    assert_eq!(statuses[0].0, StatusCode::NO_CONTENT);
    assert_eq!(statuses[0].1.as_deref(), Some("5"));
    assert_eq!(statuses[1].0, StatusCode::CONFLICT);
    assert_eq!(
        statuses[1].1.as_deref(),
        Some("5"),
        "the 409 must carry the real offset so the retry does not need a HEAD"
    );

    // And the offset really is 5, not 10 — the second chunk was not applied anywhere.
    let head = send(
        &f.app,
        Request::head(format!("/uploads/{id}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(header_of(&head, "upload-offset").as_deref(), Some("5"));
}

async fn a_chunk_over_the_memory_bound_is_refused(f: &Fixture) {
    // The per-request cap. Memory is bounded by streaming now, but one request should still not be able to
    // make the server upload an unbounded amount and then discard it. No `Content-Length` here, so this is
    // the cap counted as the body arrives; a client that sends one is refused from the header alone.
    let id = create(&f.app, &f.key, u64::from(u32::MAX)).await;
    let oversized = vec![0u8; dam_api::tus::MAX_CHUNK_BYTES + 1];

    let response = send(
        &f.app,
        Request::patch(format!("/uploads/{id}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .header(header::CONTENT_TYPE, "application/offset+octet-stream")
            .header("Upload-Offset", "0")
            .body(Body::from(oversized))
            .expect("request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

async fn an_upload_of_unknown_length_is_accepted_and_says_so(f: &Fixture) {
    // A browser streaming from a MediaRecorder does not know the size in advance. The protocol allows
    // deferring it, and HEAD has to answer "still deferred" distinguishably from "I lost your length".
    let created = send(
        &f.app,
        Request::post("/uploads")
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .header("Upload-Defer-Length", "1")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let id = header_of(&created, "location")
        .expect("Location")
        .rsplit('/')
        .next()
        .expect("id")
        .to_owned();

    let head = send(
        &f.app,
        Request::head(format!("/uploads/{id}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(
        header_of(&head, "upload-defer-length").as_deref(),
        Some("1")
    );
    assert!(
        header_of(&head, "upload-length").is_none(),
        "a deferred length must be absent rather than reported as 0, which a client would read as \
         an empty file"
    );
}

async fn a_post_that_declares_nothing_at_all_is_refused(f: &Fixture) {
    // Neither Upload-Length nor Upload-Defer-Length. Accepting it would create a session whose size is
    // unknown *and* unknowable, which the reaper would then have to guess about.
    let response = send(
        &f.app,
        Request::post("/uploads")
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

// ─── the presigned direct-to-S3 path ───────────────────────────────────────

async fn a_presigned_put_is_issued_with_a_session_behind_it(f: &Fixture) {
    // The point of this path: the bytes never traverse the API server. What makes it safe is the
    // session recorded alongside the URL — finalisation compares the stored object against the declared
    // length, and an object with no session behind it is one nothing will ever adopt.
    let response = send(
        &f.app,
        Request::post("/uploads/presign")
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .header("Upload-Length", "2048")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);

    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body"),
    )
    .expect("json");

    let upload_id = body["upload_id"].as_str().expect("an upload id");
    assert!(
        body["url"].as_str().is_some_and(|u| u.starts_with("http")),
        "expected a URL, got {:?}",
        body["url"]
    );
    assert_eq!(body["expires_in_seconds"].as_u64(), Some(900));

    // The session exists and is resumable through the ordinary TUS surface, which is what "a session
    // behind it" has to mean in practice.
    let head = send(
        &f.app,
        Request::head(format!("/uploads/{upload_id}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(header_of(&head, "upload-length").as_deref(), Some("2048"));
}

async fn a_presigned_key_is_always_inside_the_callers_own_prefix(f: &Fixture) {
    // The property that stops this endpoint being a signing oracle. The key comes from the caller's
    // tenant id and a server-generated upload id; if a client could influence it, one customer could
    // obtain a signed write into another's prefix — or anywhere in the bucket.
    let mut keys = Vec::new();
    for key_header in [&f.key, &f.other_key] {
        let response = send(
            &f.app,
            Request::post("/uploads/presign")
                .header(header::AUTHORIZATION, format!("Bearer {key_header}"))
                .header("Tus-Resumable", TUS_VERSION)
                .header("Upload-Length", "10")
                // A hostile attempt to steer the key. Every one of these is ignored, not sanitised —
                // there is no parameter for it to land in.
                .header(
                    "Upload-Metadata",
                    "key ../../../etc/passwd,filename ZXZpbC5wbmc=",
                )
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .expect("body"),
        )
        .expect("json");
        let staging = body["staging_key"]
            .as_str()
            .expect("a staging key")
            .to_owned();
        assert!(
            staging.contains("/staging/") && !staging.contains(".."),
            "got {staging}"
        );
        keys.push(staging);
    }

    // Two tenants, two prefixes. Equal prefixes would mean the tenant id is not in the key at all.
    let prefix_of = |k: &String| k.split('/').next().expect("a tenant prefix").to_owned();
    assert_ne!(
        prefix_of(&keys[0]),
        prefix_of(&keys[1]),
        "each tenant's staging keys must live under its own prefix"
    );
}

async fn a_presign_without_a_declared_length_is_refused(f: &Fixture) {
    // Unlike the TUS path, this one cannot defer. The server never sees the bytes, so the declared
    // length is the *only* cross-check finalisation has — without it an object of any size is
    // indistinguishable from the expected one.
    let response = send(
        &f.app,
        Request::post("/uploads/presign")
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .header("Upload-Defer-Length", "1")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

async fn an_upload_records_the_profile_it_named(f: &Fixture) {
    // The session records *which* profile it was made under, because finalise can run from a queue long after
    // this request and the profile has to be recoverable from the row rather than from a header that is gone.
    let profile = dam_db::upload_profiles::create(
        &f.tenant,
        dam_db::upload_profiles::NewProfile {
            key: "press".to_owned(),
            label: "Press".to_owned(),
            metadata_type_id: None,
            defaults: serde_json::json!({}),
            require_complete: false,
            ai_tags_enabled: false,
            is_default: false,
        },
    )
    .await
    .expect("profile");

    // Named by key rather than id: a client that knows its intake by name should not have to look up a uuid,
    // and an id in a header is one more thing for an integration script to get wrong.
    let response = send(
        &f.app,
        Request::post("/uploads")
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .header("Upload-Length", "10")
            .header("Upload-Metadata", "profile cHJlc3M=")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .expect("location")
        .to_owned();
    let upload_id = location.rsplit('/').next().expect("an id").to_owned();

    let recorded: Option<uuid::Uuid> =
        sqlx::query_scalar("SELECT upload_profile_id FROM upload_sessions WHERE upload_id = $1")
            .bind(&upload_id)
            .fetch_one(&f.tenant)
            .await
            .expect("session");
    assert_eq!(recorded, Some(profile.id));

    // An unknown key resolves to nothing rather than refusing the upload: the bytes are the point, and a
    // mistyped profile is recoverable afterwards while a refused upload is not. Finalise then falls back.
    let response = send(
        &f.app,
        Request::post("/uploads")
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .header("Upload-Length", "10")
            .header("Upload-Metadata", "profile bm8tc3VjaC1wcm9maWxl")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "a mistyped profile must not cost somebody their upload"
    );
}

async fn a_read_only_key_cannot_obtain_a_presigned_url(f: &Fixture) {
    // The gate that matters most on this endpoint: a presigned PUT is a write credential that outlives
    // the request and travels outside this server's control, so handing one to a read-only key would be
    // worse than letting it upload through the proxied path.
    let response = send(
        &f.app,
        Request::post("/uploads/presign")
            .header(header::AUTHORIZATION, format!("Bearer {}", f.read_only_key))
            .header("Tus-Resumable", TUS_VERSION)
            .header("Upload-Length", "10")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

// ─── drivers ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_protocol_surface_holds() {
    let f = fixture().await;
    options_advertises_the_version_and_extensions(&f).await;
    every_response_carries_the_protocol_version(&f).await;
    a_request_without_the_version_header_is_refused_with_412(&f).await;
    a_head_reports_the_offset_and_forbids_caching(&f).await;
    an_upload_of_unknown_length_is_accepted_and_says_so(&f).await;
    a_post_that_declares_nothing_at_all_is_refused(&f).await;
    an_upload_larger_than_the_cap_is_refused_before_any_bytes_arrive(&f).await;
}

#[tokio::test]
async fn the_offset_arithmetic_holds() {
    let f = fixture().await;
    a_patch_advances_the_offset_and_a_second_one_resumes_from_it(&f).await;
    a_patch_at_the_wrong_offset_is_409_and_reports_the_real_one(&f).await;
    a_patch_with_the_wrong_content_type_is_415(&f).await;
    a_replayed_chunk_is_refused_rather_than_appended_twice(&f).await;
    a_chunk_over_the_memory_bound_is_refused(&f).await;
    terminating_an_upload_removes_it(&f).await;
}

#[tokio::test]
async fn the_presigned_path_holds() {
    let f = fixture().await;
    a_presigned_put_is_issued_with_a_session_behind_it(&f).await;
    a_presigned_key_is_always_inside_the_callers_own_prefix(&f).await;
    a_presign_without_a_declared_length_is_refused(&f).await;
    an_upload_records_the_profile_it_named(&f).await;
    a_read_only_key_cannot_obtain_a_presigned_url(&f).await;
}

#[tokio::test]
async fn authentication_and_tenancy_hold() {
    let f = fixture().await;
    an_unauthenticated_request_is_refused(&f).await;
    a_read_only_key_cannot_start_an_upload(&f).await;
    another_tenants_upload_is_404_and_not_403(&f).await;
    an_unknown_upload_id_is_also_404_so_the_two_cases_match(&f).await;
    an_upload_id_that_could_escape_its_key_prefix_is_refused(&f).await;
    // Last in the group: it revokes a key, and although it revokes only its own, ordering it last
    // means a future edit that widens that UPDATE cannot silently break the cases above.
    a_revoked_key_stops_working_immediately(&f).await;
}

// ─── caps, before a byte moves (G19) ────────────────────────────────────────

/// A hard cap refuses the *session*, not the completion.
///
/// This is the whole reason the check is here rather than in `finalise`. The worker runs from a queue, so a
/// refusal there arrives after the client has uploaded the entire file and waited on a job that was always going
/// to say no. Refusing at creation costs the client one request.
///
/// **507, not 413.** The distinction is one an integration can act on: 413 means send a smaller file, 507 means
/// nothing they send will work until somebody raises the cap. Collapsed into one status, a client retries with
/// progressively smaller files forever.
async fn a_hard_cap_refuses_the_session_rather_than_the_completion(f: &Fixture) {
    let tenant_id: Uuid =
        sqlx::query_scalar("SELECT id FROM dam_global.tenants WHERE slug = 'acme'")
            .fetch_one(&f.global)
            .await
            .expect("tenant");
    let period = dam_db::quotas::month_start(chrono::Utc::now());
    let mut conn = f.global.acquire().await.expect("connection");

    // A cap that has been reached, measured as a level by the metering pass.
    dam_db::quotas::set(
        &mut conn,
        tenant_id,
        dam_db::quotas::ASSET_COUNT,
        &dam_db::quotas::Quota {
            limit_value: 10,
            warn_at_fraction: 0.8,
            enforcement: dam_db::quotas::Enforcement::Hard,
        },
    )
    .await
    .expect("cap");
    dam_db::quotas::observe(
        &mut conn,
        tenant_id,
        dam_db::quotas::ASSET_COUNT,
        period,
        10,
    )
    .await
    .expect("observe");

    // Counted before and after, because earlier cases in this container created sessions of their own — the
    // property is that a *refused* create adds nothing, not that the table is empty.
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM upload_sessions")
        .fetch_one(&f.tenant)
        .await
        .expect("count");

    let response = send(
        &f.app,
        Request::post("/uploads")
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .header("Upload-Length", "1024")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::INSUFFICIENT_STORAGE,
        "over a hard cap, and not a 413 — see the doc comment",
    );

    // Nothing was written: a refused upload must not leave a session for the reaper to find.
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM upload_sessions")
        .fetch_one(&f.tenant)
        .await
        .expect("count");
    assert_eq!(after, before, "a refused create leaves no session behind");

    // The other tenant is unaffected. A cap is per tenant, and a shared refusal would be the worst kind of
    // cross-tenant leak — one customer's spending stopping another's work.
    let response = send(
        &f.app,
        Request::post("/uploads")
            .header(header::AUTHORIZATION, format!("Bearer {}", f.other_key))
            .header("Tus-Resumable", TUS_VERSION)
            .header("Upload-Length", "1024")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);

    // Raising the cap lets the work through immediately — the check is a read, not a latched state.
    dam_db::quotas::set(
        &mut conn,
        tenant_id,
        dam_db::quotas::ASSET_COUNT,
        &dam_db::quotas::Quota {
            limit_value: 1_000,
            warn_at_fraction: 0.8,
            enforcement: dam_db::quotas::Enforcement::Hard,
        },
    )
    .await
    .expect("raise");
    let response = send(
        &f.app,
        Request::post("/uploads")
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .header("Upload-Length", "1024")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
}

/// A soft cap warns and keeps serving, which is the whole reason enforcement is per quota.
///
/// A hard cap on ingest loses a customer's work. So `soft` is the default an operator gets unless they ask for
/// otherwise, and it must not block — the warning goes to a log and the standing report, not to the client. A
/// TUS response carries no body, so a warning that stopped the upload would be a hard cap by another name.
async fn a_soft_cap_over_its_limit_still_accepts_the_upload(f: &Fixture) {
    let tenant_id: Uuid =
        sqlx::query_scalar("SELECT id FROM dam_global.tenants WHERE slug = 'acme'")
            .fetch_one(&f.global)
            .await
            .expect("tenant");
    let period = dam_db::quotas::month_start(chrono::Utc::now());
    let mut conn = f.global.acquire().await.expect("connection");

    dam_db::quotas::set(
        &mut conn,
        tenant_id,
        dam_db::quotas::STORAGE_BYTES,
        &dam_db::quotas::Quota {
            limit_value: 100,
            warn_at_fraction: 0.8,
            enforcement: dam_db::quotas::Enforcement::Soft,
        },
    )
    .await
    .expect("cap");
    dam_db::quotas::observe(
        &mut conn,
        tenant_id,
        dam_db::quotas::STORAGE_BYTES,
        period,
        500,
    )
    .await
    .expect("observe");

    let response = send(
        &f.app,
        Request::post("/uploads")
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .header("Upload-Length", "1024")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "a soft cap five times over its limit still accepts work",
    );

    // The crossing was recorded, though, so "we were not told" is answerable.
    let exceeded: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
        "SELECT exceeded_at FROM dam_global.tenant_spend \
         WHERE tenant_id = $1 AND quota_key = $2 AND period_start = $3",
    )
    .bind(tenant_id)
    .bind(dam_db::quotas::STORAGE_BYTES)
    .bind(period)
    .fetch_one(&f.global)
    .await
    .expect("row");
    assert!(exceeded.is_none(), "a soft cap warns rather than exceeding");
    let warned: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
        "SELECT warned_at FROM dam_global.tenant_spend \
         WHERE tenant_id = $1 AND quota_key = $2 AND period_start = $3",
    )
    .bind(tenant_id)
    .bind(dam_db::quotas::STORAGE_BYTES)
    .bind(period)
    .fetch_one(&f.global)
    .await
    .expect("row");
    assert!(warned.is_some(), "and it says when it started");
}

/// A tenant with no cap configured uploads freely.
///
/// Absence of a cap is not a cap of zero. Defaulting the other way would stop every tenant nobody has got round
/// to configuring, which is all of them on day one.
async fn a_tenant_with_no_caps_is_not_capped(f: &Fixture) {
    let response = send(
        &f.app,
        Request::post("/uploads")
            .header(header::AUTHORIZATION, format!("Bearer {}", f.other_key))
            .header("Tus-Resumable", TUS_VERSION)
            .header("Upload-Length", "1024")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn caps_are_enforced_before_a_byte_moves() {
    let f = fixture().await;
    a_tenant_with_no_caps_is_not_capped(&f).await;
    a_soft_cap_over_its_limit_still_accepts_the_upload(&f).await;
    // Last, because it leaves a hard cap configured.
    a_hard_cap_refuses_the_session_rather_than_the_completion(&f).await;
}

// ─── the body is read after authorisation, and never whole ─────────────────

/// A PATCH body that records whether anything polled it.
///
/// What the unauthorised cases assert on: a status alone cannot tell "refused, having read the body"
/// from "refused without reading it", and the first is the memory exhaustion this guards against.
fn watched_body(polled: Arc<std::sync::atomic::AtomicBool>) -> Body {
    let mut sent = false;
    Body::from_stream(futures::stream::poll_fn(move |_| {
        polled.store(true, std::sync::atomic::Ordering::SeqCst);
        if sent {
            return std::task::Poll::Ready(None);
        }
        sent = true;
        std::task::Poll::Ready(Some(Ok::<_, std::io::Error>(
            axum::body::Bytes::from_static(b"hello"),
        )))
    }))
}

async fn an_unauthorised_patch_is_refused_without_reading_its_body(f: &Fixture) {
    let id = create(&f.app, &f.key, 10).await;

    for (credential, expected, case) in [
        (None, StatusCode::UNAUTHORIZED, "no key"),
        (
            Some(f.read_only_key.as_str()),
            StatusCode::FORBIDDEN,
            "a read-only key",
        ),
        (
            Some(f.other_key.as_str()),
            StatusCode::NOT_FOUND,
            "another tenant's key",
        ),
    ] {
        let polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut request = Request::patch(format!("/uploads/{id}"))
            .header("Tus-Resumable", TUS_VERSION)
            .header(header::CONTENT_TYPE, "application/offset+octet-stream")
            .header("Upload-Offset", "0");
        if let Some(key) = credential {
            request = request.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        let response = send(
            &f.app,
            request.body(watched_body(polled.clone())).expect("request"),
        )
        .await;

        assert_eq!(response.status(), expected, "{case}");
        assert!(
            !polled.load(std::sync::atomic::Ordering::SeqCst),
            "{case}: the body was read before the caller was refused"
        );
    }
}

/// The resumable store with a record of the largest single write it was handed.
///
/// A write is the size of what the engine had to hold to make it, so the largest one is the bound on what a
/// PATCH held — without measuring memory, which is flaky and says nothing about which buffer was at fault.
struct Measured {
    inner: FakeS3Store,
    largest_write: std::sync::atomic::AtomicUsize,
}

impl Measured {
    fn saw(&self, bytes: usize) {
        self.largest_write
            .fetch_max(bytes, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl dam_store::BlobStore for Measured {
    fn driver(&self) -> &'static str {
        self.inner.driver()
    }
    fn capabilities(&self) -> dam_store::Capabilities {
        self.inner.capabilities()
    }
    fn latency_class(&self) -> dam_core::LatencyClass {
        self.inner.latency_class()
    }
    async fn put(
        &self,
        key: &dam_store::Key,
        body: axum::body::Bytes,
        class: dam_core::StorageClass,
    ) -> dam_store::Result<dam_store::Placement> {
        self.saw(body.len());
        self.inner.put(key, body, class).await
    }
    async fn get(
        &self,
        key: &dam_store::Key,
        range: Option<dam_store::ByteRange>,
    ) -> dam_store::Result<dam_store::GetOutcome> {
        self.inner.get(key, range).await
    }
    async fn head(&self, key: &dam_store::Key) -> dam_store::Result<dam_store::ObjectState> {
        self.inner.head(key).await
    }
    async fn delete(&self, key: &dam_store::Key) -> dam_store::Result<()> {
        self.inner.delete(key).await
    }
    async fn list(&self, prefix: &str, limit: usize) -> dam_store::Result<Vec<dam_store::Key>> {
        self.inner.list(prefix, limit).await
    }
    async fn transition(
        &self,
        key: &dam_store::Key,
        to: dam_core::StorageClass,
    ) -> dam_store::Result<()> {
        self.inner.transition(key, to).await
    }
    async fn copy(
        &self,
        from: &dam_store::Key,
        to: &dam_store::Key,
        size: u64,
        class: dam_core::StorageClass,
    ) -> dam_store::Result<()> {
        self.inner.copy(from, to, size, class).await
    }
    async fn restore(
        &self,
        key: &dam_store::Key,
        tier: dam_core::RestoreTier,
        keep_for: std::time::Duration,
    ) -> dam_store::Result<dam_store::RestoreTicket> {
        self.inner.restore(key, tier, keep_for).await
    }
    async fn presign_get(
        &self,
        key: &dam_store::Key,
        ttl: std::time::Duration,
    ) -> dam_store::Result<String> {
        self.inner.presign_get(key, ttl).await
    }
    async fn presign_put(
        &self,
        key: &dam_store::Key,
        ttl: std::time::Duration,
    ) -> dam_store::Result<String> {
        self.inner.presign_put(key, ttl).await
    }
}

#[async_trait::async_trait]
impl dam_store::ResumableStore for Measured {
    async fn begin_resumable(
        &self,
        key: &dam_store::Key,
        class: dam_core::StorageClass,
    ) -> dam_store::Result<String> {
        self.inner.begin_resumable(key, class).await
    }
    async fn upload_resumable_part(
        &self,
        key: &dam_store::Key,
        upload_id: &str,
        part_number: i32,
        body: axum::body::Bytes,
    ) -> dam_store::Result<String> {
        self.saw(body.len());
        self.inner
            .upload_resumable_part(key, upload_id, part_number, body)
            .await
    }
    async fn finish_resumable(
        &self,
        key: &dam_store::Key,
        upload_id: &str,
        parts: &[dam_store::resumable::PartRecord],
    ) -> dam_store::Result<()> {
        self.inner.finish_resumable(key, upload_id, parts).await
    }
    async fn abort_resumable(
        &self,
        key: &dam_store::Key,
        upload_id: &str,
    ) -> dam_store::Result<()> {
        self.inner.abort_resumable(key, upload_id).await
    }
}

/// Deterministic bytes, so a mis-assembled upload is visible rather than plausible.
fn payload(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// `bytes` as a streamed body of `frame`-sized pieces, optionally failing after `fail_after` of them — the
/// shape of a client whose connection drops mid-chunk.
fn streamed(bytes: &[u8], frame: usize, fail_after: Option<usize>) -> Body {
    let mut frames: Vec<Result<axum::body::Bytes, std::io::Error>> = bytes
        .chunks(frame)
        .map(|piece| Ok(axum::body::Bytes::copy_from_slice(piece)))
        .collect();
    if let Some(keep) = fail_after {
        frames.truncate(keep);
        frames.push(Err(std::io::Error::other("the client went away")));
    }
    Body::from_stream(futures::stream::iter(frames))
}

fn patch_request(id: &str, key: &str, offset: u64, body: Body) -> Request<Body> {
    Request::patch(format!("/uploads/{id}"))
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .header("Tus-Resumable", TUS_VERSION)
        .header(header::CONTENT_TYPE, "application/offset+octet-stream")
        .header("Upload-Offset", offset.to_string())
        .body(body)
        .expect("request")
}

/// The bytes the session assembles into, after completing it.
async fn assembled(f: &Fixture, store: &Measured, id: &str) -> Vec<u8> {
    let slug = dam_core::TenantSlug::new("acme").expect("slug");
    let tenant_id: Uuid =
        sqlx::query_scalar("SELECT id FROM dam_global.tenants WHERE slug = 'acme'")
            .fetch_one(&f.global)
            .await
            .expect("tenant");
    let mut conn = dam_db::TenantConn::begin(&f.global, &slug)
        .await
        .expect("conn");
    let mut session = dam_db::uploads::load(conn.executor(), tenant_id, id)
        .await
        .expect("load")
        .expect("the session");
    conn.commit().await.expect("commit");

    let key = dam_store::resumable::complete(store, &mut session, dam_core::StorageClass::Standard)
        .await
        .expect("complete");
    dam_store::BlobStore::get(store, &key, None)
        .await
        .expect("get")
        .into_bytes(&key)
        .expect("bytes")
        .to_vec()
}

async fn a_large_patch_is_written_out_in_parts_rather_than_held_whole(f: &Fixture) {
    let store = Arc::new(Measured {
        inner: FakeS3Store::with_test_clock().0,
        largest_write: std::sync::atomic::AtomicUsize::new(0),
    });
    let app = tus::router(tus::AppState::new(f.global.clone(), store.clone()));

    // Most of the per-request cap, in the 1 MiB frames a network delivers it in.
    let frame = 1024 * 1024;
    let bytes = payload(40 * frame + 123);
    let id = create(&app, &f.key, bytes.len() as u64).await;

    let response = send(
        &app,
        patch_request(&id, &f.key, 0, streamed(&bytes, frame, None)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        header_of(&response, "upload-offset"),
        Some(bytes.len().to_string())
    );

    let largest = store
        .largest_write
        .load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        largest <= dam_store::resumable::STREAM_PART_BYTES + frame,
        "one write of {largest} bytes: the {}-byte PATCH was held whole rather than streamed",
        bytes.len()
    );
    assert!(
        assembled(f, &store, &id).await == bytes,
        "streaming in parts must still assemble exactly the bytes that were sent"
    );
}

async fn a_patch_whose_body_fails_part_way_records_nothing(f: &Fixture) {
    let store = Arc::new(Measured {
        inner: FakeS3Store::with_test_clock().0,
        largest_write: std::sync::atomic::AtomicUsize::new(0),
    });
    let app = tus::router(tus::AppState::new(f.global.clone(), store.clone()));

    let frame = 1024 * 1024;
    let bytes = payload(40 * frame);
    let id = create(&app, &f.key, bytes.len() as u64).await;

    // Past the first part, so something was uploaded before the body failed.
    let failed = send(
        &app,
        patch_request(&id, &f.key, 0, streamed(&bytes, frame, Some(20))),
    )
    .await;
    assert_eq!(failed.status(), StatusCode::BAD_REQUEST);

    let head = send(
        &app,
        Request::head(format!("/uploads/{id}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", f.key))
            .header("Tus-Resumable", TUS_VERSION)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(
        header_of(&head, "upload-offset").as_deref(),
        Some("0"),
        "a chunk that did not arrive whole must not move the offset"
    );

    // The client resumes from the offset it was given, and the parts the failed attempt uploaded are
    // replaced rather than assembled twice.
    let retried = send(
        &app,
        patch_request(&id, &f.key, 0, streamed(&bytes, frame, None)),
    )
    .await;
    assert_eq!(retried.status(), StatusCode::NO_CONTENT);
    assert!(
        assembled(f, &store, &id).await == bytes,
        "a retry after a failed chunk must assemble exactly the bytes that were sent"
    );
}

#[tokio::test]
async fn a_patch_body_is_read_after_authorisation_and_never_whole() {
    let f = fixture().await;
    an_unauthorised_patch_is_refused_without_reading_its_body(&f).await;
    a_large_patch_is_written_out_in_parts_rather_than_held_whole(&f).await;
    a_patch_whose_body_fails_part_way_records_nothing(&f).await;
}
