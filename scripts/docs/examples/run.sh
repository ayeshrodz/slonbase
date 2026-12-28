#!/usr/bin/env bash
# Starts a server on an empty database and runs the API reference's examples against it:
#
#   DATABASE_URL=postgres://.../empty_db scripts/docs/examples/run.sh [page.md ...]
#
# Needs a built slonbase (target/debug/slonbase, or SLONBASE_BIN), `npm ci` here and, for the Python
# examples, a python3 (or PYTHON) with `pip install --require-hashes -r requirements.txt`.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
: "${DATABASE_URL:?DATABASE_URL must point at an empty database}"
bin="$(realpath "${SLONBASE_BIN:-$here/../../../target/debug/slonbase}")"
port="${DOCS_PORT:-8095}"
base="http://127.0.0.1:$port"
work="$(mktemp -d)"
server=
trap 'kill $server 2>/dev/null || true; wait 2>/dev/null || true; rm -rf "$work"' EXIT
args=(--config "$work/slonbase.toml" --storage-path "$work/storage" --backups-path "$work/backups" --hooks-dir "$work/hooks" --projects-path "$work/projects" --migrations-dir "$work/migrations")
"$bin" "${args[@]}" setup --database-url "$DATABASE_URL" --email admin@example.com --password admin-password-1 > "$work/setup.log" 2>&1
# the examples delete data: never another server that already answers there
if curl -s -o /dev/null "$base"; then echo "something already listens on port $port: set DOCS_PORT" >&2; exit 1; fi
"$bin" "${args[@]}" --bind "127.0.0.1:$port" serve > "$work/server.log" 2>&1 &
server=$!
for _ in $(seq 1 150); do curl -sf "$base/api/health" > /dev/null && break; sleep 0.2; done
if ! kill -0 "$server" 2>/dev/null || ! curl -sf "$base/api/health" > /dev/null; then echo "the server did not start" >&2; tail -20 "$work/server.log" >&2; exit 1; fi
node "$here/run.mjs" "$base" "$@" || { tail -20 "$work/server.log"; exit 1; }
