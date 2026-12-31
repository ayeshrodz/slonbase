#!/bin/sh
# Runs site/install.sh on a Mac the way a person does (piped into `sudo sh`), against the
# published releases:
#
#   A. an archive that doesn't match SHA256SUMS installs nothing;
#   B. a link where root would write stops the install;
#   C. a fresh install sets up PostgreSQL, a role and a database, slonbase and the first
#      superuser, and the launchd agent answers, without running tools from the caller's PATH;
#   D. a rerun keeps the configuration and the data;
#   E. an older version doesn't replace a newer one;
#   F. on a terminal it asks first: saying no installs nothing (run before C), and choosing
#      PostgreSQL 18 and a password installs those (run last, after removing what C made).
#
#   scripts/installer-test/macos.sh
#
# It changes the machine (Homebrew packages, /usr/local/bin, ~/slonbase, a launchd agent): run it
# on a throwaway one, such as a CI runner, with sudo that asks no password.
set -eu

[ "$(uname -s)" = Darwin ] || { echo "this test is for macOS" >&2; exit 1; }
root=$(cd "$(dirname "$0")/../.." && pwd)
work=$(mktemp -d)
health=http://127.0.0.1:8090/api/health
config=$HOME/slonbase/slonbase.toml
password=

step() { printf '\n######## %s\n' "$*"; }
fail() { printf '\nFAIL: %s\n' "$*" >&2; exit 1; }
# piped, as in the documented command: nothing in the script may read the rest of it as input
installer() { # installer [VAR=value...]
    # shellcheck disable=SC2002  # a real pipe, not a redirected file
    cat "$root/site/install.sh" | sudo env SLONBASE_YES=1 "$@" sh
}
sign_in() {
    curl -fsS -X POST http://127.0.0.1:8090/api/collections/_superusers/auth-with-password \
        -H 'content-type: application/json' \
        -d "{\"identity\":\"a@example.com\",\"password\":\"$password\"}" >/dev/null
}

step "A. a wrong checksum installs nothing"
bad=$work/releases/v9.9.9
mkdir -p "$bad"
echo "not slonbase" >"$bad/slonbase-9.9.9-macos-arm64.tar.gz"
printf '%064d  slonbase-9.9.9-macos-arm64.tar.gz\n' 0 >"$bad/SHA256SUMS"
chmod -R a+rX "$work"
if installer SLONBASE_VERSION=9.9.9 SLONBASE_DOWNLOAD_URL="file://$work/releases" \
    SLONBASE_EMAIL=a@example.com >"$work/a.log" 2>&1; then
    cat "$work/a.log"; fail "the installer accepted a wrong checksum"
fi
grep -q "does not match SHA256SUMS" "$work/a.log" || { cat "$work/a.log"; fail "no explanation"; }
[ ! -e /usr/local/bin/slonbase ] || fail "a binary was installed"
[ ! -e "$config" ] || fail "a configuration was written"
echo "ok: refused, nothing installed"

step "B. root writes through no link"
sudo mkdir -p /usr/local/share/doc "$work/elsewhere"
sudo ln -s "$work/elsewhere" /usr/local/share/doc/slonbase
if installer >"$work/link.log" 2>&1; then
    cat "$work/link.log"; fail "the installer wrote through a link"
fi
grep -q "is a symbolic link" "$work/link.log" || { cat "$work/link.log"; fail "no explanation"; }
sudo rm /usr/local/share/doc/slonbase
[ -z "$(ls -A "$work/elsewhere")" ] || fail "something was written through the link"
echo "ok: refused"

# on a terminal, answering the questions (the script still arrives through a pipe)
guided() { # guided <question> <answer>...
    python3 "$root/scripts/installer-test/answer.py" "$@" -- sh -c "cat '$root/site/install.sh' | sudo sh"
}
# (which questions come depends on whether Homebrew already has a PostgreSQL slonbase can use)
have_formula() { /opt/homebrew/bin/brew list --formula -1 | grep -qE '^postgresql@(1[5-9]|[2-9][0-9])$'; }

