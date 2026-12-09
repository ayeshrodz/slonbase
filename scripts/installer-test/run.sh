#!/bin/sh
# Runs site/install.sh in a clean container and checks the cases that used to go wrong:
#
#   A. the package can't be installed: nothing is created in PostgreSQL;
#   B. setup fails after the role exists: a rerun reuses the role and its saved password;
#   C. a rerun on an installed system only upgrades the package and keeps the configuration;
#   and the installed service starts and answers /api/health, as the slonbase user.
#
#   scripts/installer-test/run.sh <image> <package v1> <package v2>
#   scripts/installer-test/run.sh ubuntu:24.04 dist/old.deb dist/new.deb
#
# Needs Docker. Containers have no systemd, so on dnf images PostgreSQL is started here (a real
# server's systemd does that); on apt images the installer starts it with `service`.
set -eu

image=${1:?usage: run.sh <image> <package v1> <package v2>}
v1=${2:?package v1}
v2=${3:?package v2}
root=$(cd "$(dirname "$0")/../.." && pwd)

docker run --rm -i -v "$root:/src:ro" -v "$(cd "$(dirname "$v1")" && pwd):/pkg:ro" \
    -e V1="/pkg/$(basename "$v1")" -e V2="/pkg/$(basename "$v2")" "$image" sh -eu <<'INNER'
step() { printf '\n######## %s\n' "$*"; }
fail() { printf '\nFAIL: %s\n' "$*" >&2; exit 1; }
installer() { sh /src/site/install.sh; }

# container images leave out /usr/share/doc to save space; a server keeps it, and the package's
# license files live there
if [ -d /etc/dpkg/dpkg.cfg.d ]; then
    sed -i '/usr\/share\/doc/d' /etc/dpkg/dpkg.cfg.d/* 2>/dev/null || true
fi
if [ -f /etc/dnf/dnf.conf ]; then
    sed -i '/^tsflags=nodocs/d' /etc/dnf/dnf.conf
fi

if command -v apt-get >/dev/null 2>&1; then
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -q >/dev/null && apt-get install -y -q curl ca-certificates >/dev/null
    # a distribution whose PostgreSQL is older than 15 (Ubuntu 22.04): the installer stops before
    # it installs anything, and there is nothing more to run here
    candidate=$(LC_ALL=C apt-cache policy postgresql | sed -n 's/^ *Candidate: *\([0-9]*\).*/\1/p')
    if [ "${candidate:-0}" -lt 15 ]; then
        step "A00. this system's PostgreSQL is $candidate: the installer installs nothing"
        if SLONBASE_PACKAGE="$V1" SLONBASE_EMAIL=a@example.com installer >/tmp/a00.log 2>&1; then
            cat /tmp/a00.log; fail "the installer went on with PostgreSQL $candidate"
        fi
        grep -q "older than 15" /tmp/a00.log || { cat /tmp/a00.log; fail "no explanation"; }
        if dpkg -l postgresql slonbase 2>/dev/null | grep -q '^ii'; then
            fail "something was installed: $(dpkg -l postgresql slonbase | grep '^ii')"
        fi
        echo "ok: refused, nothing installed"
        exit 0
    fi
    psql_as() { su postgres -s /bin/sh -c "psql -X -qtA -c \"$1\""; }
else
    dnf install -y -q curl util-linux >/dev/null
    # with a database of its own given, the package's recommended server isn't installed with it
    step "A0. an external database: no PostgreSQL server comes with the package"
    SLONBASE_PACKAGE="$V1" SLONBASE_DATABASE_URL=postgres://u:p@127.0.0.1:1/x \
        SLONBASE_EMAIL=a@example.com SLONBASE_PASSWORD=a-password-1 installer >/tmp/a0.log 2>&1 || true
    command -v slonbase >/dev/null 2>&1 || { cat /tmp/a0.log; fail "the package wasn't installed"; }
    if rpm -q postgresql-server >/dev/null 2>&1; then fail "postgresql-server came with the package"; fi
    dnf remove -y -q slonbase >/dev/null
    echo "ok: no server installed"
    dnf install -y -q postgresql-server >/dev/null
    # Red Hat's defaults: peer on the socket, ident (no password) on localhost TCP
    su postgres -s /bin/sh -c 'initdb -D /var/lib/pgsql/data --auth-local=peer --auth-host=ident >/dev/null'
    # systemd-tmpfiles creates the socket directory at boot; there is no boot here
    mkdir -p /run/postgresql && chown postgres:postgres /run/postgresql
    su postgres -s /bin/sh -c 'pg_ctl -D /var/lib/pgsql/data -l /tmp/pg.log -w start >/dev/null' \
        || { cat /tmp/pg.log; fail "PostgreSQL didn't start"; }
    psql_as() { su postgres -s /bin/sh -c "psql -X -qtA -c \"$1\""; }
fi
export SLONBASE_DB_USER=itest SLONBASE_DB_NAME=itest

step "A. the package can't be installed"
if SLONBASE_PACKAGE=/nonexistent.pkg SLONBASE_EMAIL=a@example.com installer >/tmp/a.log 2>&1; then
    fail "the installer succeeded without a package"
fi
# PostgreSQL may not even be installed yet (the package comes first): then nothing was created
if command -v psql >/dev/null 2>&1 && [ "$(psql_as "SELECT count(*) FROM pg_roles WHERE rolname = 'itest'" 2>/dev/null || echo 0)" != 0 ]; then
    fail "a role was created although the package failed"
fi
[ ! -e /var/lib/slonbase-install/install.env ] || fail "a state file was written although the package failed"
echo "ok: nothing created"

