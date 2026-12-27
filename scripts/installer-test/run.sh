#!/bin/sh
# Runs site/install.sh in a clean container and checks the cases that used to go wrong:
#
#   A. the package can't be installed: nothing is created in PostgreSQL;
#   B. setup fails after the role exists: a rerun reuses the role and its saved password;
#   C. a rerun on an installed system only upgrades the package and keeps the configuration, and
#      a package download that fails is retried (other failures aren't);
#   on dnf, a system without PostgreSQL gets the server through the package's recommendation, with
#   its data folder set up; on a system whose PostgreSQL is older than 15, nothing is installed;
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
    # an older server must not come in through the package's recommendation either
    dpkg-deb -f "$V1" Recommends | grep -q 'postgresql (>= 15)' \
        || fail "the package recommends: $(dpkg-deb -f "$V1" Recommends)"
    # a distribution whose PostgreSQL is older than 15 (Ubuntu 22.04): the installer stops before
    # it installs anything, and there is nothing more to run here
    # read as the installer reads it (pg_candidate): without an epoch ("1:16+257" is 16)
    candidate=$(LC_ALL=C apt-cache policy postgresql | sed -n 's/^ *Candidate: *//p')
    candidate=${candidate#*:}
    candidate=${candidate%%[!0-9]*}
    if [ "${candidate:-0}" -lt 15 ]; then
        step "A00. this system's PostgreSQL is $candidate: the installer installs nothing"
        if SLONBASE_PACKAGE="$V1" SLONBASE_EMAIL=a@example.com installer >/tmp/a00.log 2>&1; then
            cat /tmp/a00.log; fail "the installer went on with PostgreSQL $candidate"
        fi
        grep -q "slonbase needs 15 or newer. Nothing was installed" /tmp/a00.log || { cat /tmp/a00.log; fail "no explanation"; }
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

    step "A1. no PostgreSQL yet: the package's recommendation brings one, and its data folder is set up"
    rpm -qp --recommends "$V1" | grep -q 'postgresql-server >= 15' \
        || fail "the package recommends: $(rpm -qp --recommends "$V1")"
    # there is no systemd here: `service postgresql start` does what the unit would (the
    # installer's start_service falls back to it). systemd-tmpfiles makes the socket folder at boot
    cat >/usr/local/bin/service <<'SERVICE'
#!/bin/sh
[ "$1 $2" = "postgresql start" ] || exit 0
mkdir -p /run/postgresql && chown postgres:postgres /run/postgresql
su postgres -s /bin/sh -c 'pg_ctl -D /var/lib/pgsql/data -l /tmp/pg.log -w start' >/dev/null
SERVICE
    # and postgresql-setup asks systemd where the data folder of Fedora's unit is
    cat >/usr/local/bin/systemctl <<'SYSTEMCTL'
#!/bin/sh
case "$*" in
    *"-p Environment postgresql.service") echo "Environment=PGDATA=/var/lib/pgsql/data" ;;
    *"-p EnvironmentFiles postgresql.service") echo "EnvironmentFiles=" ;;
    *"-p NeedDaemonReload postgresql.service") echo "NeedDaemonReload=no" ;;
