#!/bin/sh
# Runs site/install.sh in a clean container on a terminal, answering its questions:
#
#   A. a SLONBASE_PG_VERSION that can't be had installs nothing;
#   B. saying no to the summary installs nothing;
#   C. choosing PostgreSQL 18 installs it (from postgresql.org where the system's is another),
#      a chosen password is asked twice, isn't shown, and signs in. Where postgresql.org has no
#      packages for the system, 18 isn't offered and SLONBASE_PG_VERSION=18 installs nothing;
#   D. a rerun on the finished install asks nothing.
#
#   scripts/installer-test/questions.sh <image> <package>
#
# With QUESTIONS_ONLY=1 it stops before the steps that run slonbase.
#
# Needs Docker, and the network for postgresql.org.
set -eu

image=${1:?usage: questions.sh <image> <package>}
package=${2:?package}
root=$(cd "$(dirname "$0")/../.." && pwd)

docker run --rm -i -v "$root:/src:ro" -v "$(cd "$(dirname "$package")" && pwd):/pkg:ro" \
    -e PKG="/pkg/$(basename "$package")" -e QUESTIONS_ONLY "$image" sh -eu <<'INNER'
step() { printf '\n######## %s\n' "$*"; }
fail() { printf '\nFAIL: %s\n' "$*" >&2; exit 1; }
answer() { python3 /src/scripts/installer-test/answer.py "$@"; }

if [ -d /etc/dpkg/dpkg.cfg.d ]; then
    sed -i '/usr\/share\/doc/d' /etc/dpkg/dpkg.cfg.d/* 2>/dev/null || true
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -q >/dev/null && apt-get install -y -q curl ca-certificates python3 >/dev/null
    system=$(LC_ALL=C apt-cache policy postgresql | sed -n 's/^ *Candidate: *//p')
    system=${system#*:}
    system=${system%%[!0-9]*}
    installed() { dpkg-query -W -f='${Status}' "$1" 2>/dev/null | grep -q 'ok installed'; }
    server_package=postgresql
else
    sed -i '/^tsflags=nodocs/d' /etc/dnf/dnf.conf
    # (Rocky's curl-minimal conflicts with curl)
    command -v curl >/dev/null 2>&1 || dnf install -y -q curl >/dev/null
    dnf install -y -q util-linux python3 >/dev/null
    system=$(dnf -q repoquery --latest-limit=1 --queryformat '%{version}\n' postgresql-server | head -n 1)
    system=${system%%.*}
    # RHEL 8 and 9 default to an older one, and the installer switches to their 16 module stream
    [ "$system" -ge 15 ] || system=16
    installed() { rpm -q "$1" >/dev/null 2>&1; }
    server_package=postgresql-server
    # there is no systemd here: these do what it would (as in run.sh)
    cat >/usr/local/bin/service <<'SERVICE'
#!/bin/sh
[ "$2" = start ] || exit 0
mkdir -p /run/postgresql && chown postgres:postgres /run/postgresql
case $1 in
    postgresql) bin=/usr/bin data=/var/lib/pgsql/data ;;
    postgresql-*) bin=/usr/pgsql-${1#postgresql-}/bin data=/var/lib/pgsql/${1#postgresql-}/data ;;
    *) exit 0 ;;
esac
su postgres -s /bin/sh -c "$bin/pg_ctl -D $data -l /tmp/pg.log -w start" >/dev/null
SERVICE
    cat >/usr/local/bin/systemctl <<'SYSTEMCTL'
#!/bin/sh
case "$*" in
    *"-p Environment postgresql-18.service") echo "Environment=PGDATA=/var/lib/pgsql/18/data" ;;
    *"-p Environment postgresql.service") echo "Environment=PGDATA=/var/lib/pgsql/data" ;;
    *"-p EnvironmentFiles "*) echo "EnvironmentFiles=" ;;
    *"-p NeedDaemonReload "*) echo "NeedDaemonReload=no" ;;
    "show -p Environment postgresql-18") echo "Environment=PGDATA=/var/lib/pgsql/18/data" ;;
esac
SYSTEMCTL
    chmod 755 /usr/local/bin/service /usr/local/bin/systemctl
fi

