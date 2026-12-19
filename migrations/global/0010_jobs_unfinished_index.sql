-- The index `/metrics` reads queue depth from.
--
-- The gauge used to be `SELECT kind, state, count(*) FROM jobs GROUP BY kind, state`: a sequential scan of the
-- whole table on every scrape. Finished jobs are nearly all of that table and nothing deletes them, so the
-- scrape cost grew with every job ever run, from every API replica, every scrape interval.
--
-- `jobs::depth` now counts everything except `succeeded`, and this holds exactly those rows with the three
-- columns it reads, so the count is an index-only scan over the unfinished work (plus whatever `dead` and
-- `cancelled` rows are retained). Measured on 615k unfinished among 2.1M jobs: 41 ms against 76-160 ms for the
-- full scan, and the gap widens with the history while this side stays with the backlog.
--
-- Its cost is an index entry per enqueue and per state change before a job finishes; a job leaves the index
-- when it succeeds.
--
-- Not CONCURRENTLY: the migrator runs each file in a transaction. The build reads the table once under a write
-- lock, so on a large history it is worth running in a quiet window.
--
-- Numbered 0010 because 0008 and 0009 are in flight on other branches (the claim's indexes and the retention
-- prune's); the migrator applies a lower number that arrives later, so the order they merge in does not matter.

CREATE INDEX jobs_unfinished_idx ON jobs (state, kind, run_after)
    WHERE state <> 'succeeded';
