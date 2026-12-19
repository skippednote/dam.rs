-- Seeds one provisioned tenant with :assets assets for a load test.
--
--   psql "$URL" -v schema=t_load1 -v assets=10000 \
--        -v thumb_name=thumb-256 -v thumb_role=thumbnail -v thumb_op_hash=<hash> -f seed.sql
--
-- Set-based, never through the API: a library of uploads would be hours of pipeline for rows whose only job is
-- to exist. Each asset gets what a derived image has (metadata, a placement for its original, a thumbnail)
-- because the grid joins all three, and a library without them is cheaper to page than any real one. Half the
-- filenames start `harbour-` so a search for `harbour` fills a page with room to spare.
--
-- The thumbnail's name, role and op hash come from `cargo run -p dam-media --example op_hash`: the delivery
-- path finds a thumbnail by that hash, so a stale one here seeds thumbnails nothing serves.

\set ON_ERROR_STOP on
SET search_path TO :"schema", dam_global, extensions, public;

BEGIN;

INSERT INTO field_defs (id, key, label, kind, multivalued, facetable, display_order)
VALUES (gen_random_uuid(), 'brand', 'Brand', 'select', false, true, 1),
       (gen_random_uuid(), 'subject', 'Subject', 'multiselect', true, true, 2)
ON CONFLICT DO NOTHING;

INSERT INTO assets (id, content_hash, filename, mime, bytes, width, height, version_group_id, created_at)
SELECT id, encode(sha256(convert_to(id::text, 'UTF8')), 'hex'),
       CASE WHEN i % 2 = 0 THEN 'harbour-' ELSE 'street-' END || i || '.jpg',
       'image/jpeg', 2000000 + i, 4000, 3000, id,
       now() - make_interval(secs => i)
FROM (SELECT i, gen_random_uuid() AS id FROM generate_series(1, :assets) AS i) AS s;

INSERT INTO asset_metadata (asset_id, values)
SELECT id, jsonb_build_object(
         'brand', (ARRAY['acme', 'globex', 'initech'])[(1 + bytes % 3)::int],
         'subject', jsonb_build_array((ARRAY['boat', 'quay', 'gull', 'net'])[(1 + bytes % 4)::int]))
FROM assets
ON CONFLICT (asset_id) DO NOTHING;

INSERT INTO object_placements (object_key, pool_id, asset_id, size_bytes, checksum)
SELECT 'load/o/' || content_hash, '00000000-0000-0000-0000-00000000000a', id, bytes, content_hash
FROM assets
ON CONFLICT DO NOTHING;

INSERT INTO derivatives (id, asset_id, role, profile, op_hash, object_key, mime, bytes)
SELECT gen_random_uuid(), id, :'thumb_role', :'thumb_name', :'thumb_op_hash',
       'load/t/' || content_hash, 'image/webp', 9000
FROM assets
ON CONFLICT DO NOTHING;

COMMIT;

-- Statistics, so the planner sees the library it would in production rather than an empty-table guess.
ANALYZE;
