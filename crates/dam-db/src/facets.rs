//! Faceted search (2.7): counts that respect the access predicate.
//!
//! ## Why the counts are computed in SQL and not in the index
//!
//! Search 1 in DECISIONS.md says Tantivy ranks and Postgres authorises, because an asset's group membership
//! changes in Postgres immediately and the index catches up on reindex — so between those moments the index
//! is *permissive*. For a result list that is survivable: the ids are re-filtered on hydration and the
//! extra ones disappear.
//!
//! A facet count cannot be re-filtered. It **is** the disclosure. "brand: Acme (5)" shown to a caller who
//! may see three of them tells them two assets exist that they cannot see, and §7 names exactly that shape:
//! *pagination counts alone disclose the existence of assets a caller cannot see.* A facet rail is a
//! pagination count with better presentation.
//!
//! So facets are counted over the same access-filtered query the search uses, in the database that owns the
//! membership. If profiling later shows this is too slow for a filter rail, the fix is to make group
//! membership fresh in the index — not to move counts onto a stale one.
//!
//! ## A value with no visible assets does not appear
//!
//! Not "appears with count 0". A zero-count bucket discloses that the value exists, which for a facet like
//! `client` or `campaign` is often the sensitive part — knowing a competitor is a client is the leak, and
//! the count is beside the point. Buckets come from the filtered set rather than from an enumeration of the
//! field's values, so an invisible value has nothing to produce a row.
//!
//! ## Facets are governed
//!
//! Only `field_defs.facetable` fields may be faceted. Faceting free text produces one bucket per distinct
//! value — a million buckets on a million-asset library — so the flag is a resource guard as well as an
//! administrator's decision.

use crate::Error;
use dam_core::fields::{FieldDef, FieldKind};
use dam_core::query::Planned;
use sqlx::{PgPool, Postgres, QueryBuilder};
use uuid::Uuid;

/// Most buckets returned for one facet.
///
/// A filter rail shows a handful and a "more" affordance. Returning everything would be a response
/// proportional to the tenant's distinct values, which is unbounded from the caller's point of view.
pub const MAX_BUCKETS: i64 = 100;

/// What to count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FacetRequest {
    /// Distinct values of a metadata field.
    Field { key: String, limit: i64 },
    /// Confirmed taxonomy tags, rolled up to a depth.
    ///
    /// Rolled up because a filter rail shows "Outdoor (240)" rather than 40 leaf terms — and because the
    /// leaf counts do not sum to the ancestor's when an asset carries two leaves under it.
    Taxonomy { taxonomy_id: Uuid, limit: i64 },
    /// One of the facets every library has, whatever its schema (Q.15).
    Builtin(Builtin),
}

/// A facet over something the asset *is* rather than something a tenant said about it (Q.15).
///
/// These are not metadata fields and cannot be: `status` is a column with a CHECK behind it, orientation is
/// derived from two other columns, a rating is an aggregate over another table, and an attachment is a row
/// pointing back. None of them can be marked `facetable` on a field definition, so a rail that only reads
/// field definitions is a rail that cannot offer them — which is why they are enumerated here instead.
///
/// Each one's bucket values are exactly what the matching query selector accepts, because the rail writes the
/// query string it reads: a bucket the rail cannot turn into a filter is a bucket that does nothing when
/// clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    /// `assets.status` — `active`, `archived`, and the transient ones.
    Status,
    /// `landscape`, `portrait`, `square`, from the stored dimensions.
    Orientation,
    /// The rounded average of the library's ratings, as whole stars.
    Rating,
    /// One bucket, `attachment`, counting the assets that carry paperwork.
    ///
    /// No `false` bucket. The complement is the rest of the result set, which the grid already shows, and a
    /// rail row reading "No attachments (1,204)" is a filter nobody clicks.
    Attachment,
}

impl Builtin {
    /// Every built-in, in the order a rail should show them.
    pub const ALL: [Self; 4] = [
        Self::Status,
        Self::Orientation,
        Self::Rating,
        Self::Attachment,
    ];

