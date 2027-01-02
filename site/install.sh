#!/bin/sh
# slonbase installer for Debian, Ubuntu, Fedora, RHEL, Rocky and Alma (amd64, arm64), and for
# macOS on Apple silicon.
#
#   curl -fsSL https://slonbase.com/install.sh | sudo sh
#
# It installs PostgreSQL when the machine has none, creates a role and a database for
# slonbase, installs the signed slonbase package, and creates the first superuser. Every
# step is printed. It never changes an existing role's password or touches an existing
# database. It can be run again after a failure: the role it created and its password are
# kept in /var/lib/slonbase-install/install.env (root only) until the script has set up the first
# superuser, or a rerun finds slonbase configured; a rerun reuses them. Read it before running it; the manual steps it automates are in
# https://slonbase.com/docs/installation/
#
# On macOS it needs Homebrew, which provides PostgreSQL. It installs the release's binary to
# /usr/local/bin, keeps the configuration and the data in ~/slonbase of the user who ran sudo,
# and starts slonbase with a launchd agent of that user. Run it again to upgrade.
#
# On a new install with a terminal it asks first, one step at a time, and installs nothing until
# the summary is confirmed. Without a terminal, with SLONBASE_YES=1 or with SLONBASE_EMAIL set, it
# asks nothing and takes the defaults.
#
# Settings (environment variables, all optional; a set one is not asked for):
#   SLONBASE_YES=1          ask nothing
#   SLONBASE_EMAIL          the first superuser's email
#   SLONBASE_PASSWORD       its password (default: a generated one, shown at the end)
#   SLONBASE_PG_VERSION     the PostgreSQL to install when there is none: 18, or the system's own
#                           (the distribution's; 16 with Homebrew)
#   SLONBASE_DATABASE_URL   use this PostgreSQL database instead of installing one here,
#                           e.g. postgres://user:pass@db.example.com:5432/app?sslmode=require
#   SLONBASE_DB_USER        the local role to create (default: slonbase)
#   SLONBASE_DB_NAME        the local database to create (default: slonbase)
#   SLONBASE_BASE_URL       where the repositories are (default: https://slonbase.com)
#   SLONBASE_PACKAGE        install this local .deb, .rpm or (macOS) .tar.gz instead
#   SLONBASE_VERSION        macOS: the version to install (default: the newest with a macOS build)
#   SLONBASE_DOWNLOAD_URL   macOS: where the release files are (default: GitHub's)
set -eu

BASE_URL=${SLONBASE_BASE_URL:-https://slonbase.com}
DB_USER=${SLONBASE_DB_USER:-slonbase}
DB_NAME=${SLONBASE_DB_NAME:-slonbase}
CONFIG=/etc/slonbase/config.toml

say() { printf '\n==> %s\n' "$*"; }
note() { printf '    %s\n' "$*"; }
die() {
    printf '\nerror: %s\n' "$*" >&2
    [ -z "${LEFT_BEHIND:-}" ] || printf '%s\n' "$LEFT_BEHIND" >&2
    exit 1
}

# both go into SQL between double quotes
for _name in "$DB_USER" "$DB_NAME"; do
    case $_name in
        '' | *[!a-z0-9_]*) die "SLONBASE_DB_USER and SLONBASE_DB_NAME may only contain a-z, 0-9 and _." ;;
    esac
done

random_hex() { od -An -N"$1" -tx1 /dev/urandom | tr -d ' \n'; }

PG_VERSION=${SLONBASE_PG_VERSION:-}
case $PG_VERSION in
    *[!0-9]*) die "SLONBASE_PG_VERSION is a major version, such as 18, not \"$PG_VERSION\"." ;;
esac
# A server's answer, only when it is a number: anything else must not reach $(( )), where some
# shells would run what is in it
as_number() {
    case $1 in
        '' | *[!0-9]*) ;;
        *) printf '%s\n' "$1" ;;
    esac
}
# (asked only where the version is used: not on a rerun, nor with a database of one's own)
check_pg_version() {
    [ "${PG_VERSION:-15}" -ge 15 ] \
        || die "SLONBASE_PG_VERSION=$PG_VERSION, but slonbase needs PostgreSQL 15 or newer. Nothing was installed."
}

# ------------------------------------------------------------------ questions
# Asked on the terminal (the script itself arrives on standard input). An answer is kept in the
# SLONBASE_ variable it stands for, so what follows treats both the same.
# (a given email asks nothing, as before there were questions: provisioning tools often have a
# terminal. Read now: the email prompt sets SLONBASE_EMAIL too)
EMAIL_GIVEN=${SLONBASE_EMAIL:-}
can_ask() { [ "${SLONBASE_YES:-}" != 1 ] && [ -z "$EMAIL_GIVEN" ] && (: </dev/tty) 2>/dev/null; }
tty_say() { printf '%s\n' "$*" >/dev/tty; }
ask() { # ask <prompt>: sets ANSWER, and fails when the input has ended
    printf '%s' "$1" >/dev/tty
    IFS= read -r ANSWER </dev/tty || { ANSWER=; return 1; }
}
ask_hidden() { # like ask, without showing what is typed
    trap 'stty echo </dev/tty; exit 130' INT TERM
    stty -echo </dev/tty
    _status=0
    ask "$1" || _status=$?
    stty echo </dev/tty
    trap - INT TERM
    tty_say ""
    return "$_status"
}
choose() { # choose <title> <the recommended choice> <the other>: sets CHOICE to 1 or 2
    tty_say ""
    tty_say "$1"
    tty_say "  1) $2 (recommended)"
    tty_say "  2) $3"
    while :; do
        ask "Choice [1]: " || die "no answer. Nothing was installed."
        case $ANSWER in
            '' | 1) CHOICE=1 && return ;;
            2) CHOICE=2 && return ;;
        esac
        tty_say "Answer 1 or 2."
    done
}

ask_database() {
    [ -z "${SLONBASE_DATABASE_URL:-}" ] || return 0
    choose "PostgreSQL: where should slonbase keep its data?" \
        "In PostgreSQL on this machine" "In a database I already have"
    [ "$CHOICE" = 2 ] || return 0
    while :; do
        ask_hidden "Connection URL (postgres://user:password@host:port/database): " \
            || die "no answer. Nothing was installed."
        case $ANSWER in
            postgres://?* | postgresql://?*) SLONBASE_DATABASE_URL=$ANSWER && return ;;
        esac
        tty_say "That is not a PostgreSQL URL."
    done
}

ask_superuser() {
    tty_say ""
    if [ -n "${SLONBASE_DATABASE_URL:-}" ]; then
        tty_say "Without a superuser now, the browser setup asks for the database URL again."
    fi
    while :; do
        ask "Superuser email (Enter to create it later, in the browser): " \
            || die "no answer. Nothing was installed."
        # setup drops the spaces around an email, so they don't count here either
        ANSWER=${ANSWER#"${ANSWER%%[![:space:]]*}"}
        ANSWER=${ANSWER%"${ANSWER##*[![:space:]]}"}
        case $ANSWER in
            '') return ;;
            *[[:space:]]* | *@*@*) ;;
            ?*@?*)
                # setup's limit
                if [ "$(printf '%s' "$ANSWER" | wc -c)" -le 255 ]; then
                    SLONBASE_EMAIL=$ANSWER
                    break
                fi
                ;;
        esac
        tty_say "That is not an email address."
    done
    [ -z "${SLONBASE_PASSWORD:-}" ] || return 0
    while :; do
        ask_hidden "Password (Enter to have one generated): " || die "no answer. Nothing was installed."
        [ -n "$ANSWER" ] || return 0
        # setup's limits: 10 characters (of UTF-8, whatever the shell counts) and 72 bytes
        if [ "$(printf '%s' "$ANSWER" | LC_ALL=C tr -d '\200-\277' | wc -c)" -lt 10 ]; then
            tty_say "Use at least 10 characters."
            continue
        fi
        if [ "$(printf '%s' "$ANSWER" | wc -c)" -gt 72 ]; then
            tty_say "Use at most 72 bytes."
            continue
        fi
        _first=$ANSWER
        ask_hidden "Password again: " || die "no answer. Nothing was installed."
        if [ "$ANSWER" = "$_first" ]; then
            # (not exported: setup gets it in its own variable)
            unset SLONBASE_PASSWORD
            SLONBASE_PASSWORD=$ANSWER
            return
        fi
        tty_say "The two differ."
    done
}