# piped, as in the documented command: nothing in the script may read the rest of it as input
piped="cat /src/site/install.sh | sh"
export SLONBASE_PACKAGE="$PKG"
remove_slonbase() {
    if [ -d /etc/dpkg/dpkg.cfg.d ]; then apt-get purge -y -q slonbase >/dev/null; else rpm -e slonbase; fi
    rm -rf /var/lib/slonbase-install
}

nothing_installed() {
    if installed slonbase || installed "$server_package" || installed postgresql-18 || installed postgresql18-server; then
        fail "something was installed"
    fi
    [ ! -e /etc/slonbase/config.toml ] || fail "a configuration was written"
}

step "A. a version that can't be had"
if SLONBASE_PG_VERSION=14 SLONBASE_EMAIL=a@example.com sh -c "$piped" >/tmp/a.log 2>&1; then
    cat /tmp/a.log; fail "the installer accepted PostgreSQL 14"
fi
grep -q 'SLONBASE_PG_VERSION.*15 or newer' /tmp/a.log || { cat /tmp/a.log; fail "no explanation"; }
nothing_installed
echo "ok: refused, nothing installed"

if [ "$system" -lt 15 ]; then
    step "A1. an old PostgreSQL that is already running: nothing is installed"
    apt-get install -y -q postgresql >/dev/null
    service postgresql start >/dev/null
    if SLONBASE_EMAIL=a@example.com sh -c "$piped" >/tmp/a1.log 2>&1; then
        cat /tmp/a1.log; fail "the installer accepted it"
    fi
    grep -q 'needs 15 or newer' /tmp/a1.log || { cat /tmp/a1.log; fail "no explanation"; }
    if installed slonbase; then cat /tmp/a1.log; fail "slonbase was installed first"; fi
    if SLONBASE_PG_VERSION=18 SLONBASE_EMAIL=a@example.com sh -c "$piped" >/tmp/a1b.log 2>&1; then
        cat /tmp/a1b.log; fail "the installer accepted it"
    fi
    grep -q 'needs 15 or newer' /tmp/a1b.log || { cat /tmp/a1b.log; fail "the advice doesn't say it is too old"; }
    service postgresql stop >/dev/null
    apt-get purge -y -q 'postgresql*' >/dev/null
    rm -rf /var/lib/postgresql /etc/postgresql
    echo "ok: refused, nothing installed"
fi

step "A3. a server whose version is not a number: nothing of it is run"
added=
id postgres >/dev/null 2>&1 || { useradd -r -m postgres && added=1; }
printf '#!/bin/sh\nexit 0\n' >/usr/bin/postgresql-setup
printf '#!/bin/sh\necho "IFS[\\$(touch /tmp/ran-by-the-installer)]"\n' >/usr/local/bin/psql
chmod 755 /usr/bin/postgresql-setup /usr/local/bin/psql
# (bash runs what is inside arithmetic, dash doesn't)
SLONBASE_EMAIL=a@example.com SLONBASE_PACKAGE=/nonexistent sh -c "cat /src/site/install.sh | bash --posix" >/tmp/a3.log 2>&1 || true
# a server that asks for a password: psql must neither prompt nor read the piped script
cat >/usr/local/bin/psql <<'PSQL'
#!/bin/sh
case " $* " in *" -w "*) ;; *) echo "no -w: $*" >>/tmp/psql-misused ;; esac
cat >>/tmp/psql-misused
exit 2
PSQL
SLONBASE_EMAIL=a@example.com SLONBASE_PACKAGE=/nonexistent sh -c "$piped" >/tmp/a4.log 2>&1 || true
rm -f /usr/bin/postgresql-setup /usr/local/bin/psql
[ -z "$added" ] || userdel -r postgres >/dev/null 2>&1
[ ! -e /tmp/ran-by-the-installer ] || { cat /tmp/a3.log; fail "what the server answered was run"; }
[ ! -s /tmp/psql-misused ] || { head -c 300 /tmp/psql-misused; fail "psql could prompt, or read the script"; }
nothing_installed
echo "ok: nothing run, nothing read"

