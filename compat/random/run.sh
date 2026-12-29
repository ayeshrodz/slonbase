#!/usr/bin/env bash
# Starts slonbase on a fresh data store and sends it random input (random.mjs).
#
#   compat/random/run.sh     needs DATABASE_URL (an empty database) and a built
#                            target/debug/slonbase (or SLONBASE_BIN)
#
# RANDOM_REQUESTS (default 20000) sets how much is sent, RANDOM_SEED what.
set -euo pipefail
cd "$(dirname "$0")"
export COMPAT_EMAIL="${COMPAT_EMAIL:-admin@example.com}"
export COMPAT_PASSWORD="${COMPAT_PASSWORD:-admin-password-1}"
url="http://127.0.0.1:${SB_PORT:-8093}"
# a server left on the port would answer in place of the fresh one
if curl -s -o /dev/null "$url/api/health"; then echo "something already listens at $url" >&2; exit 1; fi
# a new folder each time, kept for its logs
work="$(mktemp -d "${TMPDIR:-/tmp}/slonbase-random.XXXXXX")"
echo "data and logs: $work"

sb="${SLONBASE_BIN:-../../target/debug/slonbase}"
: "${DATABASE_URL:?DATABASE_URL must point at an empty database}"
common=(--config "$work/slonbase.toml" --storage-path "$work/storage" --backups-path "$work/backups" --hooks-dir "$work/hooks")
"$sb" "${common[@]}" setup --database-url "$DATABASE_URL" --email "$COMPAT_EMAIL" --password "$COMPAT_PASSWORD" > "$work/setup.log" 2>&1
"$sb" "${common[@]}" --bind "${url#http://}" --sql-console serve > "$work/server.log" 2>&1 &
pid=$!
trap 'kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true' EXIT
for _ in $(seq 1 100); do curl -sf "$url/api/health" > /dev/null && break; sleep 0.2; done
curl -sf "$url/api/health" > /dev/null || { echo "slonbase didn't start" >&2; tail -20 "$work/server.log" >&2; exit 1; }

status=0
node random.mjs "$url" || status=$?
if grep -q "panicked at" "$work/server.log"; then
  echo "the server panicked:" >&2
  grep -A3 "panicked at" "$work/server.log" | head -20 >&2
  status=1
fi
[ "$status" = 0 ] || { echo "--- server log"; grep -E "ERROR" "$work/server.log" | tail -20; }
exit "$status"