confirm() { # confirm <what PostgreSQL will be used>
    tty_say ""
    tty_say "Ready to install:"
    tty_say "  PostgreSQL:  $1"
    if [ -z "${SLONBASE_EMAIL:-}" ]; then
        tty_say "  Superuser:   created later, in the browser"
    elif [ -n "${SLONBASE_PASSWORD:-}" ]; then
        tty_say "  Superuser:   $SLONBASE_EMAIL, with your password"
    else
        tty_say "  Superuser:   $SLONBASE_EMAIL, with a generated password"
    fi
    while :; do
        ask "Continue? [Y/n] " || cancelled 1
        case $ANSWER in
            '' | y | Y | yes) return ;;
            n | N | no) break ;;
        esac
    done
    cancelled
}
# what was changed to answer a question, and stays
LEFT_BEHIND=
cancelled() { # cancelled [exit status]
    say "Nothing was installed."
    [ -z "$LEFT_BEHIND" ] || note "$LEFT_BEHIND"
    exit "${1:-0}"
}

# ------------------------------------------------------------------ macOS
# Homebrew and slonbase belong to the user who ran sudo: only /usr/local is written as root.

as_user() { # as_user <command...>
    ( cd "$MAC_HOME" && sudo -u "$MAC_USER" -H \
        --preserve-env=RUST_LOG,SLONBASE_SUPERUSER_PASSWORD,SLONBASE_SETUP_DATABASE_URL -- "$@" )
}

# over TCP, as slonbase connects: the server that is checked is the one that is used
# (with a time limit: what holds the port may never answer)
mac_psql() {
    as_user "$PG_PREFIX/bin/psql" -h 127.0.0.1 -w -X -qtA -v ON_ERROR_STOP=1 -d 'dbname=postgres connect_timeout=5' "$@"
}

