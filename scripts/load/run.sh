#!/usr/bin/env bash
# Load-tests damd's read path on a throwaway stack, and prints p50/p95/p99 and requests per second.
#
# Brings up its own Postgres container and its own damd on free ports, seeds TENANTS x ASSETS, runs oha against
# the grid (first and last page), search, the facet rail, asset detail and thumbnail delivery, and tears
# everything down on exit. It never connects to anything it did not start, so it cannot load the dev stack by
# accident: there is deliberately no flag that points it at an existing server.
#
# Usage (from the repository root, inside `mise` so oha, psql and the toolchain are on PATH):
#
#   mise exec -- scripts/load/run.sh
#   TENANTS=8 ASSETS=100000 DURATION=60s CONCURRENCY=64 mise exec -- scripts/load/run.sh
#
# Knobs (environment):
#   TENANTS       tenants to provision                         (default 4)
#   ASSETS        assets seeded per tenant                     (default 10000)
#   DURATION      oha duration per scenario                    (default 30s)
#   CONCURRENCY   total connections per scenario, split across tenants (default 32)
#   PROFILE       cargo profile damd is built with             (default release; `dev` is faster to build
#                 and measures a debug binary, so its numbers are not a baseline)
#   KEEP=1        leave the container and work directory for inspection
#
# See docs/perf/baseline.md for what to record and how to read the numbers.

set -euo pipefail

TENANTS=${TENANTS:-4}
ASSETS=${ASSETS:-10000}
DURATION=${DURATION:-30s}
CONCURRENCY=${CONCURRENCY:-32}
PROFILE=${PROFILE:-release}
KEEP=${KEEP:-0}

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
HERE="$ROOT/scripts/load"
cd "$ROOT"

for tool in docker oha psql jq curl cargo; do
  command -v "$tool" >/dev/null || { echo "missing: $tool (run inside \`mise exec --\`; see docs/perf/baseline.md)" >&2; exit 1; }
done
if (( CONCURRENCY < TENANTS )); then
  echo "CONCURRENCY ($CONCURRENCY) must be at least TENANTS ($TENANTS): each tenant gets its own connections" >&2
  exit 1
fi

WORK=$(mktemp -d "${TMPDIR:-/tmp}/damrs-load.XXXXXX")
PG="damrs-load-$$"
DAMD_PID=""

cleanup() {
  [[ -n "$DAMD_PID" ]] && kill "$DAMD_PID" 2>/dev/null || true
  if [[ "$KEEP" == 1 ]]; then
    echo "kept: container $PG, work directory $WORK" >&2
    return
  fi
  # `-v`: the container's anonymous data volume goes with it. Without it every run leaves gigabytes behind.
  docker rm -fv "$PG" >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
# EXIT alone does not run when the shell is killed, which is how an interrupted run usually ends.
trap cleanup EXIT INT TERM

step() { printf '\n== %s\n' "$*" >&2; }

# ── Postgres ────────────────────────────────────────────────────────────────────────────────────────────
step "starting postgres ($PG)"
# Server defaults apart from the connection limit: the point is to measure damd against an ordinary
# Postgres, and fsync or buffer tuning here would flatter the numbers.
docker run -d --rm --name "$PG" -p 127.0.0.1::5432 \
  -e POSTGRES_USER=damrs -e POSTGRES_PASSWORD=damrs -e POSTGRES_DB=damrs \
  pgvector/pgvector:pg17 postgres -c max_connections=200 >/dev/null
PG_PORT=$(docker port "$PG" 5432/tcp | head -1 | sed 's/.*://')
for _ in $(seq 1 60); do
  docker exec "$PG" pg_isready -U damrs -q && break
  sleep 1
done
# pg_isready answers before recovery finishes on first start; a real query is the readiness that matters.
DB_URL="postgres://damrs:damrs@127.0.0.1:$PG_PORT/damrs"
for _ in $(seq 1 30); do
  psql "$DB_URL" -qAtc 'SELECT 1' >/dev/null 2>&1 && break
  sleep 1
done

# ── damd's configuration ────────────────────────────────────────────────────────────────────────────────
API_PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])' 2>/dev/null \
  || echo $(( 20000 + RANDOM % 20000 )))
