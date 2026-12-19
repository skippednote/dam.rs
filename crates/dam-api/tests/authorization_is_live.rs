//! Authorisation reads the world as it is now, on every request.
//!
//! `caller::authorize` reads the key, the membership and the roles in one or two statements rather than seven to
//! nine. Folding reads together is exactly the kind of change that tempts a cache, and a cache in front of an
//! access decision is a revocation that does not take effect: a key revoked, a member removed or a role narrowed
//! would keep working until something expired. So this asserts the property directly, through the real router —
//! each change an administrator can make is visible to the *next* request, with nothing in between.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use dam_db::{auth, migrate, testing::PostgresHarness};
use sqlx::PgPool;
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

struct Fixture {
    _pg: PostgresHarness,
    global: PgPool,
    tenant: PgPool,
    app: axum::Router,
    tenant_id: Uuid,
    admin: String,
    member: String,
    member_identity: Uuid,
    admin_identity: Uuid,
}

async fn fixture() -> Fixture {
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

    let group: Uuid = sqlx::query_scalar(
        "INSERT INTO asset_groups (id, key, label) VALUES (gen_random_uuid(), 'library', 'Library') \
         RETURNING id",
    )
    .fetch_one(&tenant)
    .await
    .expect("group");
    let asset = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO assets (id, content_hash, filename, mime, bytes, version_group_id) \
         VALUES ($1, md5($1::text), 'harbour.jpg', 'image/jpeg', 10, $1)",
    )
    .bind(asset)
    .execute(&tenant)
    .await
    .expect("asset");
    sqlx::query("INSERT INTO asset_group_members (group_id, asset_id) VALUES ($1, $2)")
        .bind(group)
        .bind(asset)
        .execute(&tenant)
        .await
        .expect("membership");
    sqlx::query(
        "INSERT INTO roles (id, key, label, permissions, asset_group_ids, all_asset_groups) \
         VALUES (gen_random_uuid(), 'viewer', 'Viewer', '{asset:read}', ARRAY[$1::uuid], false)",
    )
    .bind(group)
    .execute(&tenant)
    .await
    .expect("role");

    let (admin, admin_identity) = member(&global, tenant_id, "admin@example.com", &[], true).await;
    let (member, member_identity) =
        member(&global, tenant_id, "viewer@example.com", &["viewer"], false).await;

    let app = dam_api::app::router(
        &dam_core::config::Config::default(),
        dam_api::app::AppDeps {
            global: global.clone(),
            store: Arc::new(dam_store::FakeS3Store::with_test_clock().0),
            delivery_store: Arc::new(dam_store::FakeS3Store::with_test_clock().0),
            indexes: Arc::new(dam_search::IndexPool::new(dam_search::PoolConfig::new(
                tempfile::tempdir().expect("tempdir").keep(),
            ))),
            keyring: dam_core::signed_url::Keyring::single(
                "k1",
                dam_core::Secret::new("authorization-is-live".to_owned()),
            ),
            model_transport: Arc::new(dam_ai::testing::Recorded::always(
                200,
                serde_json::json!({}),
            )),
            protocols: None,
        },
    );

    Fixture {
        _pg: pg,
        global,
        tenant,
        app,
        tenant_id,
        admin,
        member,
        member_identity,
        admin_identity,
    }
}

async fn member(
    global: &PgPool,
    tenant_id: Uuid,
    email: &str,
    roles: &[&str],
    admin: bool,
) -> (String, Uuid) {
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
         VALUES (gen_random_uuid(), $1, $2, 'live', $3, $4, '{}')",
    )
    .bind(tenant_id)
    .bind(identity)
    .bind(key.prefix())
    .bind(key.hash())
    .execute(global)
    .await
    .expect("api key");
    (key.into_plaintext(), identity)
}