# the newest release that has a macOS archive: a release goes out without one when no Mac was
# free to build it. By version, not by date, so a late fix to an older line doesn't win. From the
# releases' feed and checksum lists, not the API, which allows few requests from one address
mac_newest_version() {
    feed=$(curl -q -fsSL --proto '=https' https://github.com/ayeshrodz/slonbase/releases.atom) \
        || die "could not read the list of releases from GitHub. Try again, or set SLONBASE_VERSION."
    for v in $(printf '%s\n' "$feed" \
        | grep -oE 'releases/tag/v[0-9]+\.[0-9]+\.[0-9]+"' \
        | sed -E 's|.*/v([0-9.]+)"|\1|' \
        | sort -u -t. -k1,1nr -k2,2nr -k3,3nr); do
        if curl -q -fsSL --proto '=https' "https://github.com/ayeshrodz/slonbase/releases/download/v$v/SHA256SUMS" 2>/dev/null \
            | grep -q "  slonbase-$v-macos-arm64\.tar\.gz\$"; then
            printf '%s\n' "$v"
            return 0
        fi
    done
}

older_than() { # older_than <version> <version>
    [ "$1" != "$2" ] || return 1
    if [ "${1%%-*}" = "${2%%-*}" ]; then
        # the same numbers: a candidate (1.2.3-rc.1) is older than the release
        case $1 in *-*) ;; *) return 1 ;; esac
        case $2 in *-*) ;; *) return 0 ;; esac
        [ "$(printf '%s\n%s\n' "${1##*.}" "${2##*.}" | sort -n | head -n 1)" = "${1##*.}" ]
        return
    fi
    [ "$(printf '%s\n%s\n' "${1%%-*}" "${2%%-*}" | sort -t. -k1,1n -k2,2n -k3,3n | head -n 1)" = "${1%%-*}" ]
}

xml_text() { printf '%s' "$1" | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g'; }

# as one word of a shell command, for the commands that are printed
shell_word() { printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"; }

macos_install() {
    [ "$(uname -m)" = arm64 ] \
        || die "slonbase is built for Apple silicon only. On an Intel Mac use Docker: $BASE_URL/docs/installation/"
    MAC_USER=${SUDO_USER:-}
    { [ -n "$MAC_USER" ] && [ "$MAC_USER" != root ]; } \
        || die "run this with sudo from your own account: curl -q -fsSL $BASE_URL/install.sh | sudo sh"
    # (a path with a space comes on a line of its own)
    MAC_HOME=$(dscl . -read "/Users/$MAC_USER" NFSHomeDirectory \
        | sed -e 's/^NFSHomeDirectory://' -e 's/^ *//' -e '/^$/d')
    [ -d "$MAC_HOME" ] || die "can't find the home folder of $MAC_USER."
    MAC_UID=$(id -u "$MAC_USER")
    BREW=/opt/homebrew/bin/brew
    [ -x "$BREW" ] || die "install Homebrew first (https://brew.sh/), then run this again. It provides PostgreSQL."

    DATA=$MAC_HOME/slonbase
    CONFIG=$DATA/slonbase.toml
    BIN=/usr/local/bin/slonbase
    PLIST=$MAC_HOME/Library/LaunchAgents/slonbase.plist
    CONFIGURED=no
    [ -s "$CONFIG" ] && grep -q '^[[:space:]]*url[[:space:]]*=' "$CONFIG" 2>/dev/null && CONFIGURED=yes
    # an agent someone wrote for another copy of slonbase is theirs
    if [ -e "$PLIST" ] && ! grep -q "<string>$BIN</string>" "$PLIST"; then
        die "$PLIST starts another copy of slonbase. Move it away (after: launchctl bootout gui/$MAC_UID/slonbase) and run this again."
    fi

    # under /tmp, where the user can run what is unpacked; only root can write there
    TMP=$(mktemp -d /tmp/slonbase-install.XXXXXX)
    trap 'rm -rf "$TMP"' EXIT
    chmod 755 "$TMP"

    # root writes here: a link would send what it writes somewhere else
    for path in /usr/local /usr/local/bin "$BIN" /usr/local/share /usr/local/share/doc /usr/local/share/doc/slonbase; do
        [ ! -L "$path" ] || die "$path is a symbolic link. Remove it and run this again."
    done

    # ---- the choices, before anything is downloaded or changed
    if [ "$CONFIGURED" = no ]; then
        ! can_ask || ask_database
        planned="your database"
        if [ -n "${SLONBASE_DATABASE_URL:-}" ] && [ -n "$PG_VERSION" ]; then
            note "SLONBASE_PG_VERSION is not used with a database of yours."
            PG_VERSION=
        fi
        if [ -z "${SLONBASE_DATABASE_URL:-}" ]; then
            check_pg_version
            installed=$(as_user "$BREW" list --formula -1 \
                | grep -E '^postgresql@(1[5-9]|[2-9][0-9])$' | sed 's/^postgresql@//' | sort -n || true)
            if nc -z 127.0.0.1 5432 >/dev/null 2>&1; then
                [ -n "$installed" ] \
                    || die "a server that isn't Homebrew's PostgreSQL 15 or newer listens on port 5432. Set SLONBASE_DATABASE_URL to a database of yours, or stop that server. Nothing was installed."
                PG_PREFIX=$(as_user "$BREW" --prefix "postgresql@$(printf '%s\n' "$installed" | tail -n 1)")
                tries=0
                until mac_psql -c 'SELECT 1' >/dev/null 2>&1; do
                    tries=$((tries + 1))
                    [ "$tries" -lt 30 ] \
                        || die "the server on port 5432 does not let $MAC_USER in. If it is Homebrew's PostgreSQL, check brew services list; otherwise stop it, or set SLONBASE_DATABASE_URL to a database of yours. Nothing was installed."
                    sleep 1
                done
                case $(mac_psql -c 'SHOW data_directory' 2>/dev/null || true) in
                    /opt/homebrew/var/postgresql@*) ;;
                    *) die "the server on port 5432 isn't Homebrew's PostgreSQL. Set SLONBASE_DATABASE_URL to a database of yours, or stop that server. Nothing was installed." ;;
                esac
                running=$(as_number "$(mac_psql -c 'SHOW server_version_num')")
                [ -n "$running" ] \
                    || die "the server on port 5432 gave no version number. Nothing was installed."
                [ "$((running / 10000))" -ge 15 ] \
                    || die "the PostgreSQL on port 5432 is $((running / 10000)), and slonbase needs 15 or newer. Stop it, or set SLONBASE_DATABASE_URL. Nothing was installed."
                if [ -n "$PG_VERSION" ]; then
                    [ "$((running / 10000))" -eq "$PG_VERSION" ] \
                        || die "the PostgreSQL on port 5432 is $((running / 10000)), not SLONBASE_PG_VERSION=$PG_VERSION. Stop it, or leave the variable out. Nothing was installed."
                fi
                planned="Homebrew's, already running"
            elif [ -n "$installed" ]; then
                if [ -n "$PG_VERSION" ] && ! printf '%s\n' "$installed" | grep -qx "$PG_VERSION"; then
                    die "SLONBASE_PG_VERSION=$PG_VERSION, but Homebrew's PostgreSQL $(printf '%s' "$installed" | tr '\n' ' ') is already installed. Leave it out, or install postgresql@$PG_VERSION yourself first. Nothing was installed."
                fi
                planned="Homebrew's, already installed"
            else
                if [ -z "$PG_VERSION" ] && can_ask; then
                    choose "Which PostgreSQL should Homebrew install?" "PostgreSQL 16" "PostgreSQL 18"
                    PG_VERSION=16
                    [ "$CHOICE" = 1 ] || PG_VERSION=18
                fi
                PG_VERSION=${PG_VERSION:-16}
                case $PG_VERSION in
                    16 | 18) ;;
                    *) die "SLONBASE_PG_VERSION can be 16 or 18 here, not $PG_VERSION. Nothing was installed." ;;
                esac
                planned="PostgreSQL $PG_VERSION, installed with Homebrew"
            fi
        fi
        if can_ask; then
            ask_superuser
            confirm "$planned"
        fi
    fi

    # ---- download and check, before anything changes
    say "Downloading slonbase"
    if [ -n "${SLONBASE_PACKAGE:-}" ]; then
        case $SLONBASE_PACKAGE in
            *.tar.gz) archive=$SLONBASE_PACKAGE ;;
            *) die "on macOS, SLONBASE_PACKAGE is a macOS .tar.gz archive, not $SLONBASE_PACKAGE." ;;
        esac
    else
        version=${SLONBASE_VERSION:-}
        # (on its own line: a failed lookup stops here with its own message)
        [ -n "$version" ] || version=$(mac_newest_version)
        [ -n "$version" ] || die "could not find a release with a macOS build. Set SLONBASE_VERSION, or see $BASE_URL/docs/installation/"
        name=slonbase-$version-macos-arm64.tar.gz
        from=${SLONBASE_DOWNLOAD_URL:-https://github.com/ayeshrodz/slonbase/releases/download}/v$version
        curl -q -fsSL --proto-redir '=https' "$from/$name" -o "$TMP/$name" || die "could not download $from/$name"
        curl -q -fsSL --proto-redir '=https' "$from/SHA256SUMS" -o "$TMP/SHA256SUMS" || die "could not download $from/SHA256SUMS"
        ( cd "$TMP" && grep -F "  $name" SHA256SUMS | shasum -a 256 -c - >/dev/null 2>&1 ) \
            || die "$name does not match SHA256SUMS. Nothing was installed."
        archive=$TMP/$name
    fi
    mkdir "$TMP/unpacked"
    # -o: the files are root's, not those of whoever had that number where they were packed
    tar -xzof "$archive" -C "$TMP/unpacked"
    chmod 755 "$TMP/unpacked" "$TMP/unpacked/slonbase"
    new=$(as_user "$TMP/unpacked/slonbase" --version | awk '{print $2}')
    [ -n "$new" ] || die "the downloaded slonbase does not run on this Mac."

    say "Installing slonbase $new"
    old=
    [ -x "$BIN" ] && old=$(as_user "$BIN" --version | awk '{print $2}')
    # a database that a newer version has migrated can't go back
    if [ -n "$old" ] && older_than "$new" "$old"; then
        note "slonbase $old is installed, which is newer: keeping it."
    else
        mkdir -p /usr/local/bin /usr/local/share/doc/slonbase
        install -o root -g wheel -m 755 "$TMP/unpacked/slonbase" "$BIN"
        for f in LICENSE NOTICE THIRD-PARTY-LICENSES.md; do
            install -o root -g wheel -m 644 "$TMP/unpacked/$f" /usr/local/share/doc/slonbase/
        done
    fi

    # ---- PostgreSQL
    DATABASE_URL=${SLONBASE_DATABASE_URL:-}
    # what this script made, so that a rerun continues it and nothing else is taken over
    STATE=$DATA/.install-database
    if [ "$CONFIGURED" = yes ]; then
        say "slonbase is already set up here ($CONFIG): only installing the newest version"
    elif [ -n "$DATABASE_URL" ]; then
        say "Using the PostgreSQL database from SLONBASE_DATABASE_URL"
    else
        formula=$(as_user "$BREW" list --formula -1 \
            | grep -E '^postgresql@(1[5-9]|[2-9][0-9])$' | grep -E "@${PG_VERSION:-[0-9]+}\$" \
            | sort -t@ -k2,2n | tail -n 1 || true)
        if nc -z 127.0.0.1 5432 >/dev/null 2>&1; then
            [ -n "$formula" ] \
                || die "a server that isn't Homebrew's PostgreSQL 15 or newer listens on port 5432. Set SLONBASE_DATABASE_URL to a database of yours, or stop that server."
            say "PostgreSQL is already running"
            PG_PREFIX=$(as_user "$BREW" --prefix "$formula")
        else
            if [ -z "$formula" ]; then
                formula=postgresql@$PG_VERSION
                say "Installing PostgreSQL ($formula, with Homebrew)"
                as_user "$BREW" install "$formula"
            else
                say "PostgreSQL is already installed ($formula)"
            fi
            PG_PREFIX=$(as_user "$BREW" --prefix "$formula")
            as_user "$BREW" services start "$formula" >/dev/null
        fi
        tries=0
        until mac_psql -c 'SELECT 1' >/dev/null 2>&1; do
            tries=$((tries + 1))
            [ "$tries" -lt 30 ] || die "PostgreSQL does not let $MAC_USER in. Check: brew services info $formula, or set SLONBASE_DATABASE_URL."
            sleep 1
        done
        version_num=$(mac_psql -c 'SHOW server_version_num')
        [ "$version_num" -ge 150000 ] 2>/dev/null \
            || die "the PostgreSQL that answers is older than 15, which slonbase needs. Use SLONBASE_DATABASE_URL."
        [ -z "$PG_VERSION" ] || [ "$((version_num / 10000))" -eq "$PG_VERSION" ] \
            || die "the PostgreSQL on port 5432 is $((version_num / 10000)), not SLONBASE_PG_VERSION=$PG_VERSION. Stop it, or leave the variable out."
        # another server may hold the port (Postgres.app, a container): only Homebrew's is written to
        case $(mac_psql -c 'SHOW data_directory' 2>/dev/null || true) in
            /opt/homebrew/var/postgresql@*) ;;
            *) die "the server on port 5432 isn't Homebrew's PostgreSQL. Set SLONBASE_DATABASE_URL to a database of yours, or stop that server." ;;
        esac

        say "Creating the database role and database"
        role=$(mac_psql -c "SELECT 1 FROM pg_roles WHERE rolname = '$DB_USER'")
        owner=$(mac_psql -c "SELECT pg_get_userbyid(datdba) FROM pg_database WHERE datname = '$DB_NAME'")
        # the cluster too: another server may have a role and a database of the same names
        made="$DB_USER $DB_NAME $(mac_psql -c 'SELECT system_identifier FROM pg_control_system()')"
        if [ -e "$STATE" ] && [ "$(as_user cat "$STATE")" = "$made" ]; then
            note "Continuing an earlier install."
        elif [ "$role" = 1 ] || [ -n "$owner" ]; then
            die "the PostgreSQL role \"$DB_USER\" or database \"$DB_NAME\" already exists. Use other names (SLONBASE_DB_USER=..., SLONBASE_DB_NAME=...), or set SLONBASE_DATABASE_URL."
        fi
        as_user mkdir -p "$DATA"
        # written first, so that whatever fails next can be run again
        printf '%s\n' "$made" | as_user tee "$STATE" >/dev/null
        # Homebrew's PostgreSQL trusts local logins, so the role needs no password
        [ "$role" = 1 ] || mac_psql -c "CREATE ROLE \"$DB_USER\" LOGIN"
        [ -n "$owner" ] || mac_psql -c "CREATE DATABASE \"$DB_NAME\" OWNER \"$DB_USER\""
        port=$(mac_psql -c 'SHOW port')
        DATABASE_URL="postgres://$DB_USER@127.0.0.1:$port/$DB_NAME?sslmode=disable"
    fi

    # ---- first superuser
    EMAIL=${SLONBASE_EMAIL:-}
    [ "$CONFIGURED" = yes ] && EMAIL=
    as_user mkdir -p "$DATA" "$MAC_HOME/Library/LaunchAgents"
    # the log (with the setup link), backups and files are for this user only, as on Linux
    [ "$CONFIGURED" = yes ] || as_user chmod 700 "$DATA"
    # bootout returns before the server has stopped
    launchctl bootout "gui/$MAC_UID/slonbase" >/dev/null 2>&1 || true
    tries=0
    while launchctl print "gui/$MAC_UID/slonbase" >/dev/null 2>&1; do
        tries=$((tries + 1))
        [ "$tries" -lt 60 ] || die "the running slonbase does not stop. Check: launchctl print gui/$MAC_UID/slonbase"
        sleep 1
    done
    if [ "$CONFIGURED" = no ] && curl -q -fsS --max-time 5 http://127.0.0.1:8090/api/health >/dev/null 2>&1; then
        die "something else already answers on 127.0.0.1:8090. Stop it and run this again."
    fi
    # a generated password is kept until it has been shown, whatever fails in between
    PWFILE=$DATA/.install-password
    if [ -n "$EMAIL" ]; then
        say "Creating the first superuser"
        PASSWORD=${SLONBASE_PASSWORD:-}
        if [ -z "$PASSWORD" ]; then
            if [ ! -s "$PWFILE" ]; then
                random_hex 12 | as_user tee "$PWFILE" >/dev/null
                as_user chmod 600 "$PWFILE"
            fi
            PASSWORD=$(as_user cat "$PWFILE")
        fi
        # (in the environment, not the command line: the process list is world-readable)
        export RUST_LOG=warn SLONBASE_SUPERUSER_PASSWORD="$PASSWORD" SLONBASE_SETUP_DATABASE_URL="$DATABASE_URL"
        as_user "$BIN" setup --config "$CONFIG" \
            --storage-path "$DATA/storage" --backups-path "$DATA/backups" \
            --hooks-dir "$DATA/hooks" --migrations-dir "$DATA/migrations" \
            --projects-path "$DATA/projects" --email="$EMAIL"
        as_user rm -f "$STATE"
        # setup took the given one, so one kept from a failed attempt is no longer it. Only now:
        # until setup succeeds, the kept one may be the superuser's
        [ -z "${SLONBASE_PASSWORD:-}" ] || as_user rm -f "$PWFILE"
        unset RUST_LOG SLONBASE_SUPERUSER_PASSWORD SLONBASE_SETUP_DATABASE_URL
    fi

    # ---- the service
    say "Starting slonbase"
    # an agent that is already there may hold settings (environment variables) of the user's
    if [ ! -e "$PLIST" ]; then
        as_user tee "$PLIST" >/dev/null <<PLIST_END
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>slonbase</string>
  <key>ProgramArguments</key>
  <array>
    <string>$BIN</string>
    <string>serve</string>
  </array>
  <key>WorkingDirectory</key><string>$(xml_text "$DATA")</string>
  <key>Umask</key><integer>63</integer>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>$(xml_text "$DATA/slonbase.log")</string>
  <key>StandardErrorPath</key><string>$(xml_text "$DATA/slonbase.log")</string>