esac
SYSTEMCTL
    chmod 755 /usr/local/bin/service /usr/local/bin/systemctl
    # no email: the installer stops before setup, with the role and database made
    SLONBASE_PACKAGE="$V1" installer >/tmp/a1.log 2>&1 || { cat /tmp/a1.log; cat /tmp/pg.log 2>/dev/null; fail "the install failed"; }
    grep -q 'Checking the PostgreSQL this system would install' /tmp/a1.log \
        || { cat /tmp/a1.log; fail "the installer didn't check the version it would install"; }
    rm /usr/local/bin/systemctl
    installed=$(rpm -q --qf '%{VERSION}' postgresql-server) || fail "no server came with the package"
    candidate=${installed%%.*}
    [ "$candidate" -ge 15 ] || fail "PostgreSQL $installed came with the package"
    [ -s /var/lib/pgsql/data/PG_VERSION ] || fail "the server's data folder wasn't set up"
    psql_as() { su postgres -s /bin/sh -c "psql -X -qtA -c \"$1\""; }
    [ "$(psql_as "SELECT count(*) FROM pg_roles WHERE rolname = 'slonbase'")" = 1 ] || fail "no role"
    echo "ok: PostgreSQL $candidate installed, its data folder set up"
    # what follows starts again from a system with this server and no slonbase (rpm -e: dnf would
    # also take away the server, which only the package wanted)
    psql_as 'DROP DATABASE slonbase' && psql_as 'DROP ROLE slonbase'
    rm -rf /var/lib/slonbase-install
    rpm -e slonbase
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
# the watcher must catch a command line that holds a secret, or "none found" means nothing. The
# second command keeps a shell that would replace itself with sleep (bash does) from dropping the
# argument, and [e] keeps grep from finding its own command line in the file
sh -c 'sleep 2; :' canary-secret-value &
wait $!
grep -q 'canary-secret-valu[e]' /tmp/cmdlines || { kill "$watcher" 2>/dev/null; fail "the process watcher can't see command lines"; }
if SLONBASE_PACKAGE="$V1" SLONBASE_EMAIL=not-an-email installer >/tmp/b1.log 2>&1; then
    kill "$watcher" 2>/dev/null; cat /tmp/b1.log; fail "setup with an invalid email succeeded"
fi
kill "$watcher" 2>/dev/null || true
# an installer that stopped before it got to PostgreSQL (a failed download, say) left no state file
[ -f /var/lib/slonbase-install/install.env ] \
    || { cat /tmp/b1.log; fail "the installer failed before it saved the role's password"; }
# the generated role password is saved privately in the state file; it must not be on a command line
pw=$(sed -n 's/^DB_PASSWORD=//p' /var/lib/slonbase-install/install.env)
[ -n "$pw" ] || fail "no saved role password to look for"
if grep -qF "$pw" /tmp/cmdlines; then fail "the role's password was on a command line"; fi
[ "$(psql_as "SELECT count(*) FROM pg_roles WHERE rolname = 'itest'")" = 1 ] || { cat /tmp/b1.log; fail "the role wasn't created"; }
[ "$(stat -c %a /var/lib/slonbase-install/install.env)" = 600 ] || fail "the state file isn't private"
echo "ok: role kept, password saved privately"

step "B1b. a rerun leaves a password the role already has"
role_password() { psql_as "SELECT rolpassword FROM pg_authid WHERE rolname = 'itest'"; }
before=$(role_password)
if SLONBASE_PACKAGE="$V1" SLONBASE_EMAIL=not-an-email installer >/tmp/b1b.log 2>&1; then
    cat /tmp/b1b.log; fail "setup with an invalid email succeeded"
fi
[ "$(role_password)" = "$before" ] || { cat /tmp/b1b.log; fail "the rerun set the role's password again"; }
echo "ok: left as it was"

# as after a run stopped between creating the role and setting its password
psql_as "ALTER ROLE itest PASSWORD NULL" >/dev/null

# credcheck refuses a hashed password unless told otherwise (apt images: it is packaged there)
major=$(psql_as "SELECT current_setting('server_version_num')::int / 10000")
if command -v apt-get >/dev/null 2>&1 && apt-get install -y -q "postgresql-$major-credcheck" >/tmp/credcheck.log 2>&1; then
    step "B1c. a server that refuses hashed passwords"
    psql_as "ALTER SYSTEM SET session_preload_libraries = 'credcheck'" >/dev/null
    psql_as "SELECT pg_reload_conf()" >/dev/null
    refused() { # refused <log>
        grep -q "refuses a hashed password" "$1" || { cat "$1"; fail "no explanation of the refusal"; }
        if grep -q "Enter new password" "$1"; then cat "$1"; fail "psql's prompts are in the message"; fi
    }
    if SLONBASE_PACKAGE="$V1" SLONBASE_EMAIL=a@example.com installer >/tmp/b1c.log 2>&1; then
        cat /tmp/b1c.log; fail "the installer went on without a password for its role"
    fi
    refused /tmp/b1c.log
    # a role the run itself creates isn't left behind
    mv /var/lib/slonbase-install/install.env /tmp/install.env.itest
    if SLONBASE_DB_USER=refused SLONBASE_DB_NAME=refused SLONBASE_PACKAGE="$V1" SLONBASE_EMAIL=a@example.com \
        installer >/tmp/b1d.log 2>&1; then
        cat /tmp/b1d.log; fail "the installer went on without a password for its role"
    fi
    refused /tmp/b1d.log
    [ "$(psql_as "SELECT count(*) FROM pg_roles WHERE rolname = 'refused'")" = 0 ] \
        || fail "a role without a password was left behind"
    mv /tmp/install.env.itest /var/lib/slonbase-install/install.env
    psql_as "ALTER SYSTEM RESET session_preload_libraries" >/dev/null
    psql_as "SELECT pg_reload_conf()" >/dev/null
    echo "ok: explained, no role left behind"