impl Fixture {
    /// `GET /assets` as `key`: the status, and how many assets came back.
    async fn browse(&self, key: &str) -> (StatusCode, usize) {
        let response = self
            .app
            .clone()
            .oneshot(
                Request::get("/assets")
                    .header(header::AUTHORIZATION, format!("Bearer {key}"))
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let items = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|page| page["items"].as_array().map(Vec::len))
            .unwrap_or(0);
        (status, items)
    }

    async fn global(&self, sql: &'static str, identity: Uuid) {
        sqlx::query(sql)
            .bind(self.tenant_id)
            .bind(identity)
            .execute(&self.global)
            .await
            .expect(sql);
    }

    async fn tenant(&self, sql: &'static str) {
        sqlx::query(sql).execute(&self.tenant).await.expect(sql);
    }
}

#[tokio::test]
async fn every_change_to_access_reaches_the_next_request() {
    let f = fixture().await;
    let ok = (StatusCode::OK, 1);
    assert_eq!(f.browse(&f.member).await, ok, "the starting point");
    assert_eq!(f.browse(&f.admin).await, ok);

    // A role narrowed to no groups: the member's predicate matches nothing, which is a refusal.
    f.tenant("UPDATE roles SET asset_group_ids = '{}' WHERE key = 'viewer'")
        .await;
    assert_eq!(f.browse(&f.member).await.0, StatusCode::FORBIDDEN);
    f.tenant(
        "UPDATE roles SET asset_group_ids = ARRAY(SELECT id FROM asset_groups) WHERE key = 'viewer'",
    )
    .await;
    assert_eq!(f.browse(&f.member).await, ok);

    // A role deleted outright contributes nothing.
    f.tenant("UPDATE roles SET key = 'viewer-retired' WHERE key = 'viewer'")
        .await;
    assert_eq!(f.browse(&f.member).await.0, StatusCode::FORBIDDEN);
    f.tenant("UPDATE roles SET key = 'viewer' WHERE key = 'viewer-retired'")
        .await;
    assert_eq!(f.browse(&f.member).await, ok);

    // A group the role reaches becoming rule-based is refused by name (501), not silently narrowed.
    f.tenant("UPDATE asset_groups SET predicate = '{}'::jsonb")
        .await;
    assert_eq!(f.browse(&f.member).await.0, StatusCode::NOT_IMPLEMENTED);
    f.tenant("UPDATE asset_groups SET predicate = NULL").await;
    assert_eq!(f.browse(&f.member).await, ok);

    // The role taken off the membership.
    f.global(
        "UPDATE dam_global.tenant_members SET role_names = '{}' \
         WHERE tenant_id = $1 AND identity_id = $2",
        f.member_identity,
    )
    .await;
    assert_eq!(f.browse(&f.member).await.0, StatusCode::FORBIDDEN);
    f.global(
        "UPDATE dam_global.tenant_members SET role_names = '{viewer}' \
         WHERE tenant_id = $1 AND identity_id = $2",
        f.member_identity,
    )
    .await;
    assert_eq!(f.browse(&f.member).await, ok);

    // An administrator demoted.
    f.global(
        "UPDATE dam_global.tenant_members SET is_tenant_admin = false \
         WHERE tenant_id = $1 AND identity_id = $2",
        f.admin_identity,
    )
    .await;
    assert_eq!(f.browse(&f.admin).await.0, StatusCode::FORBIDDEN);

    // A member removed from the tenant.
    f.global(
        "DELETE FROM dam_global.tenant_members WHERE tenant_id = $1 AND identity_id = $2",
        f.member_identity,
    )
    .await;
    assert_eq!(f.browse(&f.member).await.0, StatusCode::FORBIDDEN);

    // And a key revoked is a key that no longer authenticates.
    f.global(
        "UPDATE dam_global.api_keys SET revoked_at = now() \
         WHERE tenant_id = $1 AND identity_id = $2",
        f.admin_identity,
    )
    .await;
    assert_eq!(f.browse(&f.admin).await.0, StatusCode::UNAUTHORIZED);
}