</dict>
</plist>
PLIST_END
    fi
    STARTED=no
    # (no login session, as over SSH alone: there is nothing to load the agent into)
    if launchctl print "gui/$MAC_UID" >/dev/null 2>&1; then
        launchctl bootstrap "gui/$MAC_UID" "$PLIST" || die "launchd did not start $PLIST."
        STARTED=yes
        tries=0
        until curl -q -fsS --max-time 5 http://127.0.0.1:8090/api/health >/dev/null 2>&1; do
            tries=$((tries + 1))
            if [ "$tries" -ge 30 ]; then
                # a configured one may listen elsewhere
                if [ "$CONFIGURED" = yes ] && launchctl print "gui/$MAC_UID/slonbase" | grep -q 'state = running'; then
                    note "It is running, but not answering on 127.0.0.1:8090. Check: $DATA/slonbase.log"
                    break
                fi
                die "slonbase does not answer on 127.0.0.1:8090. Check: $DATA/slonbase.log"
            fi
            sleep 1
        done
    fi

    say "slonbase is installed"
    if [ -n "$EMAIL" ]; then
        note "Dashboard:  http://127.0.0.1:8090/_/"
        note "Email:      $EMAIL"
    elif [ "$CONFIGURED" = yes ]; then
        note "Your configuration and data were left as they are."
    else
        note "Finish in the browser with the one-time link:  grep 'setup?token' $(shell_word "$DATA/slonbase.log")"
        if [ -n "${SLONBASE_DATABASE_URL:-}" ]; then
            note "The setup wizard asks for the database. Enter your connection URL."
        else
            note "The setup wizard asks for the database. Enter:  $DATABASE_URL"
        fi
    fi
    # (with neither, no superuser is known to have it: it stays for the next run)
    if [ -s "$PWFILE" ] && { [ -n "$EMAIL" ] || [ "$CONFIGURED" = yes ]; }; then
        # also when this rerun was given another: a configured install still has the kept one
        note "Password:   $(as_user cat "$PWFILE")   (generated; shown only now. Change it in Settings > Team)"
        as_user rm -f "$PWFILE"
    fi
    note "Config:     $CONFIG   Files and backups: $DATA"
    note "Upgrade:    run this command again"
    note "This Mac install is for development: run servers on Linux  ->  $BASE_URL/docs/deployment/"
    if [ "$STARTED" = no ]; then
        note "There is no login session to start it in. Run: cd $(shell_word "$DATA") && $BIN serve"
    fi
}

# ------------------------------------------------------------------ checks
# macOS's sudo keeps the caller's PATH, with folders that their account can write to: there, root
# runs only the system's own tools, from the first command on (Homebrew's are run by full path, as
# the user)
if [ -x /usr/bin/uname ] && [ "$(/usr/bin/uname -s)" = Darwin ]; then
    PATH=/usr/bin:/bin:/usr/sbin:/sbin
    export PATH
fi
[ "$(id -u)" -eq 0 ] || die "run this as root: curl -fsSL $BASE_URL/install.sh | sudo sh"

if [ "$(uname -s)" = Darwin ]; then
    # (no command may read the rest of a piped script; the email is asked on /dev/tty)
    macos_install </dev/null
    exit 0
fi

if command -v apt-get >/dev/null 2>&1; then
    PM=apt
elif command -v dnf >/dev/null 2>&1; then
    PM=dnf
else
    die "this installer supports Debian, Ubuntu, Fedora, RHEL, Rocky and Alma (apt or dnf). For other systems see $BASE_URL/docs/installation/ (Docker, plain binary)."
fi

case $(uname -m) in
    x86_64 | amd64) ;;
    aarch64 | arm64) ;;
    *) die "slonbase packages exist for x86_64 and aarch64, not $(uname -m)." ;;
esac

SYSTEMD=no
[ -d /run/systemd/system ] && SYSTEMD=yes

run_as() { # run_as <user> <command...>
    _user=$1
    shift
    # from the user's home: they can't always read the current directory
    ( cd "$(getent passwd "$_user" | cut -d: -f6)" && runuser -u "$_user" -- "$@" )
}

