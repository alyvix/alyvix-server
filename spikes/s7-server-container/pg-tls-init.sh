#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# Creates the certificates of PostgreSQL with the server's own command and the access rules
# that go with them. Runs once, before the database starts.
set -euo pipefail

/usr/lib/alyvix/server/alyvix-server --db-tls-init /pgtls
# PostgreSQL reads the key only when it belongs to its own user (999 in the official image).
chown 999:999 /pgtls/server.key /pgtls/server.crt
chmod 0600 /pgtls/server.key
cat > /pgtls/pg_hba.conf <<'HBA'
# The socket inside the database container, for its own start scripts.
local     all  all                 trust
hostssl   all  all  127.0.0.1/32   scram-sha-256
hostssl   all  all  ::1/128        scram-sha-256
hostnossl all  all  0.0.0.0/0      reject
hostnossl all  all  ::/0           reject
HBA
chmod 0644 /pgtls/pg_hba.conf /pgtls/root.crt
