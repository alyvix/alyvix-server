#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# Spike S7, second half: start Alyvix Server in a container and check its two services.
# The executable must be built before: ../../target/release/alyvix-server
set -uo pipefail

cp ../../target/release/alyvix-server alyvix-server
# A password for this run only.
ALYVIX_DB_PASSWORD=$(head --bytes 24 /dev/urandom | base64 | tr --delete '/+=')
# The server gets it as a secret file of root; `mktemp` already gives mode 0600.
ALYVIX_DB_PASSWORD_FILE=$(mktemp)
echo "$ALYVIX_DB_PASSWORD" > "$ALYVIX_DB_PASSWORD_FILE"
sudo chown root:root "$ALYVIX_DB_PASSWORD_FILE"
export ALYVIX_DB_PASSWORD ALYVIX_DB_PASSWORD_FILE

docker compose up --build --detach
status=000
for _ in $(seq 1 90); do
    status=$(curl --insecure --silent --output /dev/null --write-out '%{http_code}' https://127.0.0.1:8443/ || true)
    [ "$status" != "000" ] && break
    sleep 2
done

echo "== processes in the server container"
processes=$(docker compose exec --no-TTY server ps -eo user:20,pid,args)
echo "$processes"
echo "== configuration"
config=$(docker compose exec --no-TTY server cat /etc/alyvix/config.json)
echo "$config"
echo "== database password file (owner, mode)"
secret_mode=$(docker compose exec --no-TTY server stat --format '%U %a' /run/secrets/alyvix_db_password)
echo "$secret_mode"
echo "== certificate folder of the configuration (owner, mode)"
certs_mode=$(docker compose exec --no-TTY server stat --format '%U %a' /etc/alyvix/certs)
echo "$certs_mode"
echo "== capabilities of the web server processes"
web_capabilities=$(docker compose exec --no-TTY server bash -c \
    'for pid in $(pgrep --uid alyvix-web); do grep --extended-regexp "^Cap(Prm|Eff|Amb)" /proc/$pid/status; done')
echo "$web_capabilities"
echo "== server log"
docker compose logs --no-log-prefix server | tail --lines 60
echo "== database log"
docker compose logs --no-log-prefix postgres | tail --lines 15
docker compose down --volumes > /dev/null 2>&1
sudo rm --force "$ALYVIX_DB_PASSWORD_FILE"

failures=0
check() {
    if [ "$2" = "yes" ]; then
        echo "ok      $1"
    else
        echo "FAILED  $1"
        failures=$((failures + 1))
    fi
}
yes_if() { if "$@" > /dev/null 2>&1; then echo yes; else echo no; fi; }

echo "== checks"
check "the orchestrator runs as root" \
    "$(yes_if grep --extended-regexp '^root +[0-9]+ .*alyvix-server --orchestrator' <<< "$processes")"
check "the web server runs as alyvix-web" \
    "$(yes_if grep --extended-regexp '^alyvix-web +[0-9]+ .*alyvix-server --webserver' <<< "$processes")"
check "the web server answers on HTTPS (status $status)" "$([ "$status" != "000" ] && echo yes || echo no)"
check "the orchestrator opened the certificate folder to the web server ($certs_mode)" \
    "$([ "$certs_mode" = "root 755" ] && echo yes || echo no)"
check "the web server holds no capability" \
    "$([ -n "$web_capabilities" ] && ! grep --quiet --invert-match '0000000000000000$' <<< "$web_capabilities" && echo yes || echo no)"
check "the password file is for root only ($secret_mode)" \
    "$([ "$secret_mode" = "root 600" ] && echo yes || echo no)"
check "the configuration names the password file" \
    "$(yes_if grep --quiet '"password_file"' <<< "$config")"
check "the configuration holds no password, clear or encrypted" \
    "$(grep --quiet --extended-regexp '"(encrypted_)?password"' <<< "$config" && echo no || echo yes)"
exit "$failures"