# (-w and the empty input: asked for a password, psql would otherwise read it from this script)
pg() { run_as postgres psql -w -X -qtA -v ON_ERROR_STOP=1 "$@" </dev/null; }

# the majors of the PostgreSQL servers installed here
server_majors() {
    for _bin in /usr/lib/postgresql/*/bin/postgres /usr/pgsql-*/bin/postgres /usr/bin/postgres; do
        [ -x "$_bin" ] || continue
        "$_bin" --version | sed -n 's/^postgres (PostgreSQL) \([0-9]*\).*/\1/p'
    done
}

# where postgresql.org keeps what install_pgdg needs for this system
pgdg_url() {
    (
        # shellcheck disable=SC1091
        . /etc/os-release
        _rpms=https://download.postgresql.org/pub/repos/yum/reporpms
        if [ "$PM" = apt ]; then
            echo "https://apt.postgresql.org/pub/repos/apt/dists/${VERSION_CODENAME:-unknown}-pgdg/Release"
        elif [ "$ID" = fedora ]; then
            echo "$_rpms/F-$VERSION_ID-$(uname -m)/pgdg-fedora-repo-latest.noarch.rpm"
        else
            echo "$_rpms/EL-${VERSION_ID%%.*}-$(uname -m)/pgdg-redhat-repo-latest.noarch.rpm"
        fi
    )
}
# asked before anything is installed: it serves only some releases (a system without curl yet
# finds out when it installs)
pgdg_available() { ! command -v curl >/dev/null 2>&1 || curl -fsSIL --connect-timeout 10 --max-time 20 "$(pgdg_url)" >/dev/null 2>&1; }

# Root's own folder for what a rerun needs: only root may own it, as what is in it is trusted
STATE_DIR=/var/lib/slonbase-install
# there while an install of PostgreSQL 18 from postgresql.org isn't finished: with its repository
# added, "the system's" PostgreSQL would be its newest
PGDG_MARKER=$STATE_DIR/postgresql-18
state_dir() {
    if [ -e "$STATE_DIR" ] || [ -L "$STATE_DIR" ]; then
        if [ -L "$STATE_DIR" ] || [ ! -d "$STATE_DIR" ] || [ "$(stat -c '%u %a' "$STATE_DIR")" != "0 700" ]; then
            die "$STATE_DIR is not a folder that only root owns (mode 700). Remove it and run this again."
        fi
    else
        ( umask 077 && mkdir "$STATE_DIR" )
    fi
}

# Adds postgresql.org's repository, the way its download page does, and installs PostgreSQL 18
install_pgdg() {
    note "Adding postgresql.org's package repository."
    state_dir
    : >"$PGDG_MARKER"
    if [ "$PM" = apt ]; then
        export DEBIAN_FRONTEND=noninteractive
        # (older postgresql-common imports the repository's key with gnupg)
        install_packages --no-install-recommends postgresql-common ca-certificates gnupg
        /usr/share/postgresql-common/pgdg/apt.postgresql.org.sh -y </dev/null
        install_packages postgresql-18
    else
        dnf install -y "$(pgdg_url)"
        # the distribution's module would hide postgresql.org's packages (Fedora has none)
        dnf -qy module disable postgresql >/dev/null 2>&1 || true
        install_packages postgresql18-server
    fi
}

download_failed() { # download_failed <file with the package manager's errors>
    if [ "$PM" = apt ]; then
        grep -Eq '^E: (Failed to fetch|Unable to fetch some archives)' "$1"
    else
        grep -Eq 'Error downloading packages|Failed to download|Cannot download|No more mirrors to try' "$1"
    fi
}

# Installs packages, downloading them first: a mirror that is out of date or briefly unreachable
# gets two more tries, with the package lists refreshed in between. Only the download is retried,
# and only when the package manager says that is what failed.
install_packages() { # install_packages <apt-get or dnf install arguments...>
    _errors=$(mktemp)
    _try=1
    while :; do
        _status=0
        # in English, for download_failed
        if [ "$PM" = apt ]; then
            LC_ALL=C apt-get install -y --download-only "$@" 2>"$_errors" || _status=$?
        else
            LC_ALL=C dnf install -y --downloadonly "$@" 2>"$_errors" || _status=$?
        fi
        cat "$_errors" >&2
        [ "$_status" -ne 0 ] || break
        if [ "$_try" -ge 3 ] || ! download_failed "$_errors"; then
            rm -f "$_errors"
            die "the packages could not be downloaded or resolved; the package manager's message is above."
        fi
        note "The download failed; refreshing the package lists and trying again."
        sleep $((_try * 5))
        _try=$((_try + 1))
        if [ "$PM" = apt ]; then
            apt-get update -q || true
        else
            dnf clean expire-cache || true
        fi
    done
    rm -f "$_errors"
    if [ "$PM" = apt ]; then
        apt-get install -y "$@"
    else
        dnf install -y "$@"
    fi
}

start_service() { # start_service <name>
    if [ "$SYSTEMD" = yes ]; then
        systemctl enable "$1" >/dev/null 2>&1 || true
        systemctl start "$1"
    elif command -v service >/dev/null 2>&1; then
        service "$1" start >/dev/null 2>&1 || true
    fi
}

service_runs() { # service_runs <name>
    if [ "$SYSTEMD" = yes ]; then
        systemctl is-active --quiet "$1"
    else
        command -v service >/dev/null 2>&1 && service "$1" status >/dev/null 2>&1
    fi
}

service_enabled() { [ "$SYSTEMD" = yes ] && systemctl is-enabled --quiet "$1" 2>/dev/null; }

# whether postgresql.org's server of a major has a database cluster
pgdg_has_data() { [ -s "/var/lib/pgsql/$1/data/PG_VERSION" ]; }

# whether the distribution's server has one, wherever its unit says it is
own_has_data() {
    _dir=
    if [ "$SYSTEMD" = yes ]; then
        _dir=$(systemctl show -p Environment postgresql.service 2>/dev/null \
            | tr ' ' '\n' | sed -n 's/^Environment=//; s/^PGDATA=//p' | tail -n 1)
    fi
    [ -s "${_dir:-/var/lib/pgsql/data}/PG_VERSION" ]
}

# The major of postgresql.org's to use when none is asked for and nothing answers: the newest
# that runs, or else the newest with data (nothing when there is neither)
pgdg_in_use() {
    _running=
    _data=
    for _major in $(server_majors | sort -n); do
        { [ "$_major" -ge 15 ] && [ -x "/usr/pgsql-$_major/bin/postgresql-$_major-setup" ]; } || continue
        if service_runs "postgresql-$_major"; then
            _running=$_major
        elif pgdg_has_data "$_major"; then
            _data=$_major
        fi
    done
    printf '%s\n' "${_running:-$_data}"
}

# Whether postgresql.org's service of a major is the one to start on the Red Hat family, where
# the distribution's server may be installed beside it
pgdg_serves() { # pgdg_serves <major>
    [ -x "/usr/pgsql-$1/bin/postgresql-$1-setup" ] || return 1
    [ -x /usr/bin/postgresql-setup ] || return 0
    _own=$(/usr/bin/postgres --version 2>/dev/null | sed -n 's/^postgres (PostgreSQL) \([0-9]*\).*/\1/p')
    # a version asked for that the distribution's isn't
    [ -z "$PG_VERSION" ] || [ "$_own" = "$1" ] || return 0
    # whichever is active, even one that doesn't answer yet
    ! service_runs "postgresql-$1" || return 0
    ! service_runs postgresql || return 1
    if [ "$_own" != "$1" ]; then
        # a server of this major answers, or the distribution's is too old to be used
        if [ -n "${running:-}" ] || [ "${_own:-0}" -lt 15 ]; then
            return 0
        fi
    fi
    # neither is active: the one with data, as a server without any can't start
    if pgdg_has_data "$1"; then
        own_has_data || return 0
    else
        ! own_has_data || return 1
    fi
    # both or neither: the one that is enabled, else the distribution's
    ! service_enabled postgresql || return 1
    service_enabled "postgresql-$1"
}

