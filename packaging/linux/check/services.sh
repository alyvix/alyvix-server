#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# Check of the .deb on an Ubuntu machine with a running systemd (workflow packages.yml):
#
#  1. The package installs; PostgreSQL gets TLS from `alyvix-server --db-tls-init`, config.json
#     is written as an administrator does, and the command the installation printed starts the
#     orchestrator and the web server. The web server answers on HTTPS.
#  2. The same package with a higher release installs over it: the services that ran are
#     restarted and answer again.
#  3. The removal stops and disables the services and keeps the configuration and the secrets.
#
# Runs as a user with sudo, which owns the PostgreSQL of this check. Needs the PostgreSQL server
# programs (/usr/lib/postgresql/<version>/bin), curl and openssl.
#
# Usage: services.sh PACKAGE UPGRADE_PACKAGE
set -euo pipefail

log() { printf '\n== %s\n' "$*"; }
ok() { printf 'ok      %s\n' "$*"; }
fail() {
    printf 'FAILED  %s\n' "$*" >&2
    exit 1
}

[ "$#" -eq 2 ] || fail "usage: services.sh PACKAGE UPGRADE_PACKAGE"
package=$(realpath "$1")
upgrade=$(realpath "$2")
work=$(mktemp -d)
pg_port=54329
openapi=https://127.0.0.1/v6/openapi.json

finish() {
    local status=$?
    if [ "$status" -ne 0 ]; then
        log "journal of the services"
        sudo journalctl --unit alyvix-orchestrator --unit alyvix-web-server --no-pager --lines 300 || true
        log "log of PostgreSQL"
        cat "$work/pg.log" || true
    fi
    exit "$status"
}
trap finish EXIT

# Runs "$@" every 3 seconds until it succeeds, for at most $1 seconds.
wait_until() {
    local seconds=$1 what=$2
    shift 2
    local deadline=$((SECONDS + seconds))
    until "$@"; do
        [ "$SECONDS" -lt "$deadline" ] || fail "$what (waited ${seconds} s)"
        sleep 3
    done
    ok "$what"
}

# The web server certificate is the self-signed one the orchestrator makes at its first start.
openapi_answers() {
    [ "$(curl --silent --insecure --max-time 5 --output /dev/null --write-out '%{http_code}' "$openapi" || true)" = 200 ]
}
main_pid() { systemctl show --property=MainPID --value "$1"; }

expect_active() {
    local unit
    for unit in "$@"; do
        [ "$(systemctl is-active "$unit" || true)" = active ] || fail "$unit is $(systemctl is-active "$unit" || true)"
        ok "$unit is active"
    done
}

# --- 1. Installation and first start --------------------------------------------------------

log "first installation of $(basename "$package")"
sudo apt-get update
sudo DEBIAN_FRONTEND=noninteractive apt-get install --yes --no-install-recommends "$package" 2>&1 | tee "$work/output"
next_step=$(grep --fixed-strings 'Next step:' "$work/output") || fail "the installation did not print the next step"
grep --quiet --fixed-strings 'systemctl enable --now alyvix-orchestrator alyvix-web-server' <<< "$next_step" ||
    fail "the next step does not give the command that starts the services: $next_step"
ok "the installation printed the next step: $next_step"
for unit in alyvix-orchestrator alyvix-web-server alyvix-runner; do
    [ "$(systemctl is-enabled "$unit" || true)" = disabled ] || fail "the installation enabled $unit"
    sudo systemd-analyze verify "/usr/lib/systemd/system/$unit.service"
done
ok "the three units are valid and the installation enabled none of them"

log "PostgreSQL with the certificates of alyvix-server --db-tls-init"
pgbin=$(find /usr/lib/postgresql -mindepth 2 -maxdepth 2 -name bin -type d | sort -V | tail -n 1)
[ -n "$pgbin" ] || fail "no PostgreSQL server programs in /usr/lib/postgresql"
password=$(openssl rand -hex 24)
(umask 0077 && printf '%s\n' "$password" > "$work/pg-password")
"$pgbin/initdb" --pgdata="$work/pg" --username=alyvix --pwfile="$work/pg-password" --auth-local=trust \
    --auth-host=scram-sha-256 --encoding=UTF8 > /dev/null
