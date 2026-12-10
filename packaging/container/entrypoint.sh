#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# The entry point of the server image.
#
# Without arguments it starts the two services of Alyvix Server, as the two systemd units do on a
# host: the orchestrator as root, the web server as `alyvix-web`. The container ends when one of
# them ends.
#
# With arguments it runs the executable once with them, as root, for the commands that need the
# volumes of the server (for example `--new-master-key`, `--license-request`). Such a container
# does not share the network of the running server, so the command cannot see whether the
# orchestrator runs: stop the server container first.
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

# The public keys of the license service: one encrypts the license request, the other checks
# the signature of a license. A key that is already in the volume is kept.
install --directory --mode 0755 /etc/alyvix/certs /etc/alyvix/certs/alyvix \
    /etc/alyvix/certs/alyvix/signature
for key in public.pem signature/public.pem; do
    if [ ! -f "/etc/alyvix/certs/alyvix/$key" ]; then
        install --mode 0644 "/usr/share/alyvix/certs/alyvix/$key" "/etc/alyvix/certs/alyvix/$key"
    fi
done

if [ ! -f "$CONFIG" ]; then
    # Only what cannot come from the ALYVIX_* variables: the server never reads a key with
    # "password" in its name from the environment. The password itself is in the secret file.
    cat > "$CONFIG" <<'JSON'
{
  "server": {
    "database": {
      "password_file": "/run/secrets/alyvix_db_password"
    }
  }
}
JSON
fi

if [ "$#" -gt 0 ]; then
    exec "$SERVER" "$@"
fi

"$SERVER" --orchestrator &
orchestrator=$!
web_server=""
stop() {
    kill -TERM "$orchestrator" ${web_server:+"$web_server"} 2> /dev/null || true
}
trap stop TERM INT

# The web server needs the internal endpoint of the orchestrator.
for _ in $(seq 1 120); do
    if (exec 3<> /dev/tcp/127.0.0.1/7443) 2> /dev/null; then
        break
    fi
    if ! kill -0 "$orchestrator" 2> /dev/null; then
        echo "The orchestrator ended before it was ready." >&2
        wait "$orchestrator"
        exit 1
    fi
    sleep 1
done

# The account has no home; without HOME the web server would look into the home of root. The
# change of user drops every capability, and no-new-privs keeps it that way.
HOME=/nonexistent setpriv --reuid alyvix-web --regid alyvix-web --init-groups --no-new-privs \
    "$SERVER" --webserver &
web_server=$!

# Ends with the exit code of the first service that ends, after the other one is stopped.
status=0
wait -n || status=$?
stop
wait || true
exit "$status"