# "major name" of a cluster that Debian still has configured, of another major than 18
other_cluster() {
    for _conf in /etc/postgresql/[0-9]*/*/postgresql.conf; do
        [ -f "$_conf" ] || continue
        _dir=${_conf%/postgresql.conf}
        _major=${_dir%/*}
        _major=${_major##*/}
        if [ "$_major" != 18 ]; then
            echo "$_major ${_dir##*/}"
            return 0
        fi
    done
}

# ------------------------------------------------------------------ PostgreSQL to install
DATABASE_URL=${SLONBASE_DATABASE_URL:-}
# what a system whose PostgreSQL is older than 15 can do
PG_ADVICE="Install a newer one from https://www.postgresql.org/download/linux/ (or use SLONBASE_DATABASE_URL) and run this again."
DB_PASSWORD=
CONFIGURED=no
[ -s "$CONFIG" ] && grep -q '^url' "$CONFIG" 2>/dev/null && CONFIGURED=yes

have_server() {
    ls /usr/lib/postgresql/*/bin/postgres >/dev/null 2>&1 \
        || ls /usr/pgsql-*/bin/postgres >/dev/null 2>&1 \
        || command -v postgres >/dev/null 2>&1 \
        || [ -x /usr/bin/postgresql-setup ]
}

# The major version of the PostgreSQL server this system would install (nothing when it can't be
# told: the install then fails on its own, with the package manager's message).
pg_candidate() {
    if [ "$PM" = apt ]; then
        # a failed update leaves the lists as they were; the install below runs it again and stops
        # with apt's own message
        DEBIAN_FRONTEND=noninteractive apt-get update -q >/dev/null || true
        _v=$(LC_ALL=C apt-cache policy postgresql | sed -n 's/^ *Candidate: *//p')
        _v=${_v#*:}
        printf '%s\n' "${_v%%[!0-9]*}"
    else
        _v=$(dnf -q repoquery --latest-limit=1 --queryformat '%{version}\n' postgresql-server 2>/dev/null | head -n 1)
        printf '%s\n' "${_v%%.*}"
    fi
}

# ------------------------------------------------------------------ the choices
if [ "$CONFIGURED" = no ] && can_ask; then
    ask_database
    DATABASE_URL=${SLONBASE_DATABASE_URL:-}
fi
# what to do about a version that can't be had
PG_HINT="Leave SLONBASE_PG_VERSION out"
if [ "$CONFIGURED" = no ] && [ -z "$DATABASE_URL" ] && [ -z "$PG_VERSION" ] && [ -f "$PGDG_MARKER" ] \
    && { ! have_server || server_majors | grep -qx 18; }; then
    _sources=
    for _list in /etc/apt/sources.list.d/pgdg.sources /etc/apt/sources.list.d/pgdg.list; do
        [ ! -f "$_list" ] || _sources=" and $_list"
    done
    note "Continuing an earlier install of PostgreSQL 18 (to choose again, remove $PGDG_MARKER$_sources)."
    PG_VERSION=18
    PG_HINT="An earlier run chose 18: to choose again, remove $PGDG_MARKER"
fi
PGDG=no
PLANNED="your database"
if [ -n "$DATABASE_URL" ] && [ -n "$PG_VERSION" ]; then
    note "SLONBASE_PG_VERSION is not used with a database of yours."
    PG_VERSION=
fi
[ "$CONFIGURED" = yes ] || check_pg_version
if [ "$CONFIGURED" = no ] && [ -z "$DATABASE_URL" ] && have_server; then
    majors=$(server_majors)
    PLANNED="already on this machine"
    running=$(as_number "$(pg -d postgres -c 'SHOW server_version_num' 2>/dev/null || true)")
    # the server that answers, or else the newest one installed
    if [ -n "$running" ]; then
        newest=$((running / 10000))
    else
        newest=$(printf '%s\n' "$majors" | sort -n | tail -n 1)
    fi
    [ "${newest:-15}" -ge 15 ] \
        || die "the PostgreSQL on this machine is $newest, and slonbase needs 15 or newer. $PG_ADVICE Nothing was installed."
    if [ -n "$PG_VERSION" ] && ! printf '%s\n' "$majors" | grep -qx "$PG_VERSION"; then
        die "SLONBASE_PG_VERSION=$PG_VERSION, but this machine already has PostgreSQL $(printf '%s' "$majors" | tr '\n' ' '). $PG_HINT, or use SLONBASE_DATABASE_URL."
    fi
    if [ -n "$PG_VERSION" ] && [ -n "$running" ] && [ "$((running / 10000))" -ne "$PG_VERSION" ]; then
        die "the PostgreSQL that runs here is $((running / 10000)), not SLONBASE_PG_VERSION=$PG_VERSION. $PG_HINT, or use SLONBASE_DATABASE_URL. Nothing was installed."
    fi
fi

# before anything is installed: a system whose PostgreSQL is older than 15 would end up with it
# installed and the install dead at the version check
if [ "$CONFIGURED" = no ] && [ -z "$DATABASE_URL" ] && ! have_server; then
    say "Checking the PostgreSQL this system would install"
    # RHEL 8 and 9 ship PostgreSQL as module streams, and 9's default (13) is too old (Fedora has no
    # module streams: nothing changes there)
    if [ "$PM" = dnf ] && dnf module enable -y postgresql:16 >/dev/null 2>&1; then
        note "Chose the postgresql:16 module stream."
        LEFT_BEHIND="The postgresql:16 module stream stays chosen (undo: dnf module reset postgresql)."
    fi
    candidate=$(pg_candidate)
    case $candidate in
        *[!0-9]*) candidate= ;;
    esac
    [ -z "$candidate" ] || note "PostgreSQL $candidate."
    PGDG_HAS_IT=no
    cluster=
    [ "$PM" != apt ] || cluster=$(other_cluster)
    if [ -n "$cluster" ] && [ "$PG_VERSION" = 18 ]; then
        die "PostgreSQL ${cluster% *} still has a cluster configured here, and 18 would not work beside it. Remove it with: pg_dropcluster $cluster (this deletes its data), or reinstall that version, or set SLONBASE_DATABASE_URL. Nothing was installed."
    fi
    if [ -z "$cluster" ] && [ "${candidate:-0}" != 18 ] && { [ "$PG_VERSION" = 18 ] || { [ -z "$PG_VERSION" ] && can_ask; }; }; then
        ! pgdg_available || PGDG_HAS_IT=yes
    fi
    if [ -z "$PG_VERSION" ] && [ "$PGDG_HAS_IT" = yes ] && can_ask; then
        if [ -z "$candidate" ] || [ "$candidate" -ge 15 ]; then
            choose "Which PostgreSQL should be installed?" "This system's${candidate:+ (PostgreSQL $candidate)}" \
                "PostgreSQL 18, from postgresql.org (adds its package repository)"
            [ "$CHOICE" = 1 ] || PG_VERSION=18
        else
            choose "This system's PostgreSQL is $candidate, and slonbase needs 15 or newer." \
                "PostgreSQL 18, from postgresql.org (adds its package repository)" "Stop here"
            [ "$CHOICE" = 1 ] || cancelled
            PG_VERSION=18
        fi
    fi
    # (when the system's can't be told, it is checked again once it runs)
    if [ -z "$PG_VERSION" ] || [ "$PG_VERSION" = "$candidate" ] \
        || { [ -z "$candidate" ] && [ "$PG_VERSION" != 18 ]; }; then
        if [ -n "$candidate" ]; then
            [ "$candidate" -ge 15 ] \
                || die "this system installs PostgreSQL $candidate, and slonbase needs 15 or newer. Nothing was installed. $PG_ADVICE Where postgresql.org has packages for this system, SLONBASE_PG_VERSION=18 installs one."
            PLANNED="PostgreSQL $candidate, this system's"
        else
            note "Could not tell which version it is; it is checked again once it runs."
            PLANNED="this system's"
        fi
    elif [ "$PG_VERSION" = 18 ]; then
        [ "$PGDG_HAS_IT" = yes ] \
            || die "postgresql.org has no packages for this system (or could not be reached), so PostgreSQL 18 can't be installed here. $PG_HINT. Nothing was installed."
        PGDG=yes
        PLANNED="PostgreSQL 18, from postgresql.org"
    else
        can=
        [ "$candidate" -lt 15 ] || can="$candidate (what this system ships)"
        if [ "$candidate" != 18 ] && [ -z "$cluster" ] && pgdg_available; then
            can="18${can:+ or $can}"
        fi
        die "SLONBASE_PG_VERSION=$PG_VERSION can't be installed here${can:+: it can be $can}. Nothing was installed. $PG_HINT, or use SLONBASE_DATABASE_URL."
    fi