step "F1. saying no installs nothing"
set -- "Choice [1]" ""
have_formula || set -- "$@" "Choice [1]" ""
guided "$@" "Superuser email" a@example.com "Password (Enter" "" "Continue? [Y/n]" n \
    >"$work/no.log" 2>&1 || { cat "$work/no.log"; fail "cancelling failed"; }
grep -q "Nothing was installed" "$work/no.log" || { cat "$work/no.log"; fail "it didn't say it stopped"; }
[ ! -e /usr/local/bin/slonbase ] || fail "a binary was installed"
[ ! -e "$config" ] || fail "a configuration was written"
echo "ok: nothing installed"

step "F1b. a server that isn't Homebrew's holds port 5432: nothing is installed"
python3 -c 'import socket,time; s=socket.create_server(("127.0.0.1",5432)); time.sleep(600)' &
listener=$!
sleep 2
status=0
installer SLONBASE_EMAIL=a@example.com >"$work/port.log" 2>&1 || status=$?
kill "$listener"
[ "$status" -ne 0 ] || { cat "$work/port.log"; fail "the installer went on"; }
grep -q "Nothing was installed" "$work/port.log" || { cat "$work/port.log"; fail "no explanation"; }
[ ! -e /usr/local/bin/slonbase ] || fail "a binary was installed"
echo "ok: refused, nothing installed"

# (needs a Homebrew PostgreSQL to run psql with: only ever installed for this on a CI runner)
if [ "${CI:-}" = true ]; then
    step "F1c. a server on port 5432 that wants a password: psql never prompts"
    added=
    if ! have_formula; then
        /opt/homebrew/bin/brew install -q postgresql@16 >/dev/null
        added=1
    fi
    cat >"$work/wants-password.py" <<'PY'
import socket, struct
server = socket.create_server(("127.0.0.1", 5432))
while True:
    client, _ = server.accept()
    message = client.recv(8192)
    while len(message) == 8:  # a request for TLS or GSS encryption
        client.sendall(b"N")
        message = client.recv(8192)
    client.sendall(b"R" + struct.pack(">II", 8, 3))  # "send a password"
    client.close()
PY
    python3 "$work/wants-password.py" &
    listener=$!
    sleep 2
    status=0
    python3 "$root/scripts/installer-test/answer.py" -- \
        sh -c "cat '$root/site/install.sh' | sudo env SLONBASE_YES=1 SLONBASE_EMAIL=a@example.com sh" \
        >"$work/password.log" 2>&1 || status=$?
    kill "$listener"
    [ "$status" -ne 0 ] || { cat "$work/password.log"; fail "the installer went on"; }
    if grep -q "Password for user" "$work/password.log"; then cat "$work/password.log"; fail "psql prompted"; fi
    grep -q "does not let" "$work/password.log" || { cat "$work/password.log"; fail "no explanation"; }
    [ ! -e /usr/local/bin/slonbase ] || fail "a binary was installed"
    # step C installs it itself
    [ -z "$added" ] || /opt/homebrew/bin/brew uninstall -q postgresql@16
    echo "ok: refused without a prompt"
fi

step "C. a fresh install"
# tools of the same names in a folder of the user's, first in PATH: root must not run them
mkdir "$work/shadow"
for tool in curl tar shasum install mktemp id uname; do
    printf '#!/bin/sh\ntouch %s\nexit 1\n' "$work/shadowed" >"$work/shadow/$tool"
    chmod +x "$work/shadow/$tool"
