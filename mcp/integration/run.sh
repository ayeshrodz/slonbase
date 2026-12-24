#!/usr/bin/env bash
# All writes, including a backup restore, target a new isolated Compose project.
set -euo pipefail
cd "$(dirname "$0")/.."
POSTGRES_PASSWORD=$(openssl rand -hex 24)
SLONBASE_SUPERUSER_PASSWORD=$(openssl rand -hex 24)
COMPOSE_PROJECT_NAME=slonmcp$(openssl rand -hex 6)
export POSTGRES_PASSWORD SLONBASE_SUPERUSER_PASSWORD COMPOSE_PROJECT_NAME
export SLONBASE_SUPERUSER_EMAIL=mcp@example.org
stack() { docker compose -f integration/compose.yaml "$@"; }
trap 'stack down -v' EXIT
stack up -d --wait postgres s3mock
stack run --rm --no-deps -e SLONBASE_SUPERUSER_PASSWORD -e SLONBASE_SUPERUSER_EMAIL slonbase setup >/dev/null
stack up -d --wait slonbase mail
node integration/live.js "$@"
