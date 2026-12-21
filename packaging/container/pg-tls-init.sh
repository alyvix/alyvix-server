#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# Makes the certificates of PostgreSQL with the server's own command, and the access rules that
# go with them, in /pgtls. Runs before the database starts, once: a volume that has them already
# is left as it is. The container that runs it has the host name of the database service, so the
# certificate names it.
set -euo pipefail

if [ -f /pgtls/server.crt ]; then
    exit 0
fi
/usr/lib/alyvix/server/alyvix-server --db-tls-init /pgtls
# PostgreSQL reads the key only when it belongs to its own user (999 in the official image).
chmod 0600 /pgtls/server.key
chown 999:999 /pgtls/server.key /pgtls/server.crt
cat > /pgtls/pg_hba.conf <<'HBA'
# The socket inside the database container, for its own start scripts and for an administrator
# with `docker compose exec postgres psql`.
local     all                     all     trust
# The network of the database container, with TLS only: the role of the server, to its database
# and to postgres, where the orchestrator looks whether its database exists. Nobody else.
hostssl   alyvix_server,postgres  alyvix  samenet    scram-sha-256
hostnossl all                     all     0.0.0.0/0  reject
hostnossl all                     all     ::/0       reject
HBA
chmod 0644 /pgtls/pg_hba.conf /pgtls/root.crt
