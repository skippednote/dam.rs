//! The two-track migration runner (ARCHITECTURE §5.3).
//!
//! Global and tenant migrations are independent version tracks with independent
//! `_sqlx_migrations` ledgers, one per schema. The counts below were measured
//! during design against a real Postgres; asserting them here turns "the schema is
//! what we think it is" into a build failure rather than a surprise.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::result_large_err)]

use dam_db::{migrate, testing::PostgresHarness};
use sqlx::PgPool;

/// sqlx 0.9 requires a `'static` or explicitly-asserted SQL string. These are all
/// literals or locally-built count queries over a schema name this test controls.
async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
        .fetch_one(pool)
        .await
        .unwrap_or_else(|e| panic!("query failed: {sql}\n{e}"))
}

#[tokio::test]
async fn global_migrations_apply_and_land_the_ledger_in_dam_global() {
    let pg = PostgresHarness::start().await.expect("start");
    migrate::global(&pg.url()).await.expect("migrate global");

    assert_eq!(
        count(
            pg.pool(),
            "SELECT count(*) FROM information_schema.tables \
             WHERE table_schema='dam_global' AND table_type='BASE TABLE' \
               AND table_name <> '_sqlx_migrations'",
        )
        .await,
        14,
        "global table count changed — update this assertion deliberately"
    );

    // The ledger must be inside dam_global, not public. If the bootstrap had not
    // created the schema first, Postgres would silently ignore it in the
    // search_path and the ledger would land elsewhere, making every later run
    // think the database was unmigrated.
    assert_eq!(
        count(
            pg.pool(),
            "SELECT count(*) FROM information_schema.tables \
             WHERE table_schema='dam_global' AND table_name='_sqlx_migrations'",
        )
        .await,
        1,
        "the sqlx ledger must live in dam_global"
    );
}