step "B1. setup fails after the role exists"
: >/tmp/cmdlines
( while :; do cat /proc/[0-9]*/cmdline 2>/dev/null | tr '\0' ' ' >>/tmp/cmdlines; done ) &
watcher=$!
# the watcher must catch a command line that holds a secret, or "none found" means nothing
sh -c 'sleep 2' canary-secret-value &
wait $!
grep -q 'canary-secret-value' /tmp/cmdlines || { kill "$watcher" 2>/dev/null; fail "the process watcher can't see command lines"; }
if SLONBASE_PACKAGE="$V1" SLONBASE_EMAIL=not-an-email installer >/tmp/b1.log 2>&1; then
    kill "$watcher" 2>/dev/null; cat /tmp/b1.log; fail "setup with an invalid email succeeded"
fi
kill "$watcher" 2>/dev/null || true
# the generated role password is saved privately in the state file; it must not be on a command line
pw=$(sed -n 's/^DB_PASSWORD=//p' /var/lib/slonbase-install/install.env)
[ -n "$pw" ] || fail "no saved role password to look for"
if grep -qF "$pw" /tmp/cmdlines; then fail "the role's password was on a command line"; fi
[ "$(psql_as "SELECT count(*) FROM pg_roles WHERE rolname = 'itest'")" = 1 ] || { cat /tmp/b1.log; fail "the role wasn't created"; }
[ "$(stat -c %a /var/lib/slonbase-install/install.env)" = 600 ] || fail "the state file isn't private"
echo "ok: role kept, password saved privately"

step "B2. the rerun reuses the role"
# watch every process's command line while the installer runs: no password may appear in one
: >/tmp/cmdlines
( while :; do cat /proc/[0-9]*/cmdline 2>/dev/null | tr '\0' ' ' >>/tmp/cmdlines; done ) &
watcher=$!
SLONBASE_PACKAGE="$V1" SLONBASE_EMAIL=owner@example.com SLONBASE_PASSWORD=owner-password-1 installer >/tmp/b2.log 2>&1 \
    || { kill "$watcher" 2>/dev/null; cat /tmp/b2.log; fail "the rerun failed"; }
kill "$watcher" 2>/dev/null || true
grep -q 'slonbase setup' /tmp/cmdlines || fail "the process watcher never saw slonbase setup, so the check below proves nothing"
if grep -q 'owner-password-1' /tmp/cmdlines; then fail "the superuser password was on a command line"; fi
if grep -q 'postgres://itest' /tmp/cmdlines; then fail "the database URL was on a command line"; fi
grep -q "Continuing an earlier install" /tmp/b2.log || fail "the rerun didn't reuse the saved password"
[ ! -e /var/lib/slonbase-install ] || fail "the state folder outlived setup"
grep -q '^url' /etc/slonbase/config.toml || fail "no database in the configuration"
echo "ok: installed"

serve_check() {
    su slonbase -s /bin/sh -c 'slonbase serve --config /etc/slonbase/config.toml >/tmp/serve.log 2>&1 &'
    i=0
    until curl -fsS http://127.0.0.1:8090/api/health >/dev/null 2>&1; do
        i=$((i + 1)); [ "$i" -lt 60 ] || { cat /tmp/serve.log; fail "slonbase didn't answer"; }
        sleep 1
    done
    curl -fsS -X POST http://127.0.0.1:8090/api/collections/_superusers/auth-with-password \
        -H 'content-type: application/json' \
        -d '{"identity":"owner@example.com","password":"owner-password-1"}' | grep -q '"token"' \
        || fail "the superuser can't sign in"
    pkill -f 'slonbase serve' || true
    sleep 1
}
step "the service starts as the slonbase user"
[ "$(stat -c %U /etc/slonbase/config.toml)" = slonbase ] || fail "the configuration isn't the service's"
serve_check
echo "ok: health and sign-in"

step "C. a rerun upgrades the package and keeps the configuration"
before=$(sha256sum /etc/slonbase/config.toml)
SLONBASE_PACKAGE="$V2" installer >/tmp/c.log 2>&1 || { cat /tmp/c.log; fail "the upgrade failed"; }
grep -q "already set up" /tmp/c.log || fail "the rerun didn't see the existing install"
[ "$(sha256sum /etc/slonbase/config.toml)" = "$before" ] || fail "the configuration changed"
for f in LICENSE NOTICE THIRD-PARTY-LICENSES.md; do
    [ -s "/usr/share/doc/slonbase/$f" ] || fail "/usr/share/doc/slonbase/$f is missing"
done
serve_check
echo "ok: upgraded, configuration kept, data still there"

step "D. the post-install script leaves a symlinked configuration alone"
[ "$(stat -c %a /etc/slonbase/config.toml)" = 600 ] || fail "the configuration isn't mode 0600"
decoy=/root/decoy.conf
printf 'x\n' >"$decoy"; chown root:root "$decoy"; chmod 0644 "$decoy"
mv /etc/slonbase/config.toml /etc/slonbase/config.real
ln -s "$decoy" /etc/slonbase/config.toml
sh /src/packaging/scripts/postinstall.sh >/tmp/d.log 2>&1 || { cat /tmp/d.log; fail "the post-install script failed"; }
[ "$(stat -c '%U:%a' "$decoy")" = root:644 ] || fail "the post-install script changed the symlink's target"
rm -f /etc/slonbase/config.toml; mv /etc/slonbase/config.real /etc/slonbase/config.toml
echo "ok: a link is skipped"

printf '\nall installer checks passed on %s\n' "$(. /etc/os-release && echo "$PRETTY_NAME")"
INNER