API="http://127.0.0.1:$API_PORT"
export DAMRS_DATABASE__URL="$DB_URL"
export DAMRS_SERVER__HOST=127.0.0.1
export DAMRS_SERVER__PORT="$API_PORT"
export DAMRS_SERVER__PUBLIC_URL="$API"
export DAMRS_SEARCH__INDEX_ROOT="$WORK/search"
# Delivery presigns by signing locally, so no object store is contacted on the paths measured here. The
# endpoint is a closed port on purpose: anything that does try to reach storage fails loudly.
export DAMRS_STORAGE__ENDPOINT=http://127.0.0.1:9
export DAMRS_STORAGE__BUCKET=damrs-load
export DAMRS_STORAGE__FORCE_PATH_STYLE=true
export DAMRS_STORAGE__ACCESS_KEY_ID=load
export DAMRS_STORAGE__SECRET_ACCESS_KEY=load
unset DAMRS_CONFIG
export RUST_LOG=${RUST_LOG_LOAD:-damd=warn,dam_api=warn}

# ── build ───────────────────────────────────────────────────────────────────────────────────────────────
step "building damd and damctl ($PROFILE)"
cargo build -q --profile "$PROFILE" -p damd -p damctl
cargo build -q --profile "$PROFILE" -p dam-media --example op_hash
case "$PROFILE" in dev) OUT=debug ;; *) OUT="$PROFILE" ;; esac
BIN="${CARGO_TARGET_DIR:-$ROOT/target}/$OUT"
read -r THUMB_NAME THUMB_ROLE THUMB_OP_HASH < <("$BIN/examples/op_hash" | awk -F'\t' '$2 == "thumbnail"')

# ── tenants ─────────────────────────────────────────────────────────────────────────────────────────────
step "provisioning $TENANTS tenants x $ASSETS assets"
"$BIN/damctl" migrate >/dev/null
KEYS=()
for i in $(seq 1 "$TENANTS"); do
  slug="load$i"
  "$BIN/damctl" provision-tenant --slug "$slug" --name "Load $i" >/dev/null
  KEYS+=("$("$BIN/damctl" issue-key --tenant "$slug" --email "load@example.com" --admin)")
  psql "$DB_URL" -q -v schema="t_$slug" -v assets="$ASSETS" \
    -v thumb_name="$THUMB_NAME" -v thumb_role="$THUMB_ROLE" -v thumb_op_hash="$THUMB_OP_HASH" \
    -f "$HERE/seed.sql" >/dev/null
  "$BIN/damctl" reindex --tenant "$slug" >/dev/null
done

# ── damd ────────────────────────────────────────────────────────────────────────────────────────────────
step "starting damd on $API"
"$BIN/damd" >"$WORK/damd.log" 2>&1 &
DAMD_PID=$!
for _ in $(seq 1 60); do
  curl -fsS "$API/health" >/dev/null 2>&1 && break
  kill -0 "$DAMD_PID" 2>/dev/null || { echo "damd exited; log:" >&2; cat "$WORK/damd.log" >&2; exit 1; }
  sleep 1
done

# ── targets ─────────────────────────────────────────────────────────────────────────────────────────────
# Per tenant: a file of detail URLs over random assets, and thumbnail URLs as the grid hands them out (from
# the first few pages, so they span the library rather than one tile).
: >"$WORK/thumbs.txt"
for i in $(seq 1 "$TENANTS"); do
  psql "$DB_URL" -qAt -c "SELECT '$API/assets/' || id FROM t_load$i.assets ORDER BY random() LIMIT 1000" \
    >"$WORK/detail-$i.txt"
  for offset in 0 60 120 180; do
    curl -fsS -H "Authorization: Bearer ${KEYS[$((i - 1))]}" "$API/assets?limit=60&offset=$offset" \
      | jq -r '.items[].thumbnail_url // empty' >>"$WORK/thumbs.txt"
  done
