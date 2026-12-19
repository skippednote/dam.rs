-- Indexes the job claim reads instead of the backlog.
--
-- `jobs_dequeue_idx` was ordered for a FIFO across the whole table, which is not the order the claim takes jobs
-- in: the claim ranks per tenant, so it read every queued row and ranked them with a window function. Measured
-- with the criterion bench over 50 tenants, claiming 4 cost 7.7 ms at 10k queued, 88 ms at 100k and 434 ms at
-- 500k — linear in the backlog, on every claim, from every worker.
--
-- `jobs_ready_idx` leads with the tenant and then follows the ranking order, so a tenant's next job is the first
-- entry of its range: the claim probes it once per tenant and stops. `jobs_background_idx` is the background
-- reserve's order (oldest first, across tenants) for the band the reserve serves. Its `priority >= 50` has to
-- match the literal in the claim (`background_band!` in crates/dam-db/src/jobs.rs); the planner only uses a
-- partial index when the query's predicate implies the index's.
--
-- Not CONCURRENTLY: the migrator runs each file in a transaction. Building these takes a write lock on `jobs`
-- for as long as the build, about a second per few hundred thousand queued rows, since both are partial on
-- `state = 'queued'` and the finished history is not in them.

CREATE INDEX jobs_ready_idx ON jobs (tenant_id, priority, run_after, id)
    WHERE state = 'queued';

CREATE INDEX jobs_background_idx ON jobs (run_after, id)
    WHERE state = 'queued' AND priority >= 50;

-- Nothing reads it now, and every enqueue and claim was paying to maintain it.
DROP INDEX jobs_dequeue_idx;