# postgresql.org drops a Fedora release some time after Fedora does
wanted=18
if [ "$system" -ne 18 ] && [ -f /etc/fedora-release ] \
    && ! curl -fsSIL "https://download.postgresql.org/pub/repos/yum/reporpms/F-$(. /etc/os-release && echo "$VERSION_ID")-$(uname -m)/pgdg-fedora-repo-latest.noarch.rpm" >/dev/null 2>&1; then
    wanted=$system
    step "A2. no PostgreSQL 18 for this system: asking for it installs nothing"
    if SLONBASE_PG_VERSION=18 SLONBASE_EMAIL=a@example.com sh -c "$piped" >/tmp/a2.log 2>&1; then
        cat /tmp/a2.log; fail "the installer went on"
    fi
    grep -q 'postgresql.org has no' /tmp/a2.log || { cat /tmp/a2.log; fail "no explanation"; }
    nothing_installed
    echo "ok: refused, nothing installed"
fi

# what is asked about the version depends on the system's own
if [ "$system" -lt 15 ]; then
    version_question="Choice [1]"
    version_answer=1
elif [ "$system" -eq 18 ] || [ "$wanted" != 18 ]; then
    version_question=
else
    version_question="Choice [1]"
    version_answer=2
fi

if [ "$system" -lt 15 ]; then
    step "A5. an old system: stopping there, and no offer of its own version"
    answer "Choice [1]" "" "Choice [1]" 2 -- sh -c "$piped" >/tmp/a5.log 2>&1 || { cat /tmp/a5.log; fail "stopping failed"; }
    grep -q 'Nothing was installed' /tmp/a5.log || { cat /tmp/a5.log; fail "it didn't say it stopped"; }
    nothing_installed
    if SLONBASE_PG_VERSION=16 SLONBASE_EMAIL=a@example.com sh -c "$piped" >/tmp/a5b.log 2>&1; then
        cat /tmp/a5b.log; fail "the installer went on"
    fi
    if grep -q "or $system" /tmp/a5b.log; then cat /tmp/a5b.log; fail "it offers a version it refuses"; fi
    echo "ok"
fi

if [ -d /etc/dpkg/dpkg.cfg.d ] && [ "$wanted" = 18 ] && [ "$system" != 18 ]; then
    step "A6. an old cluster left configured: 18 is refused before anything is installed"
    mkdir -p /etc/postgresql/15/main && : >/etc/postgresql/15/main/postgresql.conf
    if SLONBASE_PG_VERSION=18 SLONBASE_EMAIL=a@example.com sh -c "$piped" >/tmp/a6.log 2>&1; then
        cat /tmp/a6.log; fail "the installer went on"
    fi
    rm -rf /etc/postgresql/15
    grep -q 'pg_dropcluster 15 main' /tmp/a6.log || { cat /tmp/a6.log; fail "no explanation"; }
    nothing_installed
    echo "ok: refused, nothing installed"
fi

step "B. no to the summary"
set -- "Choice [1]" ""
[ -z "$version_question" ] || set -- "$@" "$version_question" "$version_answer"
answer "$@" "Superuser email" "  admin@localhost  " "Password (Enter" "" "Continue? [Y/n]" n \
    -- sh -c "$piped" >/tmp/b.log 2>&1 || { cat /tmp/b.log; fail "cancelling failed"; }
grep -q 'Nothing was installed' /tmp/b.log || { cat /tmp/b.log; fail "it didn't say it stopped"; }
# as setup does, the spaces around an email don't count
grep -q 'Superuser:   admin@localhost' /tmp/b.log || { cat /tmp/b.log; fail "the email wasn't taken"; }
nothing_installed
# the input ending at the summary is not a yes, nor a success
set -- "Choice [1]" ""
[ -z "$version_question" ] || set -- "$@" "$version_question" "$version_answer"
if answer "$@" "Superuser email" "" "Continue? [Y/n]" "$(printf '\004')" -- sh -c "$piped" >/tmp/b0.log 2>&1; then
    cat /tmp/b0.log; fail "the end of the input counted as success"
fi
nothing_installed
echo "ok: nothing installed"

step "B2. a database of one's own: its URL is typed unseen and not printed back"
answer "Choice [1]" 2 "Connection URL" "postgres://u:typed-secret-1@127.0.0.1:1/x" "Superuser email" "" \
    "Continue? [Y/n]" "" -- sh -c "$piped" >/tmp/b2.log 2>&1 || { cat /tmp/b2.log; fail "the install failed"; }