else
    echo "skipped: no credcheck package for this system's PostgreSQL"
fi

step "B2. the rerun reuses the role"
# the server logs every statement from here on, to see what the installer sends it
psql_as "ALTER SYSTEM SET log_statement = 'all'" >/dev/null
psql_as "SELECT pg_reload_conf()" >/dev/null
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
server_log() {
    cat /var/log/postgresql/*.log /var/lib/pgsql/data/log/*.log /tmp/pg.log 2>/dev/null || true
}
server_log | grep -q "PASSWORD 'SCRAM-SHA-256" \
    || fail "the server's log has no hashed password, so the check below proves nothing"
if server_log | grep -qF "$pw"; then fail "the role's password reached the server's log"; fi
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

# a package manager that fails the first $1 installs with the message in $2, then is the real one
stub_pm() {
    mkdir -p /tmp/stub
    for pm in apt-get dnf; do
        real=$(command -v "$pm") || continue
        cat >"/tmp/stub/$pm" <<STUB
#!/bin/sh
case " \$* " in
    *" install "*)
        echo "\$*" >>/tmp/stub/calls
        if [ "\$(wc -l </tmp/stub/calls)" -le $1 ]; then
            echo "$2" >&2
            exit 100
        fi
        ;;
esac
exec $real "\$@"
STUB
        chmod 755 "/tmp/stub/$pm"
    done
    printf '#!/bin/sh\n' >/tmp/stub/sleep
    chmod 755 /tmp/stub/sleep
    : >/tmp/stub/calls
}
if command -v apt-get >/dev/null 2>&1; then
    download_error='E: Failed to fetch http://mirror.invalid/a.deb  404  Not Found'
else
    download_error='Error: Error downloading packages:'
fi

step "C2. a package download that fails once is tried again"
stub_pm 1 "$download_error"
PATH="/tmp/stub:$PATH" SLONBASE_PACKAGE="$V2" installer >/tmp/c2.log 2>&1 || { cat /tmp/c2.log; fail "one failed download stopped the installer"; }
grep -q "trying again" /tmp/c2.log || { cat /tmp/c2.log; fail "the retry wasn't announced"; }
echo "ok: retried"

step "C3. a download that keeps failing stops the installer with the package manager's error"
stub_pm 99 "$download_error"
if PATH="/tmp/stub:$PATH" SLONBASE_PACKAGE="$V2" installer >/tmp/c3.log 2>&1; then
    cat /tmp/c3.log; fail "the installer succeeded without downloading"
fi
[ "$(wc -l </tmp/stub/calls)" -eq 3 ] || { cat /tmp/c3.log; fail "expected three attempts"; }
grep -qF "$download_error" /tmp/c3.log || { cat /tmp/c3.log; fail "the package manager's error wasn't shown"; }
echo "ok: three attempts, then stopped"

step "C4. a failure that isn't a download isn't retried"
stub_pm 99 'some dependency problem'
if PATH="/tmp/stub:$PATH" SLONBASE_PACKAGE="$V2" installer >/tmp/c4.log 2>&1; then
    cat /tmp/c4.log; fail "the installer succeeded although the package manager failed"
fi
[ "$(wc -l </tmp/stub/calls)" -eq 1 ] || { cat /tmp/c4.log; fail "a failure that isn't a download was retried"; }
grep -q 'some dependency problem' /tmp/c4.log || { cat /tmp/c4.log; fail "the package manager's error wasn't shown"; }
echo "ok: one attempt"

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
