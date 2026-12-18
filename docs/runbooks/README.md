# Runbooks

One file per problem you can be paged for. Each has the same shape: **symptoms**, **confirm** (queries and commands
that exist today), **mitigate**, **follow-up**. The `incident` skill in `.claude/skills/incident/` points here.

- [job-queue-backlog.md](job-queue-backlog.md): queue growing, or one tenant holding the workers
- [tantivy-lockbusy-or-corruption.md](tantivy-lockbusy-or-corruption.md): index jobs failing, search results missing
- [worker-oom.md](worker-oom.md): worker killed by the OOM killer
- [restore-from-backup.md](restore-from-backup.md): bringing one tenant back from a dump
- [ai-provider-429.md](ai-provider-429.md): enrichment failing on provider throttling
- [index-volume-full.md](index-volume-full.md): the Tantivy volume is out of space

Conventions: SQL assumes `psql "$DATABASE_URL"`; queries against `dam_global` need nothing else, queries against
a tenant need `SET search_path = t_<slug>, extensions, public;` first. Do not paste API keys or credentials into
tickets. Several fixes below are manual SQL because `damctl` has no command for them yet; each says so.
Branch note: the Tantivy writer fix (`70e0073`, `a24c703`) was on `dev-combined` and not yet on `main` when these were written.
