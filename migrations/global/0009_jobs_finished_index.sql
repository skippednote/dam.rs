-- The index the retention prune (`jobs::prune_finished`) finds old finished jobs by.
--
-- Nothing ever deleted a finished job, so `jobs` was mostly history: every index on it, every vacuum and every
-- query that steps over finished rows paid for all of it. The worker now deletes succeeded and cancelled jobs a
-- week after they finish and dead ones after thirty days (`jobs.keep_succeeded_days`, `jobs.keep_dead_days`),
-- a thousand at a time.
--
-- Each batch is `state IN (...) AND finished_at < cutoff LIMIT 1000`, a range scan here that stops at the batch.
-- Without it every batch would read the table to find its thousand rows. Partial on the finished states, so
-- queued and running jobs, the hot rows, are not in it: a job enters this index once, when it finishes.
--
-- Not CONCURRENTLY: the migrator runs each file in a transaction. The build reads the table once under a write
-- lock, so on a large history it is worth running in a quiet window.
--
-- Numbered 0009 because 0008 (the claim's indexes) and 0010 (the queue-depth index) are in flight on other
-- branches; the migrator applies a lower number that arrives later, so the order they merge in does not matter.

CREATE INDEX jobs_finished_idx ON jobs (state, finished_at)
    WHERE state IN ('succeeded', 'cancelled', 'dead');