    /// The facet key, which is also the query selector its buckets compose with.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Orientation => "orientation",
            // `stars`, not `rating`: the selector is `stars:4`, and a key the rail cannot write a filter with
            // is a rail that renders a dead checkbox.
            Self::Rating => "stars",
            Self::Attachment => "has",
        }
    }
}

/// One bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bucket {
    /// The value, as text. A number or a boolean is rendered rather than typed, because a facet rail
    /// displays it and the round trip back into a query goes through the field's kind anyway.
    pub value: String,
    /// A stable identifier where one exists — a taxonomy term id. `None` for a metadata value, whose
    /// identity *is* its text.
    pub id: Option<Uuid>,
    pub count: i64,
}

/// The counted result for one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facet {
    /// The field key, or the taxonomy id rendered.
    pub key: String,
    pub buckets: Vec<Bucket>,
    /// Whether buckets were dropped by the limit.
    ///
    /// Reported rather than left implicit: a rail that silently truncates makes "no other brands" and
    /// "ninety other brands" look identical, and a user filters on the wrong assumption.
    pub truncated: bool,
}

/// Counts each request over the access-filtered set `planned` describes, in one statement.
///
/// One statement for the whole rail, not one per facet. The access-filtered set is computed once, as a
/// materialised CTE, and each facet is its own aggregate over it with its own `LIMIT`, joined by `UNION ALL`.
/// That keeps what made one query per facet attractive — each facet is the plain indexed aggregate it always
/// was, and per-facet limits stay expressible, which a `GROUP BY GROUPING SETS` over unrelated shapes would not
/// allow — without paying a round trip and a fresh scan of the visible set per facet. A rail of two fields and
/// the four built-ins was six statements in sequence, and every facetable field a tenant added was one more.
pub async fn count(
    pool: &PgPool,
    planned: &Planned,
    defs: &[FieldDef],
    requests: &[FacetRequest],
) -> Result<Vec<Facet>, Error> {
    let mut conn = pool.acquire().await?;
    count_on(&mut conn, planned, defs, requests).await
}

/// The same counting, on a connection.
///
/// A request handler holds a [`crate::TenantConn`], whose `search_path` is transaction-scoped — so the
/// counts have to run on *that* connection or they resolve against the wrong schema. Taking a pool here
/// would mean a second, differently-scoped connection, and the failure mode is not an error: unqualified
/// table names would resolve to whatever the pooled connection last had, which in a schema-per-tenant system
/// is a cross-tenant read with nothing attached to it.
pub async fn count_on(
    conn: &mut sqlx::PgConnection,
    planned: &Planned,
    defs: &[FieldDef],
    requests: &[FacetRequest],
) -> Result<Vec<Facet>, Error> {
    count_on_within(conn, planned, defs, requests, None).await
}