#[tokio::test]
async fn tenant_migrations_apply_to_a_named_schema() {
    let pg = PostgresHarness::start().await.expect("start");
    migrate::global(&pg.url()).await.expect("global");
    migrate::tenant(&pg.url(), "t_acme").await.expect("tenant");

    let checks = [
        (
            "BASE TABLE count",
            "SELECT count(*) FROM information_schema.tables WHERE table_schema='t_acme' AND table_type='BASE TABLE' AND table_name <> '_sqlx_migrations'",
            // 61 since 0015: `metadata_types` and `metadata_type_fields`.
            // 62 since 0017: `upload_profiles`; 63 since 0018: `auto_import_mappings`; 66 since 0019 added the
            // three engagement tables — separate because a rating aggregates, a favourite is a private list and
            // a watch is a standing request, and one table would carry a null column per unused role.
            // 68 since 0020: `asset_comments` and its routing table; 69 since 0021 added the default partition
            // that keeps an event write from failing outside January 2026 — see the migration.
            // 70 since 0023: `conversions`, the tenant's named download formats.
            // 72 since 0025: `orders` and `order_items` — an order is a request plus the snapshotted set it was
            // for, and the snapshot is what stops an approver's agreement widening under them.
            // 73 since 0027: `ai_credentials`, a tenant's own sealed model-provider keys.
            // 74 since 0028: `enrichment_settings`, one row saying whether a model may run and what to tell it.
            // 75 since 0030: `portals`, a named branded share of a set.
            // 76 since 0032: `search_facets`, which filters the refine-search rail offers and in what order.
            // 77 since 0036: `site_branding`, one row saying what this tenant's library calls itself — a
            // singleton like `enrichment_settings`, and in the tenant schema rather than
            // `dam_global.tenants.settings` because a logo is an asset here and 0002 forbids the cross-schema
            // foreign key that would need.
            //
            // 80 since 0038: `proof_rounds` and its two lists. The assets are a snapshot rather than a saved
            // search, for 0025's reason word for word — an approver who agreed to forty photographs must not
            // find they agreed to four hundred — and the reviewers are a separate table because a verdict is
            // per person, not per asset. 0037 added no table: an annotation is five columns on
            // `asset_comments`, since a thread mixes annotations and plain remarks freely.
            //
            // 81 since 0039: `signing_identities`. A tenant's own C2PA certificate and its sealed private key,
            // in the tenant schema rather than in `dam_global.encryption_keys` — that table's `key_ref` is
            // documented as never holding key material, and a sealed PEM is material. See G10·3b.
            81,
        ),
        (
            "view count",
            "SELECT count(*) FROM information_schema.views WHERE table_schema='t_acme'",
            2,
        ),
        // Excludes the sqlx ledger's own primary-key index, so this counts the
        // indexes the migrations create. The design-time measurement was taken via
        // raw psql, which had no ledger — hence 206 rather than 207.
        (
            "index count",
            "SELECT count(*) FROM pg_indexes WHERE schemaname='t_acme' AND tablename <> '_sqlx_migrations'",
            // 213 since 0012: taxonomy_terms gains a live-terms index and a supersession index.
            // 219 since 0015: metadata_types gains a primary key, a key index and the one-default partial
            // index; metadata_type_fields a composite primary key and a field lookup; assets a partial index
            // on its type.
            // 223 since 0017: upload_profiles gains a primary key, a key index and its one-default partial
            // index, and assets a partial index on the profile. (0016 is net zero — it swapped a unique slug
            // index for a non-unique lookup on the same columns.)
            // 233 since 0019: three primary keys and four more indexes — each engagement table is read from both
            // ends (by asset for the aggregate, by identity for the person's own list) and a composite key can only
            // serve one of those.
            //
            // 226 since 0018: auto_import_mappings gains a primary key, its source/field unique index and the
            // partial resolution index.
            //
            // 247 since 0023: `conversions` gains a primary key, the unique index behind its key, and the partial
            // offer index that the download dialog's one read uses.
            //
            // 254 since 0025: `orders` gains a primary key, the unique index behind its human-quotable
            // reference, a requester index and the partial queue index; `order_items` a composite primary key
            // and a by-asset index for "what has this been ordered for".
            //
            // 257 since 0027: `ai_credentials` gains a primary key, the partial unique index that allows exactly
            // one active default, and the by-sealing-key index a rotation reads to find rows it must re-seal.
            //
            // 258 since 0028: `enrichment_settings` gains the primary key that is also its singleton lock.
            //
            // 262 since 0030: `portals` gains a primary key, the unique index behind its slug, and the two
            // partial indexes a public lookup and a live list read.
            //
            // 263 since 0031: the partial index over `assets.published_at`. Partial because the published set is
            // the interesting one, and on a library where most assets are internal it is a small fraction of
            // the table.
            //
            // 265 since 0032: `search_facets` gains its primary key and the position index the rail reads.
            //
            // 267 since 0034: two partial indexes for the vocabulary that machine tagging reads — the taggable
            // taxonomies, and the live terms ordered by slug. Both partial, because the enrichment query only
            // ever wants the open vocabularies and the terms that are still assignable, and on a tenant whose
            // taxonomies are mostly category trees that is a small fraction of both tables.
            //
            // 268 since 0036: `site_branding`'s primary key, which is also its singleton lock. 0035 added no
            // index of its own — it replaced the outbox ordering index rather than adding one, because an
            // index on the timestamp it stopped comparing would still have been scanned.
            //
            // 269 since 0037: the annotation overlay's partial index on `asset_comments`. Partial because most
            // comments are not annotations, so an index over all of them would be mostly rows the overlay
            // never asks for.
            //
            // 277 since 0038: eight for proofing. Three primary keys, and five reads that each start from a
            // different direction — the open rounds, the ones with a deadline, the supersession chain, the
            // rounds an asset is in, and "what is waiting for me". The last is the only one that starts from a
            // person rather than a round, which is why it is a partial index on the reviewer rather than a
            // second use of the primary key.
            //
            // 280 since 0039: three for `signing_identities`. Its primary key, the partial unique index that
            // makes "one identity signs at a time" a database rule rather than a convention, and the sealing
            // key id — which is how a re-seal finds every row a retired sealing key still covers.
            280,
        ),
        (
            "check constraints",
            "SELECT count(*) FROM pg_constraint c JOIN pg_namespace n ON n.oid=c.connamespace WHERE n.nspname='t_acme' AND c.contype='c'",
            // 91 since 0014, which added the `upload_sessions.content_hash` shape check. 90 came from 0012:
            // a superseded term must be deprecated, and cannot supersede itself.
            // 100 since 0022: an attachment's kind is constrained, and two constraints keep the pair coherent —
            // both columns set or neither, and nothing attached to itself.
            //
            // 112 since 0023: a conversion's key shape, its reserved-name exclusion, label and description
            // lengths, media class, both dimensions, format, quality, fit, background and permission shape are
            // each constrained in the column — the constraints *are* the specification for a usable recipe, so
            // the Rust layer reports which one refused rather than restating them.
            //
            // 113 since 0024: a `rights_usage` row may only claim a declaration if it is a download — the
            // column's meaning depends on another column's value, which is a thing a future writer gets wrong.
            //
            // 117 since 0025: an order's purpose must say something, its state is a vocabulary, a decision has
            // both a decider and a moment or neither, and a `ready` pickup has a share to pick up from — the last
            // being what stops anything but fulfilment setting that state.
            //
            // 123 since 0027: a credential's provider, label length, base-URL shape, the rule that an
            // OpenAI-compatible one must carry a URL, the sealed-key version prefix and the model name are each
            // constrained in the column — the sealed text in particular, because a row whose `sealed_key` is not
            // a sealed value is one nothing can ever open and no code path would notice until somebody enriched.
            //
            // 128 since 0028: `enrichment_settings` constrains its singleton id, the language, the model
            // override and the two field names — the field names in particular, because a value aimed at a key
            // nothing defines would be refused by the writer with no way for a tenant to see why.
            //
            // 134 since 0030: a portal's slug shape, title length, kind, media class, accent colour and the rule
            // that it has exactly one source — the last being the one that matters, because a portal with two
            // sources has no defined content and nothing downstream could pick. Six, not seven: replacing
            // `share_links_kind_check` to admit `portal` swaps one constraint for another rather than adding one.
            //
            // 97 since 0021: the events default partition inherits its parent's `actor_kind` check, for the same
            // reason it inherits the indexes.
            //
            // 96 since 0020: a comment's body length, visibility and status are all constrained in the column, so
            // none of the three can hold a value this module cannot read back.
            //
            // 93 since 0019: `asset_ratings.stars` is range-checked in the column, so a rating outside 1–5 cannot
            // exist even if a future caller skips the Rust check.
            //
            // 92 since 0018: `auto_import_mappings.source` is shape-checked, because a mapping's left-hand side is
            // free text and a malformed one would silently never match.
            //
            // 135 since 0032: a `search_facets` row must name a field, a taxonomy or a built-in. A row that
            // named none of them would be a rail entry nothing can render — and it would fail as an absence,
            // which is the hardest kind of wrong to notice.
            //
            // 139 since 0036: `site_branding`'s four. The singleton lock (`id` may only be true), a bound on
            // the name, and a shape apiece for the accent and the support address. The accent's is the one
            // that earns its keep: that value is interpolated into a stylesheet, so the constraint *is* the
            // sanitiser rather than a second opinion about one — a Rust check guards the endpoint, and this
            // guards every path including one nobody has written yet.
            //
            // 142 since 0037: an annotation's three. All-four-or-none on the rectangle, inside-the-picture on
            // its bounds, and a sane range on the timecode. The first is the one a hand-written statement can
            // reach that Rust cannot — three-quarters of a rectangle is not a smaller rectangle, it is a mark
            // in the wrong place.
            //
            // 150 since 0038: proofing's eight. Bounds on the title, brief and note; a positive round number;
            // the verdict and its enum; and the two that keep a pair of columns from contradicting each other —
            // a cancelled round is closed, and a decision has a moment while a pending reviewer has not. Those
            // last two are stated as constraints because either column alone would let the row disagree with
            // itself about whether the round is over.
            //
            // 153 since 0039: a signing identity's three. A bound on the label, and two that make the columns
            // say what they are: the certificate must look like one, and the sealed key must carry a version
            // prefix — which is what stops a caller that forgot to seal from writing a private key in the
            // clear and having it accepted.
            153,
        ),
        (
            "hnsw indexes",
            "SELECT count(*) FROM pg_indexes WHERE schemaname='t_acme' AND indexdef ILIKE '%hnsw%'",
            5,
        ),
        (
            "triggers",
            "SELECT count(*) FROM information_schema.triggers WHERE trigger_schema='t_acme'",
            2,
        ),
        (
            "rules",
            "SELECT count(*) FROM pg_rules WHERE schemaname='t_acme'",
            2,
        ),
    ];
    for (label, sql, expected) in checks {
        assert_eq!(count(pg.pool(), sql).await, expected, "{label} changed");
    }
}

