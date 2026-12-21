#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# Check of the .deb on an Ubuntu machine with a running systemd (workflow packages.yml):
#
#  1. The package installs and prints its next step, `alyvix-server --setup`; PostgreSQL gets TLS
#     from `alyvix-server --db-tls-init`; config.json is written by `alyvix-server --configure`
#     (the same code as `--setup`, without questions), and the command it printed starts the
#     orchestrator and the web server. The web server answers on HTTPS; the orchestrator keeps
#     only the capabilities of its unit, with NoNewPrivs.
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
        # A service that cannot open its port names the port, not the program that holds it.
        log "the programs that listen on this machine"
        sudo ss --listening --tcp --numeric --processes || true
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
grep --quiet --fixed-strings 'alyvix-server --setup' <<< "$next_step" ||
    fail "the next step does not give the set-up command: $next_step"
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

log "config.json, written by alyvix-server --configure"
sudo install --mode 0644 "$work/pgtls/root.crt" /etc/alyvix/db-root.crt
if sudo alyvix-server --configure server.database.username=alyvix server.port=0 > "$work/output" 2>&1; then
    fail "--configure took the port 0"
fi
grep --quiet --fixed-strings 'server.port must be a port number' "$work/output" || fail "--configure did not name the wrong value: $(cat "$work/output")"
sudo test ! -e /etc/alyvix/config.json || fail "--configure wrote config.json after a wrong value"
ok "--configure refuses a wrong value and writes nothing"
# The pairs on the standard input, so that the password is not on a command line. An empty value
# takes the member away: here there is none, and none is written.
printf '%s\n' server.database.username=alyvix "server.database.password=$password" server.database.host=127.0.0.1 \
    "server.database.port=$pg_port" server.database.ssl_root_cert=/etc/alyvix/db-root.crt system.python_home= |
    sudo alyvix-server --configure - > "$work/output" 2>&1 || fail "--configure failed: $(cat "$work/output")"
cat "$work/output"
if grep --quiet --fixed-strings "$password" "$work/output"; then
    fail "--configure printed the password"
fi
grep --quiet --fixed-strings 'systemctl enable --now alyvix-orchestrator alyvix-web-server' "$work/output" ||
    fail "--configure did not print the command that starts the services"
config_stat=$(sudo stat --format '%U:%G %a' /etc/alyvix/config.json)
[ "$config_stat" = "root:alyvix-web 640" ] || fail "config.json is $config_stat, not root:alyvix-web 640"
ok "config.json is root:alyvix-web 640"
sudo grep --quiet '"password"' /etc/alyvix/config.json || fail "config.json has no password"
if sudo grep --quiet '"python_home"' /etc/alyvix/config.json; then
    fail "--configure wrote system.python_home, which was given empty"
fi
ok "config.json holds the database, its authority and the password in clear text"

log "first start, with the command that --configure printed"
sudo systemctl enable --now alyvix-orchestrator alyvix-web-server
wait_until 180 "GET /v6/openapi.json answers 200" openapi_answers
expect_active alyvix-orchestrator alyvix-web-server
[ "$(stat --format=%U "/proc/$(main_pid alyvix-web-server)")" = alyvix-web ] || fail "the web server does not run as alyvix-web"
ok "the web server runs as alyvix-web"
# CHOWN, DAC_OVERRIDE, FOWNER, SETGID, SETUID, NET_BIND_SERVICE and SYS_PTRACE: bits 0, 1, 3, 6, 7, 10, 19.
orchestrator_status=$(cat "/proc/$(main_pid alyvix-orchestrator)/status")
grep --quiet --extended-regexp '^CapBnd:\s+00000000000804cb$' <<< "$orchestrator_status" &&
    grep --quiet --extended-regexp '^NoNewPrivs:\s+1$' <<< "$orchestrator_status" ||
    fail "the orchestrator has $(grep --extended-regexp '^(CapBnd|NoNewPrivs):' <<< "$orchestrator_status" | xargs), not CapBnd 00000000000804cb (CHOWN, DAC_OVERRIDE, FOWNER, SETGID, SETUID, NET_BIND_SERVICE, SYS_PTRACE) and NoNewPrivs 1"
ok "the orchestrator keeps seven capabilities of root and gains no other"
sudo grep --quiet '"encrypted_password"' /etc/alyvix/config.json || fail "the orchestrator did not encrypt the password"
if sudo grep --quiet '"password"' /etc/alyvix/config.json; then
    fail "config.json still holds the password in clear text"
fi
ok "the orchestrator replaced the password with encrypted_password"
# The orchestrator asks the kernel for the sockets of the desktops every 2 seconds, inside its unit.
if sudo journalctl --unit alyvix-orchestrator --no-pager | grep --quiet "Unable to list the desktop sessions"; then
    fail "the orchestrator cannot list the desktop sessions"
fi
ok "the orchestrator lists the desktop sessions"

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