/// The same counting, restricted to a set of asset ids the caller has already chosen.
///
/// Exists because the rail and the results have to be the same answer, and for a ranked query they are not
/// computed the same way. Results come from the search index; `planned` rendered to SQL is a *second*
/// implementation of the same query, and the two agree only where a substring match happens to coincide with
/// what the index tokenised. `"beach hut"` matches `beach-hut.jpg` in the index and `ILIKE '%beach hut%'`
/// does not, so the grid showed a result and the rail beside it showed nothing.
///
/// Passing the ids the index already chose makes the rail count exactly the set the grid is showing, by
/// construction rather than by the two renderings agreeing. `planned` still carries the access predicate and
/// is still applied — the ids narrow the set, they never widen it, and an id the caller may not see is
/// filtered out here as it would be anywhere else.
///
/// `None` keeps the old behaviour, which stays correct for the queries answered in SQL to begin with: an
/// empty query, and the relational clauses the index refuses.
pub async fn count_on_within(
    conn: &mut sqlx::PgConnection,
    planned: &Planned,
    defs: &[FieldDef],
    requests: &[FacetRequest],
    restrict: Option<&[Uuid]>,
) -> Result<Vec<Facet>, Error> {
    if requests.is_empty() {
        return Ok(Vec::new());
    }
    // Every request is checked before anything is built, so a refusal is the same refusal, for the same
    // request, that counting them in order produced.
    let mut limits: Vec<i64> = Vec::with_capacity(requests.len());
    for request in requests {
        limits.push(match request {
            FacetRequest::Field { key, limit } => {
                check_field(defs, key)?;
                (*limit).clamp(1, MAX_BUCKETS)
            }
            FacetRequest::Taxonomy { limit, .. } => (*limit).clamp(1, MAX_BUCKETS),
            // A bounded, known set of buckets — five statuses, three orientations, five stars, one presence — so
            // nothing to truncate.
            FacetRequest::Builtin(_) => MAX_BUCKETS,
        });
    }
    let needs_library = requests
        .iter()
        .any(|request| !matches!(request, FacetRequest::Taxonomy { .. }));
    let needs_scoped = requests
        .iter()
        .any(|request| matches!(request, FacetRequest::Taxonomy { .. }));

    // The visible set, once. `visible` is the library's rows — counting three versions of one asset as three,
    // or counting release forms, would make the rail's numbers disagree with the grid beside it — and it is
    // what the field and built-in facets count. `scoped` is the same filter without that restriction, which is
    // what the taxonomy facet has always counted over; kept as it was rather than changed in passing.
    let mut builder: QueryBuilder<Postgres> = QueryBuilder::new("WITH ");
    if needs_library {
        builder.push(
            "visible AS MATERIALIZED (SELECT assets.id, asset_metadata.values, assets.status, \
                    assets.width, assets.height \
             FROM assets LEFT JOIN asset_metadata ON asset_metadata.asset_id = assets.id WHERE ",
        );
        push_scope(&mut builder, planned, restrict)?;
        builder.push(crate::versions::LIBRARY_ROWS);
        builder.push(")");
    }
    if needs_scoped {
        if needs_library {
            builder.push(", ");
        }
        builder.push(
            "scoped AS MATERIALIZED (SELECT assets.id FROM assets \
             LEFT JOIN asset_metadata ON asset_metadata.asset_id = assets.id WHERE ",
        );
        push_scope(&mut builder, planned, restrict)?;
        builder.push(")");
    }

    // Each facet is a branch numbered by its position in `requests`, carrying its buckets' rank within it, so
    // the rows can be put back in order however the plan interleaves the branches.
    builder.push(" SELECT facet, value, id, n FROM (");
    for (facet, (request, limit)) in requests.iter().zip(&limits).enumerate() {
        if facet > 0 {
            builder.push(" UNION ALL ");
        }
        builder.push("(");
        match request {
            FacetRequest::Field { key, .. } => push_field(&mut builder, facet, key, *limit),
            FacetRequest::Taxonomy { taxonomy_id, .. } => {
                push_taxonomy(&mut builder, facet, *taxonomy_id, *limit);
            }
            FacetRequest::Builtin(builtin) => push_builtin(&mut builder, facet, *builtin),
        }
        builder.push(")");
    }
    builder.push(") AS counted ORDER BY facet, rank");

    let rows: Vec<(i32, String, Option<Uuid>, i64)> =
        builder.build_query_as().fetch_all(&mut *conn).await?;

    let mut per_facet: Vec<Vec<(String, i64, Option<Uuid>)>> = vec![Vec::new(); requests.len()];
    for (facet, value, id, n) in rows {
        let slot = usize::try_from(facet)
            .ok()
            .and_then(|facet| per_facet.get_mut(facet))
            .ok_or_else(|| Error::Inconsistent(format!("a facet count for branch {facet}")))?;
        slot.push((value, n, id));
    }

    Ok(requests
        .iter()
        .zip(limits)
        .zip(per_facet)
        .map(|((request, limit), rows)| {
            let key = match request {
                FacetRequest::Field { key, .. } => key.clone(),
                FacetRequest::Taxonomy { taxonomy_id, .. } => taxonomy_id.to_string(),
                FacetRequest::Builtin(builtin) => builtin.key().to_owned(),
            };
            finish(key, rows, limit)
        })
        .collect())
}