alyvix-server --db-tls-init "$work/pgtls"
chmod 0600 "$work/pgtls/server.key"
# The role of Alyvix only over TLS, as the lines that --db-tls-init prints.
cat > "$work/pg/pg_hba.conf" << 'HBA'
local     all  all                   trust
hostssl   all  alyvix  127.0.0.1/32  scram-sha-256
hostnossl all  all     0.0.0.0/0     reject
HBA
"$pgbin/pg_ctl" --pgdata="$work/pg" --log="$work/pg.log" --options="-p $pg_port \
    -c listen_addresses=127.0.0.1 -c unix_socket_directories=$work -c ssl=on \
    -c ssl_cert_file=$work/pgtls/server.crt -c ssl_key_file=$work/pgtls/server.key" --wait start
ok "PostgreSQL listens on 127.0.0.1:$pg_port with TLS"

log "config.json, as an administrator writes it"
sudo install --mode 0644 "$work/pgtls/root.crt" /etc/alyvix/db-root.crt
(
    umask 0077
    cat > "$work/config.json" << JSON
{
  "server": {
    "database": {
      "username": "alyvix",
      "password": "$password",
      "host": "127.0.0.1",
      "port": $pg_port,
      "ssl_root_cert": "/etc/alyvix/db-root.crt"
    }
  }
}
JSON
)
sudo install --mode 0600 "$work/config.json" /etc/alyvix/config.json
rm "$work/config.json"
ok "config.json holds the database, its authority and the password in clear text"

log "first start, with the command of the next step"
sudo systemctl enable --now alyvix-orchestrator alyvix-web-server
wait_until 180 "GET /v6/openapi.json answers 200" openapi_answers
expect_active alyvix-orchestrator alyvix-web-server
[ "$(stat --format=%U "/proc/$(main_pid alyvix-web-server)")" = alyvix-web ] || fail "the web server does not run as alyvix-web"
ok "the web server runs as alyvix-web"
sudo grep --quiet '"encrypted_password"' /etc/alyvix/config.json || fail "the orchestrator did not encrypt the password"
if sudo grep --quiet '"password"' /etc/alyvix/config.json; then
    fail "config.json still holds the password in clear text"
fi
ok "the orchestrator replaced the password with encrypted_password"

# --- 2. Upgrade -----------------------------------------------------------------------------

log "upgrade to $(basename "$upgrade")"
orchestrator_pid=$(main_pid alyvix-orchestrator)
web_server_pid=$(main_pid alyvix-web-server)
sudo DEBIAN_FRONTEND=noninteractive apt-get install --yes --no-install-recommends "$upgrade" 2>&1 | tee "$work/output"
if grep --quiet --fixed-strings 'Next step:' "$work/output"; then
    fail "the upgrade printed the next step of a first installation"
fi
ok "the upgrade printed no next step"
ok "version $(dpkg-query --show --showformat='${Version}' alyvix-server) is installed"
expect_active alyvix-orchestrator alyvix-web-server
[ "$(main_pid alyvix-orchestrator)" != "$orchestrator_pid" ] || fail "the upgrade did not restart the orchestrator"
[ "$(main_pid alyvix-web-server)" != "$web_server_pid" ] || fail "the upgrade did not restart the web server"
ok "the upgrade restarted the orchestrator and the web server"
[ "$(systemctl is-active alyvix-runner || true)" = inactive ] || fail "the upgrade started the runner, which did not run"
ok "the upgrade did not start the runner, which did not run"
wait_until 180 "GET /v6/openapi.json answers 200 after the upgrade" openapi_answers

# --- 3. Removal -----------------------------------------------------------------------------

log "removal"
sudo DEBIAN_FRONTEND=noninteractive apt-get remove --yes alyvix-server
for unit in alyvix-orchestrator alyvix-web-server; do
    [ "$(systemctl is-active "$unit" || true)" != active ] || fail "$unit still runs"
    [ ! -e "/etc/systemd/system/multi-user.target.wants/$unit.service" ] || fail "$unit is still enabled"
    ok "$unit is stopped and disabled"
done
if pgrep --full '/usr/lib/alyvix/server/alyvix-server' > /dev/null; then
    fail "a process of alyvix-server still runs"
fi
ok "no process of alyvix-server runs"
sudo test -f /etc/alyvix/config.json || fail "the removal took config.json away"
sudo test -f /var/lib/alyvix/secrets/master.key || fail "the removal took the master key away"
ok "config.json and the secrets store are kept"

"$pgbin/pg_ctl" --pgdata="$work/pg" --mode=fast --wait stop > /dev/null
log "all checks passed"
