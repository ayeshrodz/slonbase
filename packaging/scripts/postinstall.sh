#!/bin/sh
# Runs after install and upgrade (deb: "configure", rpm: $1 = 1 install / 2 upgrade).
set -e

if ! getent group slonbase >/dev/null 2>&1; then
    groupadd --system slonbase
fi
if ! getent passwd slonbase >/dev/null 2>&1; then
    useradd --system --gid slonbase --home-dir /var/lib/slonbase --no-create-home \
        --shell "$(command -v nologin || echo /bin/false)" \
        --comment "slonbase service" slonbase
fi

chown slonbase:slonbase /etc/slonbase /var/lib/slonbase
chmod 0750 /etc/slonbase /var/lib/slonbase
# the service's environment may hold keys and a database URL: systemd reads it as root, and
# no other local user needs it
if [ -f /etc/default/slonbase ] && [ ! -L /etc/default/slonbase ]; then
    chown -h root:slonbase /etc/default/slonbase
    chmod 0640 /etc/default/slonbase
fi
# /etc/slonbase is the service's own directory, so the service user could replace the file with
# a symlink; chown/chmod would then act on its target, as root. A link is left alone.
if [ -f /etc/slonbase/config.toml ] && [ ! -L /etc/slonbase/config.toml ]; then
    chown -h slonbase:slonbase /etc/slonbase/config.toml
    # the mode is set by the file's owner, not root: the link check above and chmod (which follows
    # links) are two steps, and the service user could swap the file between them; as itself it can
    # only change what it owns. (Without runuser the mode is left: slonbase writes it as 0600.)
    if command -v runuser >/dev/null 2>&1; then
        runuser -u slonbase -- chmod 0600 /etc/slonbase/config.toml || true
    fi
fi

if [ -d /run/systemd/system ]; then
    systemctl daemon-reload >/dev/null 2>&1 || true
    systemctl enable slonbase.service >/dev/null 2>&1 || true
    # starts on a fresh install, picks up the new binary on upgrade
    systemctl restart slonbase.service >/dev/null 2>&1 || true
fi

if [ ! -f /etc/slonbase/config.toml ]; then
    cat <<'MSG'

slonbase is installed, but not set up: it needs a PostgreSQL database.
(The one-command installer, curl -fsSL https://slonbase.com/install.sh | sudo sh,
creates one for you; the steps by hand are at https://slonbase.com/docs/installation/.)

To finish in the browser, get the one-time setup link:

    sudo journalctl -u slonbase | grep "setup?token"

The server listens on 127.0.0.1:8090. From another machine, use an SSH tunnel
(ssh -L 8090:127.0.0.1:8090 <server>) or set SLONBASE_BIND in /etc/default/slonbase.

Or set it up from the command line:

    sudo -u slonbase env SLONBASE_SUPERUSER_PASSWORD=... slonbase setup \
        --config /etc/slonbase/config.toml \
        --storage-path /var/lib/slonbase/storage --backups-path /var/lib/slonbase/backups \
        --hooks-dir /var/lib/slonbase/hooks --migrations-dir /var/lib/slonbase/migrations \
        --projects-path /var/lib/slonbase/projects \
        --database-url 'postgres://user:pass@host:5432/db' --email you@example.com

MSG
fi