if grep -q typed-secret-1 /tmp/b2.log; then cat /tmp/b2.log; fail "the URL was shown"; fi
grep -q 'asks for the database URL again' /tmp/b2.log || { cat /tmp/b2.log; fail "the URL is dropped without a word"; }
grep -q 'Enter your connection URL' /tmp/b2.log || { cat /tmp/b2.log; fail "the wizard's question isn't mentioned"; }
if installed "$server_package"; then fail "a server was installed"; fi
remove_slonbase
echo "ok: typed unseen, no server installed"

step "B3. SLONBASE_YES=1 asks nothing on a terminal"
answer -- sh -c "export SLONBASE_YES=1 SLONBASE_DATABASE_URL=postgres://u:p@127.0.0.1:1/x; $piped" >/tmp/b3.log 2>&1 \
    || { cat /tmp/b3.log; fail "the install failed"; }
if grep -q 'Choice \[1\]\|Superuser email\|Continue?' /tmp/b3.log; then cat /tmp/b3.log; fail "it asked"; fi
remove_slonbase
echo "ok: nothing asked"

step "B3b. a given email asks nothing on a terminal, as before there were questions"
if answer -- sh -c "export SLONBASE_EMAIL=a@example.com SLONBASE_PACKAGE=/nonexistent; $piped" >/tmp/b3b.log 2>&1; then
    cat /tmp/b3b.log; fail "it installed a package that isn't there"
fi
if grep -q 'Choice \[1\]\|Superuser email\|Continue?\|answer.py:' /tmp/b3b.log; then cat /tmp/b3b.log; fail "it asked"; fi
nothing_installed
echo "ok: nothing asked"

# what follows runs slonbase; a build that needs a newer C library than this image has stops here
if [ "${QUESTIONS_ONLY:-}" = 1 ]; then
    printf '\nthe questions that install nothing passed on %s\n' "$(. /etc/os-release && echo "$PRETTY_NAME")"
    exit 0
fi

# where 18 comes from postgresql.org: a run that fails there is continued with 18, not with the
# newest PostgreSQL the added repository has
if [ "$wanted" = 18 ] && [ "$system" != 18 ]; then
    step "B4. a rerun after PostgreSQL 18 failed to install keeps to 18"
    mkdir -p /tmp/stub
    for pm in apt-get dnf; do
        real=$(command -v "$pm") || continue
        cat >"/tmp/stub/$pm" <<STUB
#!/bin/sh
case " \$* " in *" postgresql-18 "* | *" postgresql18-server "*) echo "stub: no" >&2; exit 100 ;; esac
exec $real "\$@"
STUB
        chmod 755 "/tmp/stub/$pm"
    done
    if PATH="/tmp/stub:$PATH" SLONBASE_PG_VERSION=18 SLONBASE_EMAIL=a@example.com sh -c "$piped" >/tmp/b4.log 2>&1; then
        cat /tmp/b4.log; fail "the installer succeeded without PostgreSQL"
    fi
    answer "Choice [1]" "" "Superuser email" owner@example.com "Password (Enter" "" "Continue? [Y/n]" n \
        -- sh -c "$piped" >/tmp/b4b.log 2>&1 || { cat /tmp/b4b.log; fail "the rerun failed"; }
    grep -q 'PostgreSQL:  PostgreSQL 18, from postgresql.org' /tmp/b4b.log \
        || { cat /tmp/b4b.log; fail "the rerun doesn't keep to PostgreSQL 18"; }
    grep -q 'to choose again, remove' /tmp/b4b.log || { cat /tmp/b4b.log; fail "no way back is shown"; }
    remove_slonbase
    # the repository that run added would change what the steps below are offered
    if [ -d /etc/apt/sources.list.d ]; then
        rm -f /etc/apt/sources.list.d/pgdg.list /etc/apt/sources.list.d/pgdg.sources
        apt-get update -q >/dev/null
    fi
    echo "ok: the rerun keeps to 18"
fi