/// The planned query's `WHERE`, plus the id restriction when there is one.
///
/// One helper rather than one copy per CTE, because a facet that forgot the restriction would silently count
/// a different set from the ones beside it — the exact class of disagreement this parameter exists to end.
fn push_scope(
    builder: &mut QueryBuilder<Postgres>,
    planned: &Planned,
    restrict: Option<&[Uuid]>,
) -> Result<(), Error> {
    crate::query_sql::push_where(builder, planned)?;
    if let Some(ids) = restrict {
        builder.push(" AND assets.id = ANY(");
        builder.push_bind(ids.to_vec());
        builder.push(")");
    }
    Ok(())
}

/// Refuses a field that may not be faceted, before any SQL is built.
fn check_field(defs: &[FieldDef], key: &str) -> Result<(), Error> {
    let Some(def) = defs.iter().find(|d| d.key == key) else {
        return Err(Error::Core(dam_core::Error::NotFound {
            kind: dam_core::ResourceKind::FieldDef,
            id: key.to_owned(),
        }));
    };
    if !def.facetable {
        return Err(Error::Unsupported(format!(
            "field {key:?} is not marked facetable; faceting it would produce one bucket per distinct \
             value, which on a large library is a response nobody asked for"
        )));
    }
    if def.kind == FieldKind::Geo {
        return Err(Error::Unsupported(
            "a coordinate has no discrete values to count; geographic faceting needs a grid, which is \
             not this"
                .to_owned(),
        ));
    }
    Ok(())
}

/// One metadata field's buckets, over `visible`.
fn push_field(builder: &mut QueryBuilder<Postgres>, facet: usize, key: &str, limit: i64) {
    builder.push("SELECT ");
    builder.push(facet);
    // The `+ 1` is how truncation is detected: asking for one more than needed distinguishes "exactly this
    // many" from "at least this many" without a second count.
    //
    // `jsonb_array_elements_text` over the array case, unioned with the scalar case — the same both-shapes
    // handling `query_sql` needs, and for the same reason: without it a multivalued field facets as zero
    // buckets.
    builder.push(
        "::int AS facet, value, NULL::uuid AS id, n, row_number() OVER (ORDER BY n DESC, value) AS rank \
         FROM (SELECT value, count(*) AS n FROM (\
         SELECT DISTINCT visible.id, value FROM visible, LATERAL (\
         SELECT CASE WHEN jsonb_typeof(visible.values -> ",
    );
    builder.push_bind(key.to_owned());
    builder.push(
        ") = 'array' \
              THEN (SELECT array_agg(v) FROM jsonb_array_elements_text(visible.values -> ",
    );
    builder.push_bind(key.to_owned());
    builder.push(
        ") AS v) \
              ELSE ARRAY[visible.values ->> ",
    );
    builder.push_bind(key.to_owned());
    builder.push(
        "] END AS values_out) AS shaped, \
         LATERAL unnest(shaped.values_out) AS value WHERE value IS NOT NULL) AS exploded \
         GROUP BY value ORDER BY n DESC, value LIMIT ",
    );
    builder.push_bind(limit + 1);
    builder.push(") AS bucketed");
}