fi

if [ "$CONFIGURED" = no ] && can_ask; then
    ask_superuser
    confirm "$PLANNED"
fi

# whether this script (or the slonbase package's recommendation) brought the server in: only a
# server that wasn't here before gets its data folder set up below
HAD_SERVER=no
have_server && HAD_SERVER=yes

# ------------------------------------------------------------------ slonbase
# first, so that a failed download creates nothing in PostgreSQL (on dnf, the check above has
# already chosen the postgresql:16 module stream, which installs nothing)
say "Installing slonbase"
LEFT_BEHIND=
# with a database of its own given, the package's recommended PostgreSQL server isn't wanted (apt
# is always told so: PostgreSQL is installed below when it is wanted)
WEAK_DEPS=
# nor is it when postgresql.org's is about to be installed, or a server is already here: the
# distribution's would be started in its place
if [ -n "$DATABASE_URL" ] || [ "$PGDG" = yes ] || [ "$HAD_SERVER" = yes ]; then
    WEAK_DEPS=--setopt=install_weak_deps=False
fi
if [ -n "${SLONBASE_PACKAGE:-}" ]; then
    case $PM in
        apt) install_packages --no-install-recommends "$SLONBASE_PACKAGE" ;;
        dnf) install_packages ${WEAK_DEPS:+"$WEAK_DEPS"} "$SLONBASE_PACKAGE" ;;
    esac
elif [ "$PM" = apt ]; then
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -q
    install_packages --no-install-recommends curl ca-certificates gnupg
    curl -fsSL "$BASE_URL/slonbase.gpg" -o /usr/share/keyrings/slonbase.gpg
    curl -fsSL "$BASE_URL/slonbase.list" -o /etc/apt/sources.list.d/slonbase.list
    apt-get update -q
    install_packages --no-install-recommends slonbase
else
    curl -fsSL "$BASE_URL/slonbase.repo" -o /etc/yum.repos.d/slonbase.repo
    install_packages ${WEAK_DEPS:+"$WEAK_DEPS"} slonbase
fi
command -v slonbase >/dev/null 2>&1 || die "the slonbase package did not install."
note "$(slonbase --version)"

# ------------------------------------------------------------------ PostgreSQL

if [ "$CONFIGURED" = yes ]; then
    say "slonbase is already set up here ($CONFIG): only installing the newest package"
elif [ -n "$DATABASE_URL" ]; then
    say "Using the PostgreSQL database from SLONBASE_DATABASE_URL"
    note "No PostgreSQL is installed on this machine."
else
    if have_server; then
        say "PostgreSQL is already installed"
    elif [ "$PGDG" = yes ]; then
        say "Installing PostgreSQL 18"
        install_pgdg
    else
        say "Installing PostgreSQL"
        if [ "$PM" = apt ]; then
            export DEBIAN_FRONTEND=noninteractive
            apt-get update -q
            install_packages postgresql
        else
            # (the module stream was enabled above)
            install_packages postgresql-server
        fi
    fi
    # also when the server came in as the slonbase package's recommendation: a fresh one has no
    # data folder yet, and the service won't start without it. A server that was already here is
    # left alone: its data may be elsewhere (PGDATA in a systemd drop-in), and postgresql-setup
    # would refuse that folder
    # postgresql.org's RPMs keep each major apart, with a service and a setup tool of its own
    PG_SERVICE=postgresql
    PG_STATUS=postgresql
    if [ "$PM" = dnf ]; then
        # the one asked for, else the one that answers, else the one in use, else the newest
        major=$PG_VERSION
        [ -n "$major" ] || [ -z "${running:-}" ] || major=$((running / 10000))
        [ -n "$major" ] || major=$(pgdg_in_use)
        [ -n "$major" ] || major=$(server_majors | sort -n | tail -n 1)
        if [ -n "$major" ] && pgdg_serves "$major"; then
            PG_SERVICE=postgresql-$major
            PG_STATUS=$PG_SERVICE
            # (also when an earlier run stopped between installing it and this)
            if { [ "$HAD_SERVER" = no ] || [ -f "$PGDG_MARKER" ]; } && [ ! -s "/var/lib/pgsql/$major/data/PG_VERSION" ]; then
                "/usr/pgsql-$major/bin/postgresql-$major-setup" initdb
            fi
        fi
    fi
    if [ "$PM" = dnf ] && [ "$HAD_SERVER" = no ] && [ -x /usr/bin/postgresql-setup ] \
        && [ ! -s /var/lib/pgsql/data/PG_VERSION ]; then
        postgresql-setup --initdb
    fi

    start_service "$PG_SERVICE"
    # a freshly started server takes a moment to accept connections
    tries=0
    until pg -d postgres -c 'SELECT 1' >/dev/null 2>&1; do
        tries=$((tries + 1))
        [ "$tries" -lt 30 ] || die "PostgreSQL does not answer, or asks the postgres account for a password. Check: systemctl status $PG_STATUS, or set SLONBASE_DATABASE_URL."
        sleep 1
    done

    version=$(pg -d postgres -c 'SHOW server_version_num')
    shown=$(pg -d postgres -c 'SHOW server_version')
    [ "$version" -ge 150000 ] 2>/dev/null \
        || die "PostgreSQL $shown is older than 15, which slonbase needs. $PG_ADVICE"
    [ -z "$PG_VERSION" ] || [ "$((version / 10000))" -eq "$PG_VERSION" ] \
        || die "the PostgreSQL that answers is $shown, not SLONBASE_PG_VERSION=$PG_VERSION. $PG_HINT, or use SLONBASE_DATABASE_URL."
    note "PostgreSQL $shown is running."
    rm -f "$PGDG_MARKER"

    say "Creating the database role and database"
    # not in /etc/slonbase, which the package gives to the slonbase user (and so does the service
    # that is already running): root writes and reads this file, so only root may own its folder
    STATE=$STATE_DIR/install.env
    state_dir
    [ ! -L "$STATE" ] || die "$STATE is a symbolic link. Remove it and run this again."
    if [ ! -e "$STATE" ] && [ -f /etc/slonbase/install.env ]; then
        # the slonbase service user can write there, so its content is not trusted
        die "an earlier version of this script left /etc/slonbase/install.env. If you trust it, move it with: install -m 600 -o root /etc/slonbase/install.env $STATE && rm /etc/slonbase/install.env . Otherwise remove it (and the role \"$DB_USER\", if it was created) and run this again."
    fi
    role_exists=$(pg -d postgres -c "SELECT 1 FROM pg_roles WHERE rolname = '$DB_USER'")
    db_exists=$(pg -d postgres -c "SELECT 1 FROM pg_database WHERE datname = '$DB_NAME'")
    if [ -s "$STATE" ]; then
        # an earlier run created them and stopped before setup finished: reuse its password
        saved_user=$(sed -n 's/^DB_USER=//p' "$STATE")
        saved_name=$(sed -n 's/^DB_NAME=//p' "$STATE")
        DB_PASSWORD=$(sed -n 's/^DB_PASSWORD=//p' "$STATE")
        case $DB_PASSWORD in
            *[!0-9a-f]*) die "the password in $STATE is not one this script made. Remove $STATE (and the role, if it was created) and run this again." ;;
        esac
        if [ "$saved_user" != "$DB_USER" ] || [ "$saved_name" != "$DB_NAME" ] || [ -z "$DB_PASSWORD" ]; then
            die "$STATE is from an install of role \"$saved_user\" and database \"$saved_name\". Run with SLONBASE_DB_USER=$saved_user SLONBASE_DB_NAME=$saved_name, or remove $STATE."
        fi
        note "Continuing an earlier install (the role's password is in $STATE)."
    elif [ "$role_exists" = 1 ]; then
        die "the PostgreSQL role \"$DB_USER\" already exists, and its password is not mine to change. Use another name (SLONBASE_DB_USER=...), or point slonbase at your own database with SLONBASE_DATABASE_URL=postgres://user:pass@127.0.0.1:5432/dbname"
    elif [ "$db_exists" = 1 ]; then
        die "the PostgreSQL database \"$DB_NAME\" already exists. Use another name (SLONBASE_DB_NAME=...), or point slonbase at it with SLONBASE_DATABASE_URL=..."
    else
        DB_PASSWORD=$(random_hex 24)
        # written before the role exists, so the password survives whatever fails next
        ( umask 077 && printf 'DB_USER=%s\nDB_NAME=%s\nDB_PASSWORD=%s\n' "$DB_USER" "$DB_NAME" "$DB_PASSWORD" >"$STATE" )
    fi
    role_created=
    if [ "$role_exists" != 1 ]; then
        pg -d postgres -c "CREATE ROLE \"$DB_USER\" LOGIN"
        role_created=yes
    fi
    # only for a role without a password: this run's, or that of a run stopped before it set
    # one. psql hashes the password before it sends it, so the server's log doesn't get it;
    # setsid leaves psql no terminal, so it reads it from stdin, not from a command line, which
    # shows in the process list
    no_password=$(pg -d postgres -c "SELECT rolpassword IS NULL FROM pg_authid WHERE rolname = '$DB_USER'")
    if [ "$no_password" = t ] && ! errors=$(printf '%s\n%s\n' "$DB_PASSWORD" "$DB_PASSWORD" \
        | run_as postgres setsid -w psql -X -q -v ON_ERROR_STOP=1 -d postgres -c "\\password \"$DB_USER\"" 2>&1); then
        [ -z "$role_created" ] || pg -d postgres -c "DROP ROLE \"$DB_USER\""
        case $errors in
            *"password type is not a plain text"*)
                die "this PostgreSQL server refuses a hashed password (the credcheck extension does, unless set otherwise), and this script doesn't send one in clear text. Either allow hashed passwords and run this again:
    sudo -u postgres psql -c 'ALTER SYSTEM SET credcheck.encrypted_password_allowed = on' -c 'SELECT pg_reload_conf()'
