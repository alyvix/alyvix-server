#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# Starts the two services of Alyvix Server in one container, as the two systemd units do on a
# host: the orchestrator as root, the web server as `alyvix-web`. It ends when one of them ends.
set -euo pipefail
# The file mask of both systemd units: what a service creates is for its own user only, until
# the orchestrator sets the permissions.
umask 0077

SERVER=/usr/lib/alyvix/server/alyvix-server
CONFIG=/etc/alyvix/config.json

# The folders of packaging/linux/tmpfiles.d/alyvix.conf.
install --directory --mode 0755 /etc/alyvix /var/lib/alyvix /var/lib/alyvix/certs \
    /var/lib/alyvix/certs/internal /var/log/alyvix
install --directory --mode 0700 /var/lib/alyvix/secrets /var/log/alyvix/orchestrator
install --directory --mode 0750 --owner alyvix-web --group alyvix-web /var/log/alyvix/webserver

if [ ! -f "$CONFIG" ]; then
    # The password is not here: the orchestrator reads it from the secret that Compose mounts.
    cat > "$CONFIG" <<JSON
{
  "server": {
    "database": {
      "username": "${ALYVIX_DB_USER}",
      "password_file": "/run/secrets/alyvix_db_password",
      "host": "localhost",
      "ssl_root_cert": "/pgtls/root.crt"
    },
    "log_level": "debug",
    "port": 8443
  }
}
JSON
fi

"$SERVER" --orchestrator &
orchestrator=$!

# The web server needs the internal endpoint of the orchestrator.
for _ in $(seq 1 120); do
    if (exec 3<> /dev/tcp/127.0.0.1/7443) 2> /dev/null; then
        break
    fi
    if ! kill -0 "$orchestrator" 2> /dev/null; then
        echo "the orchestrator ended before it was ready" >&2
        wait "$orchestrator"
    fi
    sleep 1
done

as_web_server() {
    # The account has no home; without this the web server would look into the home of root.
    # The change of user drops every capability, and no-new-privs keeps it that way.
    HOME=/nonexistent setpriv --reuid alyvix-web --regid alyvix-web --init-groups --no-new-privs "$@"
}

# What the web server is about to find, for the log of the spike. Names and modes only.
echo "== files of the configuration folder"
ls -l --recursive /etc/alyvix
echo "== the certificate folder as the web server sees it"
as_web_server ls -l /etc/alyvix/certs/webserver/self_signed || true

as_web_server "$SERVER" --webserver &

# Ends with the exit code of the first service that ends.
wait -n
