//! What indexing costs: documents into a fresh tenant index, through the pool's writer.
//!
//! Two shapes, because the gap between them is the point. `one_commit` adds N documents and commits once,
//! which is what a reindex does and what a batched index job would do. `commit_per_document` commits after
//! every add, which is what the worker's incremental path does today (one index job per asset). The audit
//! put that at tens of documents a second for a tenant, against thousands batched.
//!
//! Each iteration gets an empty index in a new temporary directory, created outside the timed section, so
//! no run inherits the segments of the one before.
//!
//! ```sh
//! cargo bench -p dam-search --bench index -- --save-baseline main   # on main
//! cargo bench -p dam-search --bench index -- --baseline main        # on the branch
//! ```

#![allow(clippy::expect_used, clippy::unwrap_used)]

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use dam_core::TenantSlug;
use dam_core::fields::{Constraints, FieldDef, FieldKind};
use dam_search::{AssetDocument, IndexPool, IndexSchema, PoolConfig};
use serde_json::json;
use std::sync::Arc;
use uuid::Uuid;

/// Documents per `one_commit` iteration.
const BATCHES: &[usize] = &[1_000, 10_000];

/// Documents per `commit_per_document` iteration. Small, because each commit is a segment flush and costs
/// about as much as indexing a thousand documents in one.
const SINGLES: usize = 20;

fn def(key: &str, kind: FieldKind, multivalued: bool) -> FieldDef {
    FieldDef {
        key: key.to_owned(),
        kind,
        taxonomy_id: None,
        multivalued,
        required: false,
        read_only: false,
        ai_writable: false,
        facetable: !matches!(kind, FieldKind::Textarea),
        constraints: Constraints::default(),
    }
}

/// A schema shaped like a real tenant's: a few facets, some free text, a multivalued keyword list.
fn schema() -> IndexSchema {
    IndexSchema::new(vec![
        def("title", FieldKind::Text, false),
        def("description", FieldKind::Textarea, false),
        def("brand", FieldKind::Select, false),
        def("keywords", FieldKind::MultiSelect, true),
    ])
}

/// One asset as the worker would index it: a camera filename, metadata in every field, two groups.
fn document(i: usize, groups: &[Uuid; 2]) -> AssetDocument {
    let brand = ["acme", "globex", "initech"][i % 3];
    let keyword = ["gull", "net", "rope"][i % 3];
    let values = json!({
        "title": format!("Harbour at dusk, take {i}"),
        "description": "Fishing boats moored along the north quay with gulls over the breakwater, \
                        shot from the lighthouse steps as the lamps came on.",
        "brand": brand,
        "keywords": ["harbour", "boat", "quay", keyword],
    });
    AssetDocument {
        asset_id: Uuid::from_u128(i as u128 + 1),
        filename: format!("DSC_{i:05}.jpg"),
        deleted: false,
        group_ids: groups.to_vec(),
        values: values.as_object().cloned().unwrap_or_default(),
    }
}

/// An empty index for one tenant, and its writer. The directory is returned so it outlives the iteration.
fn fresh(
    runtime: &tokio::runtime::Runtime,
    schema: &IndexSchema,
) -> (
    tempfile::TempDir,
    IndexPool,
    Arc<tokio::sync::Mutex<tantivy::IndexWriter>>,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = IndexPool::new(PoolConfig::new(dir.path()));
    let tenant = TenantSlug::new("bench").expect("slug");
    let writer = runtime
        .block_on(pool.writer(&tenant, schema))
        .expect("writer");
    (dir, pool, writer)
}

fn indexing(c: &mut Criterion) {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let schema = schema();
    let groups = [Uuid::from_u128(0xa), Uuid::from_u128(0xb)];

    let mut group = c.benchmark_group("index");
    group.sample_size(10);

    for &n in BATCHES {
        let documents: Vec<AssetDocument> = (0..n).map(|i| document(i, &groups)).collect();
        group.throughput(Throughput::Elements(n as u64));
        group.bench_with_input(BenchmarkId::new("one_commit", n), &documents, |b, docs| {
            b.iter_batched(
                || fresh(&runtime, &schema),
                |(dir, pool, writer)| {
                    runtime.block_on(async {
                        let mut writer = writer.lock().await;
                        for doc in docs {
                            writer.add_document(doc.to_tantivy(&schema)).expect("add");
                        }
                        writer.commit().expect("commit");
                    });
                    // Returned, so dropping the index and deleting its directory is not timed.
                    (dir, pool, writer)
                },
                BatchSize::PerIteration,
            );
        });
    }

    let documents: Vec<AssetDocument> = (0..SINGLES).map(|i| document(i, &groups)).collect();
    group.throughput(Throughput::Elements(SINGLES as u64));
    // Seconds an iteration, so ten samples need more than criterion's default five-second window.
    group.measurement_time(std::time::Duration::from_secs(30));
    group.bench_with_input(
        BenchmarkId::new("commit_per_document", SINGLES),
        &documents,
        |b, docs| {
            b.iter_batched(
                || fresh(&runtime, &schema),
                |(dir, pool, writer)| {
                    runtime.block_on(async {
                        let mut writer = writer.lock().await;
                        for doc in docs {
                            writer.add_document(doc.to_tantivy(&schema)).expect("add");
                            writer.commit().expect("commit");
                        }
                    });
                    (dir, pool, writer)
                },
                BatchSize::PerIteration,
            );
        },
    );
    group.finish();
}

criterion_group!(benches, indexing);
criterion_main!(benches);