or make the role and database yourself and run this with SLONBASE_DATABASE_URL=postgres://user:pass@127.0.0.1:5432/dbname" ;;
        esac
        errors=$(printf '%s\n' "$errors" | sed -e 's/Enter new password for user "[^"]*": //' -e 's/Enter it again: //' -e '/^$/d')
        die "the password of the role \"$DB_USER\" couldn't be set: $errors"
    fi
    if [ "$db_exists" != 1 ]; then
        pg -d postgres -c "CREATE DATABASE \"$DB_NAME\" OWNER \"$DB_USER\""
    fi
    note "Role \"$DB_USER\" and database \"$DB_NAME\" are ready (a generated password, kept in $CONFIG)."

    # Red Hat's default pg_hba.conf has TCP logins on localhost use "ident", which has no
    # password. Rather than change those lines for everyone, put password rules for this role
    # and database first (the first matching line wins)
    if [ "$PM" = dnf ]; then
        hba=$(pg -d postgres -c 'SHOW hba_file')
        if ! grep -q "^host[[:space:]]\{1,\}${DB_NAME}[[:space:]]\{1,\}${DB_USER}[[:space:]]" "$hba"; then
            cp -p "$hba" "$hba.slonbase.bak"
            {
                printf '# slonbase: password logins for its own role and database\n'
                printf 'host %s %s 127.0.0.1/32 scram-sha-256\n' "$DB_NAME" "$DB_USER"
                printf 'host %s %s ::1/128 scram-sha-256\n' "$DB_NAME" "$DB_USER"
                cat "$hba.slonbase.bak"
            } >"$hba"
            pg -d postgres -c 'SELECT pg_reload_conf()' >/dev/null
            note "Password logins for \"$DB_USER\" on localhost added to $hba (the original is $hba.slonbase.bak)."
        fi
    fi

    port=$(pg -d postgres -c 'SHOW port')
    DATABASE_URL="postgres://$DB_USER:$DB_PASSWORD@127.0.0.1:$port/$DB_NAME?sslmode=disable"
fi

# ------------------------------------------------------------------ first superuser
EMAIL=${SLONBASE_EMAIL:-}
[ "$CONFIGURED" = yes ] && EMAIL=

if [ -n "$EMAIL" ]; then
    say "Creating the first superuser"
    PASSWORD=${SLONBASE_PASSWORD:-$(random_hex 12)}
    # the service is in setup mode (no database yet); setup writes the configuration itself
    if [ "$SYSTEMD" = yes ]; then
        systemctl stop slonbase >/dev/null 2>&1 || true
    fi
    # secrets travel in the environment, not the command line (the process list is world-readable)
    (
        export RUST_LOG=warn SLONBASE_SUPERUSER_PASSWORD="$PASSWORD" SLONBASE_SETUP_DATABASE_URL="$DATABASE_URL"
        # the folders are the service's (packaging/slonbase.service): setup writes them into the
        # configuration, so a command run by hand with it uses the same ones
        run_as slonbase slonbase setup --config "$CONFIG" \
            --storage-path /var/lib/slonbase/storage --backups-path /var/lib/slonbase/backups \
            --hooks-dir /var/lib/slonbase/hooks --migrations-dir /var/lib/slonbase/migrations \
            --projects-path /var/lib/slonbase/projects --email="$EMAIL"
    )
    # the password is in the configuration now
    rm -rf /var/lib/slonbase-install
    if [ "$SYSTEMD" = yes ]; then
        systemctl start slonbase
        tries=0
        until curl -fsS http://127.0.0.1:8090/api/health >/dev/null 2>&1; do
            tries=$((tries + 1))
            [ "$tries" -lt 30 ] || die "slonbase does not answer on 127.0.0.1:8090. Check: journalctl -u slonbase"
            sleep 1
        done
    fi
fi

# ------------------------------------------------------------------ done
say "slonbase is installed"
if [ -n "$EMAIL" ]; then
    note "Dashboard:  http://127.0.0.1:8090/_/   (from another machine: ssh -L 8090:127.0.0.1:8090 <this-server>)"
    note "Email:      $EMAIL"
    if [ -z "${SLONBASE_PASSWORD:-}" ]; then
        note "Password:   $PASSWORD   (generated; shown only now. Change it in Settings > Team)"
    fi
elif [ "$CONFIGURED" = yes ]; then
    if [ "$SYSTEMD" = yes ]; then
        systemctl restart slonbase >/dev/null 2>&1 || true
    fi
    note "Your configuration and data were left as they are."
    # an earlier run that was finished in the browser left the role's password here
    if [ -d /var/lib/slonbase-install ] && [ ! -L /var/lib/slonbase-install ]; then
        rm -rf /var/lib/slonbase-install
    fi
else
    note "Finish in the browser with the one-time link:"
    note "    journalctl -u slonbase | grep 'setup?token'"
    if [ -n "${SLONBASE_DATABASE_URL:-}" ]; then
        note "The setup wizard asks for the database. Enter your connection URL."
    fi
    if [ -n "$DB_PASSWORD" ]; then
        note "The setup wizard asks for the database. Enter:"
        note "    $DATABASE_URL"
        note "The role's password is also kept in /var/lib/slonbase-install (root only). Once the"
        note "wizard has finished, run this script again or remove that folder: rm -rf /var/lib/slonbase-install"
    fi
fi
note "Config:     $CONFIG   Files and backups: /var/lib/slonbase"
note "Next:        put a reverse proxy with HTTPS in front  ->  $BASE_URL/docs/deployment/"
if [ -z "${SLONBASE_PACKAGE:-}" ]; then
    note "Upgrade:     apt upgrade / dnf upgrade (the repository was added)"
fi
if [ "$SYSTEMD" != yes ]; then
    note "This machine has no systemd, so nothing was started. Run: slonbase serve --config $CONFIG"
fi