if [ ! -d /etc/dpkg/dpkg.cfg.d ]; then
    step "B5. two majors: the service of the running one is started"
    id postgres >/dev/null 2>&1 || useradd -r -m postgres
    for major in 16 17; do
        mkdir -p "/usr/pgsql-$major/bin" "/var/lib/pgsql/$major/data"
        : >"/var/lib/pgsql/$major/data/PG_VERSION"
        printf '#!/bin/sh\necho "postgres (PostgreSQL) %s.1"\n' "$major" >"/usr/pgsql-$major/bin/postgres"
        printf '#!/bin/sh\nexit 0\n' >"/usr/pgsql-$major/bin/postgresql-$major-setup"
        chmod 755 "/usr/pgsql-$major/bin/"*
    done
    printf '#!/bin/sh\necho 160000\n' >/usr/local/bin/psql
    mv /usr/local/bin/service /tmp/service.real
    printf '#!/bin/sh\necho "$1" >>/tmp/services\n' >/usr/local/bin/service
    chmod 755 /usr/local/bin/psql /usr/local/bin/service
    SLONBASE_EMAIL=a@example.com sh -c "$piped" >/tmp/b5.log 2>&1 || true
    mv /tmp/service.real /usr/local/bin/service
    rm -rf /usr/local/bin/psql /usr/pgsql-16 /usr/pgsql-17 /var/lib/pgsql/16 /var/lib/pgsql/17
    grep -qx postgresql-16 /tmp/services || { cat /tmp/b5.log; cat /tmp/services; fail "16 was not started"; }
    if grep -qx postgresql-17 /tmp/services; then fail "17 was started too"; fi
    remove_slonbase
    rm -f /etc/slonbase/config.toml
    echo "ok: 16, the one that runs"

    step "B6. a running server with no setup tool: no other one is started in its place"
    mkdir -p /usr/pgsql-17/bin
    printf '#!/bin/sh\necho "postgres (PostgreSQL) 17.1"\n' >/usr/pgsql-17/bin/postgres
    printf '#!/bin/sh\nexit 0\n' >/usr/pgsql-17/bin/postgresql-17-setup
    printf '#!/bin/sh\necho 160000\n' >/usr/local/bin/psql
    mv /usr/local/bin/service /tmp/service.real
    printf '#!/bin/sh\necho "$1" >>/tmp/services6\n' >/usr/local/bin/service
    chmod 755 /usr/pgsql-17/bin/* /usr/local/bin/psql /usr/local/bin/service
    SLONBASE_EMAIL=a@example.com sh -c "$piped" >/tmp/b6.log 2>&1 || true
    mv /tmp/service.real /usr/local/bin/service
    rm -rf /usr/local/bin/psql /usr/pgsql-17
    grep -qx postgresql /tmp/services6 || { cat /tmp/b6.log; fail "the running server's service was not started"; }
    if grep -qx postgresql-17 /tmp/services6; then fail "17 was started too"; fi
    remove_slonbase
    rm -f /etc/slonbase/config.toml
    echo "ok: only the running one's"

    step "B7. the version asked for, beside the distribution's server: its own service is started"
    printf '#!/bin/sh\nexit 0\n' >/usr/bin/postgresql-setup
    printf '#!/bin/sh\necho "postgres (PostgreSQL) 16.1"\n' >/usr/bin/postgres
    mkdir -p /usr/pgsql-18/bin /var/lib/pgsql/18/data && : >/var/lib/pgsql/18/data/PG_VERSION
    printf '#!/bin/sh\necho "postgres (PostgreSQL) 18.1"\n' >/usr/pgsql-18/bin/postgres
    printf '#!/bin/sh\nexit 0\n' >/usr/pgsql-18/bin/postgresql-18-setup
    printf '#!/bin/sh\necho 180000\n' >/usr/local/bin/psql
    mv /usr/local/bin/service /tmp/service.real
    printf '#!/bin/sh\necho "$1" >>/tmp/services7\n' >/usr/local/bin/service
    chmod 755 /usr/bin/postgresql-setup /usr/bin/postgres /usr/pgsql-18/bin/* /usr/local/bin/psql /usr/local/bin/service
    SLONBASE_PG_VERSION=18 SLONBASE_EMAIL=a@example.com sh -c "$piped" >/tmp/b7.log 2>&1 || true
    mv /tmp/service.real /usr/local/bin/service
    rm -rf /usr/bin/postgresql-setup /usr/bin/postgres /usr/local/bin/psql /usr/pgsql-18 /var/lib/pgsql/18
    grep -qx postgresql-18 /tmp/services7 || { cat /tmp/b7.log; cat /tmp/services7; fail "18 was not started"; }
    if grep -qx postgresql /tmp/services7; then fail "the distribution's was started"; fi
    remove_slonbase
    rm -f /etc/slonbase/config.toml
    echo "ok: 18, the one asked for"

    # Stand-ins for the distribution's server beside one from postgresql.org. The database
    # answers once a service has been started, or from the beginning when one already runs.
    both_kinds() { # both_kinds <distribution's major> <postgresql.org's> <unit that runs, or ""> <major that answers>
        rm -f /tmp/started
        printf '#!/bin/sh\nexit 0\n' >/usr/bin/postgresql-setup
        printf '#!/bin/sh\necho "postgres (PostgreSQL) %s.1"\n' "$1" >/usr/bin/postgres
        mkdir -p "/usr/pgsql-$2/bin" "/var/lib/pgsql/$2/data"
        echo "$2" >"/var/lib/pgsql/$2/data/PG_VERSION"
        printf '#!/bin/sh\necho "postgres (PostgreSQL) %s.1"\n' "$2" >"/usr/pgsql-$2/bin/postgres"
        printf '#!/bin/sh\nexit 0\n' >"/usr/pgsql-$2/bin/postgresql-$2-setup"
        printf '#!/bin/sh\n[ -n "%s" ] || [ -s /tmp/started ] || exit 2\necho %s0000\n' "$3" "$4" >/usr/local/bin/psql
        cp /usr/local/bin/service /tmp/service.real
        printf '#!/bin/sh\ncase $2 in\nstatus) [ "$1" = "%s" ] ;;\nstart) echo "$1" >>/tmp/started ;;\nesac\n' "$3" >/usr/local/bin/service
        chmod 755 /usr/bin/postgresql-setup /usr/bin/postgres "/usr/pgsql-$2/bin/"* /usr/local/bin/psql /usr/local/bin/service
    }
    only_started() { # only_started <the service> <postgresql.org's major>
        SLONBASE_EMAIL=a@example.com sh -c "$piped" >/tmp/both.log 2>&1 || true
        mv /tmp/service.real /usr/local/bin/service
        rm -rf /usr/bin/postgresql-setup /usr/bin/postgres /usr/local/bin/psql "/usr/pgsql-$2" "/var/lib/pgsql/$2"
        [ "$(sort -u /tmp/started 2>/dev/null)" = "$1" ] \
            || { cat /tmp/both.log; cat /tmp/started; fail "not only $1 was started"; }
        remove_slonbase
        rm -f /etc/slonbase/config.toml
        echo "ok: $1"
    }

    step "B8. postgresql.org's runs, the distribution's of the same major is unused"
    both_kinds 16 16 postgresql-16 16
    only_started postgresql-16 16
    step "B9. postgresql.org's runs, the distribution's is too old"
    both_kinds 13 16 postgresql-16 16
    only_started postgresql-16 16
    step "B10. both stopped, and only postgresql.org's has data"
    both_kinds 16 18 "" 18
    only_started postgresql-18 18
    step "B11. the distribution's runs: postgresql.org's of the same major stays stopped"
    both_kinds 16 16 postgresql 16
    only_started postgresql 16
    step "B12. a server of postgresql.org's answers, under no unit: its service is started"
    both_kinds 16 17 by-hand 17
    only_started postgresql-17 17

    # systemd's answers, for what only it can tell
    under_systemd() { # under_systemd <unit that is active, or ""> <the distribution's PGDATA> <unit enabled>
        cp /usr/local/bin/systemctl /tmp/systemctl.real
        mkdir -p /run/systemd/system
        printf '#!/bin/sh\ncase $1 in\nis-active) [ "$3" = "%s" ] ;;\nis-enabled) [ "$3" = "%s" ] ;;\nshow) echo "Environment=PGDATA=%s" ;;\nstart) case $2 in postgresql*) echo "$2" >>/tmp/started ;; esac ;;\nesac\n' "$1" "${3:-}" "$2" >/usr/local/bin/systemctl
        chmod 755 /usr/local/bin/systemctl
    }
    # (back to the stand-in the later steps need for postgresql-setup)
    without_systemd() {
        rm -rf /run/systemd/system /srv/pgdata
        mv /tmp/systemctl.real /usr/local/bin/systemctl
    }

    step "B13. the distribution's data is in a folder of its own: it is not taken as unused"
    both_kinds 16 18 "" 16
    mkdir -p /srv/pgdata && echo 16 >/srv/pgdata/PG_VERSION
    under_systemd "" /srv/pgdata
    only_started postgresql 18
    without_systemd
    step "B14. the distribution's is active but doesn't answer yet: nothing else is started"
    both_kinds 16 18 "" 16
    under_systemd postgresql /var/lib/pgsql/data
    only_started postgresql 18
    without_systemd
    step "B15. both stopped, several from postgresql.org: the one with data"
    mkdir -p /usr/pgsql-18/bin
    printf '#!/bin/sh\necho "postgres (PostgreSQL) 18.1"\n' >/usr/pgsql-18/bin/postgres
    printf '#!/bin/sh\nexit 0\n' >/usr/pgsql-18/bin/postgresql-18-setup
    chmod 755 /usr/pgsql-18/bin/*
    both_kinds 16 17 "" 17
    only_started postgresql-17 17
    rm -rf /usr/pgsql-18
    step "B16. the same major twice, both stopped: the one with data"
    both_kinds 16 16 "" 16
    only_started postgresql-16 16
    step "B17. both stopped, the unused distribution's is the newer: the one with data"
    both_kinds 18 16 "" 16
    only_started postgresql-16 16
    step "B18. the distribution's is enabled and has no data: it can't start, theirs has data"
    both_kinds 16 18 "" 18
    under_systemd "" /var/lib/pgsql/data postgresql
    only_started postgresql-18 18
    without_systemd
fi

step "C. PostgreSQL $wanted and a chosen password"
set -- "Choice [1]" ""
[ -z "$version_question" ] || set -- "$@" "$version_question" "$version_answer"
answer "$@" \
    "Superuser email" not-an-email "Superuser email" "$(printf '%0250d' 0)@example.com" \
    "Superuser email" -owner@example.com \
    "Password (Enter" short "Password (Enter" "$(printf '%073d' 0)" "Password (Enter" chosen-password-1 "Password again" different-password-1 \
    "Password (Enter" chosen-password-1 "Password again" chosen-password-1 \
    "Continue? [Y/n]" "" \
    -- sh -c "$piped" >/tmp/c.log 2>&1 || { cat /tmp/c.log; cat /tmp/pg.log 2>/dev/null; fail "the install failed"; }
if grep -q 'chosen-password-1\|different-password-1' /tmp/c.log; then cat /tmp/c.log; fail "a password was shown"; fi
running=$(su postgres -s /bin/sh -c "psql -X -qtA -d postgres -c 'SHOW server_version_num'")
[ "$((running / 10000))" -eq "$wanted" ] || { cat /tmp/c.log; fail "PostgreSQL $running, not $wanted"; }
[ ! -e /var/lib/slonbase-install/postgresql-18 ] || fail "the marker stayed"
serving=$(su slonbase -s /bin/sh -c 'slonbase serve --config /etc/slonbase/config.toml >/tmp/serve.log 2>&1 & echo $!')
i=0
until curl -fsS http://127.0.0.1:8090/api/health >/dev/null 2>&1; do
    i=$((i + 1)); [ "$i" -lt 60 ] || { cat /tmp/serve.log; fail "slonbase didn't answer"; }
    sleep 1
done
curl -fsS -X POST http://127.0.0.1:8090/api/collections/_superusers/auth-with-password \
    -H 'content-type: application/json' \
    -d '{"identity":"-owner@example.com","password":"chosen-password-1"}' | grep -q '"token"' \
    || fail "the chosen password doesn't sign in"
kill "$serving"
echo "ok: PostgreSQL $wanted, and the chosen password signs in"

step "D. a rerun asks nothing, and ignores the version to install"
SLONBASE_PG_VERSION=14 answer -- sh -c "$piped" >/tmp/d.log 2>&1 || { cat /tmp/d.log; fail "the rerun failed"; }
grep -q 'already set up' /tmp/d.log || { cat /tmp/d.log; fail "it didn't see the install"; }
if grep -q 'Choice \[1\]\|Continue?' /tmp/d.log; then cat /tmp/d.log; fail "it asked again"; fi
echo "ok"

printf '\nall installer questions passed on %s\n' "$(. /etc/os-release && echo "$PRETTY_NAME")"
INNER