done
# no password given, as in the documented command: the script makes one
installer PATH="$work/shadow:$PATH" SLONBASE_EMAIL=a@example.com >"$work/b.log" 2>&1 || { cat "$work/b.log"; fail "the install failed"; }
[ ! -e "$work/shadowed" ] || fail "root ran a tool from the caller's PATH"
password=$(sed -n 's/^ *Password: *\([0-9a-f]*\) .*/\1/p' "$work/b.log")
[ -n "$password" ] || fail "no password was shown"
curl -fsS "$health" >/dev/null || fail "slonbase does not answer"
sign_in || fail "the superuser can't sign in"
[ "$(stat -f '%Su %Lp' "$config")" = "$(id -un) 600" ] || fail "the configuration is $(stat -f '%Su %Lp' "$config")"
[ "$(stat -f '%Su' /usr/local/bin/slonbase)" = root ] || fail "the binary is not root's"
launchctl print "gui/$(id -u)/slonbase" >/dev/null || fail "no launchd agent"
[ "$(stat -f '%Lp' "$HOME/slonbase")" = 700 ] || fail "others can open ~/slonbase"
installed=$(/usr/local/bin/slonbase --version)
echo "ok: $installed"

step "D. a rerun keeps the configuration and the data"
# indented, as TOML allows: still a configured installation
sed -i '' 's/^url/  url/' "$config"
[ ! -e "$HOME/slonbase/.install-password" ] || fail "the password was left on disk"
cp "$config" "$work/config.before"
plist=$HOME/Library/LaunchAgents/slonbase.plist
# a setting of the user's in the agent
plutil -insert EnvironmentVariables -json '{"RUST_LOG":"info"}' "$plist"
cp "$plist" "$work/plist.before"
installer >"$work/c.log" 2>&1 || { cat "$work/c.log"; fail "the rerun failed"; }
cmp -s "$config" "$work/config.before" || fail "the configuration changed"
cmp -s "$plist" "$work/plist.before" || fail "the launchd agent changed"
curl -fsS "$health" >/dev/null || fail "slonbase does not answer"
sign_in || fail "the superuser can't sign in any more"
echo "ok"

step "E. an older version does not replace a newer one"
installer SLONBASE_VERSION=2.8.4 >"$work/d.log" 2>&1 || { cat "$work/d.log"; fail "the rerun failed"; }
[ "$(/usr/local/bin/slonbase --version)" = "$installed" ] || fail "downgraded to $(/usr/local/bin/slonbase --version)"
grep -q "keeping it" "$work/d.log" || { cat "$work/d.log"; fail "no explanation"; }
curl -fsS "$health" >/dev/null || fail "slonbase does not answer"
echo "ok"

step "F2. a guided install with PostgreSQL 18"
# removes what the steps above made: only ever on a CI runner
if [ "${CI:-}" = true ]; then
    launchctl bootout "gui/$(id -u)/slonbase" >/dev/null 2>&1 || true
    while launchctl print "gui/$(id -u)/slonbase" >/dev/null 2>&1; do sleep 1; done
    for formula in $(/opt/homebrew/bin/brew list --formula -1 | grep -E '^postgresql@'); do
        /opt/homebrew/bin/brew services stop "$formula" >/dev/null 2>&1 || true
        /opt/homebrew/bin/brew uninstall --ignore-dependencies "$formula" >/dev/null
    done
    rm -r "${HOME:?}/slonbase"
    rm "$plist"
    guided "Choice [1]" "" "Choice [1]" 2 "Superuser email" a@example.com \
        "Password (Enter" chosen-password-1 "Password again" chosen-password-1 "Continue? [Y/n]" "" \
        >"$work/guided.log" 2>&1 || { cat "$work/guided.log"; fail "the guided install failed"; }
    if grep -q chosen-password-1 "$work/guided.log"; then fail "the password was shown"; fi
    running=$(/opt/homebrew/opt/postgresql@18/bin/psql -h 127.0.0.1 -X -qtA -d postgres -c 'SHOW server_version_num')
    [ "$((running / 10000))" -eq 18 ] || { cat "$work/guided.log"; fail "PostgreSQL $running, not 18"; }
    password=chosen-password-1
    curl -fsS "$health" >/dev/null || fail "slonbase does not answer"
    sign_in || fail "the chosen password doesn't sign in"
    echo "ok"
else
    echo "skipped: not a CI runner"
fi

printf '\nAll macOS installer checks passed.\n'