#[tokio::test]
async fn each_tenant_gets_an_independent_ledger() {
    // Two tenants at head must each carry their own migration history. A shared
    // ledger would mean the second tenant's migrations were recorded as applied
    // without running.
    let pg = PostgresHarness::start().await.expect("start");
    migrate::global(&pg.url()).await.expect("global");
    migrate::tenant(&pg.url(), "t_one").await.expect("one");
    migrate::tenant(&pg.url(), "t_two").await.expect("two");

    for schema in ["t_one", "t_two"] {
        let applied = count(
            pg.pool(),
            &format!("SELECT count(*) FROM \"{schema}\"._sqlx_migrations WHERE success"),
        )
        .await;
        // Against the embedded count rather than a literal: a literal has to be edited for every new
        // migration, and a number edited by rote is a number nobody checks.
        assert_eq!(
            applied,
            i64::try_from(migrate::tenant_migration_count()).expect("a plausible migration count"),
            "{schema} should have every tenant migration applied"
        );
    }
}

#[tokio::test]
async fn migrating_twice_is_a_no_op() {
    let pg = PostgresHarness::start().await.expect("start");
    migrate::global(&pg.url()).await.expect("global 1");
    migrate::global(&pg.url())
        .await
        .expect("global 2 must be idempotent");
    migrate::tenant(&pg.url(), "t_acme")
        .await
        .expect("tenant 1");
    migrate::tenant(&pg.url(), "t_acme")
        .await
        .expect("tenant 2 must be idempotent");
    assert_eq!(
        count(
            pg.pool(),
            "SELECT count(*) FROM t_acme._sqlx_migrations WHERE success"
        )
        .await,
        i64::try_from(migrate::tenant_migration_count()).expect("a plausible migration count")
    );
}

