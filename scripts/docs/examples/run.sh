#!/usr/bin/env bash
# Starts a server on an empty database and runs the API reference's examples against it:
#
#   DATABASE_URL=postgres://.../empty_db scripts/docs/examples/run.sh [page.md ...]
#
# Needs a built slonbase (target/debug/slonbase, or SLONBASE_BIN) and `npm ci` here.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
: "${DATABASE_URL:?DATABASE_URL must point at an empty database}"
bin="$(realpath "${SLONBASE_BIN:-$here/../../../target/debug/slonbase}")"
port="${DOCS_PORT:-8095}"
base="http://127.0.0.1:$port"
work="$(mktemp -d)"
server=
trap '[ -n "$server" ] && kill "$server" 2>/dev/null; wait 2>/dev/null; rm -rf "$work"' EXIT
args=(--config "$work/slonbase.toml" --storage-path "$work/storage" --backups-path "$work/backups" --hooks-dir "$work/hooks" --projects-path "$work/projects" --migrations-dir "$work/migrations")
"$bin" "${args[@]}" setup --database-url "$DATABASE_URL" --email admin@example.com --password admin-password-1 > "$work/setup.log" 2>&1
"$bin" "${args[@]}" --bind "127.0.0.1:$port" serve > "$work/server.log" 2>&1 &
server=$!
for _ in $(seq 1 150); do curl -sf "$base/api/health" > /dev/null && break; sleep 0.2; done
node "$here/run.mjs" "$base" "$@" || { tail -20 "$work/server.log"; exit 1; }