/// One taxonomy's confirmed tags, rolled up to every ancestor, over `scoped`.
fn push_taxonomy(
    builder: &mut QueryBuilder<Postgres>,
    facet: usize,
    taxonomy_id: Uuid,
    limit: i64,
) {
    builder.push("SELECT ");
    builder.push(facet);
    // `DISTINCT` on `(ancestor, asset)`: an asset tagged with two leaves under one ancestor must count once for
    // that ancestor, or a rollup exceeds the number of assets that exist and a user sees "Outdoor (7)" over a
    // library of five.
    builder.push(
        "::int AS facet, label AS value, id, n, \
                row_number() OVER (ORDER BY n DESC, label, id) AS rank \
         FROM (SELECT ancestor.id, ancestor.label, count(DISTINCT scoped.id) AS n \
         FROM scoped \
         JOIN asset_tags at ON at.asset_id = scoped.id AND at.state = 'confirmed' \
         JOIN taxonomy_terms tagged ON tagged.id = at.term_id \
         JOIN taxonomy_terms ancestor ON tagged.path <@ ancestor.path \
              AND ancestor.taxonomy_id = tagged.taxonomy_id \
         WHERE tagged.taxonomy_id = ",
    );
    builder.push_bind(taxonomy_id);
    builder.push(" GROUP BY ancestor.id, ancestor.label ORDER BY n DESC, ancestor.label LIMIT ");
    builder.push_bind(limit + 1);
    builder.push(") AS rolled_up");
}

/// One of the built-in facets (Q.15), over `visible`.
///
/// `visible` is aliased `assets` here so the bucket expressions read exactly as `query_sql`'s clause for the
/// same thing: the rail counts with this and then filters with that, so a difference between them is a bucket
/// whose count does not match the result list it produces. A table reference *inside* a bucket expression
/// (`FROM assets att`) still names the table, because `assets` is an alias here and not a CTE name.
fn push_builtin(builder: &mut QueryBuilder<Postgres>, facet: usize, builtin: Builtin) {
    let bucket = match builtin {
        Builtin::Status => "assets.status",
        Builtin::Orientation => {
            "CASE WHEN assets.width IS NULL OR assets.height IS NULL \
                    OR assets.width <= 0 OR assets.height <= 0 THEN NULL \
                  WHEN assets.width > assets.height THEN 'landscape' \
                  WHEN assets.width < assets.height THEN 'portrait' \
                  ELSE 'square' END"
        }
        // `round`, matching `stars:4`'s own rounding. Unrated assets produce NULL and are dropped below,
        // rather than counted as zero stars — nobody rated them, which is not the same as a bad rating.
        Builtin::Rating => {
            "(SELECT round(avg(r.stars))::text FROM asset_ratings r WHERE r.asset_id = assets.id)"
        }
        Builtin::Attachment => {
            "CASE WHEN EXISTS (SELECT 1 FROM assets att \
                                WHERE att.attached_to = assets.id AND att.deleted_at IS NULL) \
                  THEN 'attachment' ELSE NULL END"
        }
    };
    builder.push("SELECT ");
    builder.push(facet);
    builder.push("::int AS facet, value, NULL::uuid AS id, n, row_number() OVER (");
    builder.push(match builtin {
        // Highest first, because a rail of stars reads top-down. The others are ordered by how many, like
        // every other facet in this module.
        Builtin::Rating => "ORDER BY value DESC",
        _ => "ORDER BY n DESC, value",
    });
    builder.push(") AS rank FROM (SELECT ");
    builder.push(bucket);
    builder.push("::text AS value, count(*) AS n FROM visible AS assets WHERE ");
    builder.push(bucket);
    builder.push(" IS NOT NULL GROUP BY 1) AS counted_builtin");
}

/// Trims to the limit and reports whether anything was dropped.
fn finish(key: String, rows: Vec<(String, i64, Option<Uuid>)>, limit: i64) -> Facet {
    let truncated = i64::try_from(rows.len()).unwrap_or(i64::MAX) > limit;
    let buckets = rows
        .into_iter()
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        // A zero count cannot arise — the buckets come from the filtered set — but filtering here makes
        // that explicit rather than a property a reader has to derive from the SQL.
        .filter(|(_, count, _)| *count > 0)
        .map(|(value, count, id)| Bucket { value, id, count })
        .collect();
    Facet {
        key,
        buckets,
        truncated,
    }
}