#[tokio::test]
async fn tenants_are_isolated_from_each_other() {
    let pg = PostgresHarness::start().await.expect("start");
    migrate::global(&pg.url()).await.expect("global");
    migrate::tenant(&pg.url(), "t_one").await.expect("one");
    migrate::tenant(&pg.url(), "t_two").await.expect("two");

    sqlx::query(r#"INSERT INTO t_one.field_defs (id, key, label, kind) VALUES (gen_random_uuid(), 'brand', 'Brand', 'text')"#)
        .execute(pg.pool())
        .await
        .expect("insert into t_one");

    let in_two: i64 = count(pg.pool(), "SELECT count(*) FROM t_two.field_defs").await;
    assert_eq!(in_two, 0, "a row in one tenant must not appear in another");
}

#[tokio::test]
async fn a_schema_name_that_is_not_a_valid_slug_is_rejected() {
    // Defence in depth. The schema name is interpolated into DDL, so a caller that
    // passes unsanitised input must be refused here rather than trusted to have
    // validated upstream.
    let pg = PostgresHarness::start().await.expect("start");
    for bad in [
        "t_acme; DROP SCHEMA dam_global CASCADE",
        "public",
        "T_Acme",
        "acme",
        "",
    ] {
        let err = migrate::tenant(&pg.url(), bad)
            .await
            .expect_err("must reject a schema name that is not a valid tenant schema");
        assert!(
            err.to_string().to_lowercase().contains("schema"),
            "unhelpful error for {bad:?}: {err}"
        );
    }
}

/// A migrated tenant row, as `damctl migrate --all` finds one.
async fn migrated_tenant(pg: &PostgresHarness, status: &str) -> dam_core::TenantSlug {
    migrate::global(&pg.url()).await.expect("global");
    sqlx::query(
        "INSERT INTO dam_global.tenants \
         (id, slug, schema_name, display_name, storage_prefix, status) \
         VALUES (gen_random_uuid(), 'acme', 't_acme', 'Acme', 'acme/', $1)",
    )
    .bind(status)
    .execute(pg.pool())
    .await
    .expect("tenant row");
    migrate::tenant(&pg.url(), "t_acme").await.expect("tenant");
    dam_core::TenantSlug::new("acme").expect("slug")
}

async fn status(pool: &PgPool) -> String {
    sqlx::query_scalar("SELECT status FROM dam_global.tenants WHERE slug = 'acme'")
        .fetch_one(pool)
        .await
        .expect("status")
}

/// Breaks the tenant's ledger so the next migration fails, and returns what puts it back.
///
/// A changed checksum on an applied migration is the failure sqlx refuses outright, so it fails the run the same
/// way every time without needing a migration that is broken on purpose.
async fn break_ledger(pool: &PgPool) -> Vec<u8> {
    let checksum: Vec<u8> =
        sqlx::query_scalar("SELECT checksum FROM t_acme._sqlx_migrations WHERE version = 1")
            .fetch_one(pool)
            .await
            .expect("checksum");
    sqlx::query("UPDATE t_acme._sqlx_migrations SET checksum = '\\x00' WHERE version = 1")
        .execute(pool)
        .await
        .expect("tamper");
    checksum
}

async fn mend_ledger(pool: &PgPool, checksum: Vec<u8>) {
    sqlx::query("UPDATE t_acme._sqlx_migrations SET checksum = $1 WHERE version = 1")
        .bind(checksum)
        .execute(pool)
        .await
        .expect("mend");
}

#[tokio::test]
async fn a_tenant_that_failed_to_migrate_is_active_again_once_it_migrates() {
    // `migration_failed` is refused by auth. A tenant marked so by one bad run stayed refused after the next run
    // migrated it cleanly, until somebody edited the row by hand.
    let pg = PostgresHarness::start().await.expect("start");
    let slug = migrated_tenant(&pg, "active").await;

    let checksum = break_ledger(pg.pool()).await;
    migrate::provisioned_tenant(pg.pool(), &pg.url(), &slug)
        .await
        .expect_err("a tampered ledger fails the migration");
    assert_eq!(status(pg.pool()).await, "migration_failed");

    mend_ledger(pg.pool(), checksum).await;
    migrate::provisioned_tenant(pg.pool(), &pg.url(), &slug)
        .await
        .expect("the next run migrates it");
    assert_eq!(
        status(pg.pool()).await,
        "active",
        "a successful migration clears the failure"
    );
}

#[tokio::test]
async fn a_suspended_tenant_stays_suspended_whatever_its_migration_does() {
    // Marking a suspended tenant `migration_failed` would lose the suspension, and clearing that mark on the next
    // success would then make it `active`: a migration run would unsuspend a tenant.
    let pg = PostgresHarness::start().await.expect("start");
    let slug = migrated_tenant(&pg, "suspended").await;

    let checksum = break_ledger(pg.pool()).await;
    migrate::provisioned_tenant(pg.pool(), &pg.url(), &slug)
        .await
        .expect_err("a tampered ledger fails the migration");
    assert_eq!(status(pg.pool()).await, "suspended");

    mend_ledger(pg.pool(), checksum).await;
    migrate::provisioned_tenant(pg.pool(), &pg.url(), &slug)
        .await
        .expect("migrates");
    assert_eq!(status(pg.pool()).await, "suspended");
}

#[tokio::test]
async fn a_tenant_migration_stuck_behind_a_lock_gives_up() {
    // A migration waiting for a lock does not wait alone: everything after it on that table queues behind it, so
    // a migration stuck behind one long query stalls the tenant's traffic for as long as it waits. It should fail
    // and be retried instead. The ledger is the table every run reads first, so locking it stands in for any
    // table a migration needs.
    let pg = PostgresHarness::start().await.expect("start");
    migrated_tenant(&pg, "active").await;

    let mut holder = pg.pool().begin().await.expect("begin");
    sqlx::query("LOCK TABLE t_acme._sqlx_migrations IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *holder)
        .await
        .expect("lock");

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        migrate::tenant(&pg.url(), "t_acme"),
    )
    .await
    .expect("the migration gave up on the lock rather than waiting for it");
    let error = outcome.expect_err("it cannot run while the ledger is locked");
    assert!(error.to_string().contains("lock timeout"), "{error}");

    holder.rollback().await.expect("release");
}

#[tokio::test]
async fn a_migration_waits_for_another_to_finish_rather_than_timing_out() {
    // sqlx serialises migrations with one advisory lock per database, shared by every tenant. A provisioning that
    // arrives during a fleet migration has to wait for it, so the lock timeout must not apply to that wait.
    use sqlx::Connection;
    use sqlx::migrate::Migrate;

    let pg = PostgresHarness::start().await.expect("start");
    migrated_tenant(&pg, "active").await;

    let mut other = sqlx::PgConnection::connect(&pg.url())
        .await
        .expect("connect");
    other
        .lock()
        .await
        .expect("another migration holds the lock");

    // Joined in this task rather than spawned: the migrator's future is not `Send` for every lifetime sqlx's
    // `Acquire` bound asks about, which `tokio::spawn` needs.
    let url = pg.url();
    let started = std::time::Instant::now();
    let migration = async {
        let outcome = migrate::tenant(&url, "t_acme").await;
        (outcome, started.elapsed())
    };
    let release = async {
        // Longer than the lock timeout.
        tokio::time::sleep(std::time::Duration::from_secs(7)).await;
        other.unlock().await.expect("the other migration finishes");
    };
    let ((outcome, took), ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(migration, release)
    })
    .await
    .expect("it runs once the lock is free");
    outcome.expect("it waited out the other migration instead of timing out");
    assert!(
        took >= std::time::Duration::from_secs(7),
        "it waited while the lock was held: {took:?}"
    );
}