done
if [[ ! -s "$WORK/thumbs.txt" ]]; then
  echo "the grid returned no thumbnail URLs; the seeded op hash ($THUMB_OP_HASH) is not the one delivery resolves" >&2
  exit 1
fi

# ── load ────────────────────────────────────────────────────────────────────────────────────────────────
# One oha per tenant, run together, because a key is tenant-scoped and oha sends one set of headers. Running
# them at once keeps the tenant mix: the pool switching search_path between tenants is part of what is
# measured. Thumbnails need no key, so that scenario is one oha over every tenant's URLs.
PER_TENANT=$(( CONCURRENCY / TENANTS ))

# Runs one scenario. Args: name, then either `--each <url, or @file, with %i for the tenant number>` or
# `--public <file>`.
scenario() {
  local name=$1 mode=$2 target=$3
  local pids=()
  step "$name ($DURATION, $CONCURRENCY connections)"
  if [[ "$mode" == --public ]]; then
    oha --no-tui --output-format json -z "$DURATION" -c "$CONCURRENCY" --redirect 0 \
      --urls-from-file "$target" >"$WORK/$name-public.json" &
    pids+=($!)
  else
    for i in $(seq 1 "$TENANTS"); do
      local t=${target//%i/$i} args=()
      if [[ "$t" == @* ]]; then args=(--urls-from-file "${t#@}"); else args=("$t"); fi
      oha --no-tui --output-format json -z "$DURATION" -c "$PER_TENANT" --redirect 0 \
        -H "Authorization: Bearer ${KEYS[$((i - 1))]}" "${args[@]}" >"$WORK/$name-$i.json" &
      pids+=($!)
    done
  fi
  for pid in "${pids[@]}"; do wait "$pid"; done
}

# The last page as well as the first, because the grid's cost grows with the offset (OFFSET walks every row
# before it), and the facet rail the grid loads beside every page.
DEEP=$(( ASSETS > 60 ? ASSETS - 60 : 0 ))
scenario grid --each "$API/assets?limit=60"
scenario deep_page --each "$API/assets?limit=60&offset=$DEEP"
scenario search --each "$API/search?q=harbour&limit=60"
scenario facets --each "$API/search/facets?q="
scenario detail --each "@$WORK/detail-%i.txt"
scenario thumbnail --public "$WORK/thumbs.txt"

# ── report ──────────────────────────────────────────────────────────────────────────────────────────────
# RPS is summed across a scenario's oha processes. Percentiles are the worst process's, because separate
# histograms cannot be merged exactly and an upper bound is the honest summary of several. "ok" is the share of
# responses that were 2xx, or 302 for thumbnails (a redirect to the presigned URL is the success there).
printf '\n%-10s %10s %9s %9s %9s %8s\n' scenario rps p50_ms p95_ms p99_ms ok
for name in grid deep_page search facets detail thumbnail; do
  jq -rs --arg name "$name" '
    def ms(x): (x // 0) * 1000;
    {
      rps: (map(.summary.requestsPerSec // 0) | add),
      p50: (map(ms(.latencyPercentiles.p50)) | max),
      p95: (map(ms(.latencyPercentiles.p95)) | max),
      p99: (map(ms(.latencyPercentiles.p99)) | max),
      total: (map(.statusCodeDistribution // {} | to_entries | map(.value) | add // 0) | add),
      good: (map(.statusCodeDistribution // {} | to_entries
                 | map(select(.key | test("^2|^302$")) | .value) | add // 0) | add)
    }
    | [$name, (.rps | floor), (.p50 * 10 | round / 10), (.p95 * 10 | round / 10), (.p99 * 10 | round / 10),
       (if .total > 0 then ((.good / .total * 1000 | round) / 10 | tostring) + "%" else "-" end)]
    | @tsv' "$WORK/$name"-*.json \
  | awk -F'\t' '{ printf "%-10s %10s %9s %9s %9s %8s\n", $1, $2, $3, $4, $5, $6 }'
done
printf '\n%s tenants x %s assets, %s per scenario, %s connections, damd built with --profile %s\n' \
  "$TENANTS" "$ASSETS" "$DURATION" "$CONCURRENCY" "$PROFILE"
