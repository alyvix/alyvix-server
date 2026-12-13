#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# Check of the first start with start.sh, as an administrator does it with the values of
# images.env (after build-images.sh):
#
#  1. start.sh starts PostgreSQL and the server. It makes the database password, a file of root
#     with mode 600 that is not in its output, and prints the next steps. A token signed with the
#     key that images.env names is accepted, so mapping.json and the key are in the volume.
#  2. A tenant and a runner are created in the API, the enrolment token is written into the token
#     file, and start.sh run again starts the runner, which enrols and connects.
#
# It writes mapping.json and the public key where images.env names them, and uses the folder
# HOST_FILES_DIR of images.env; it removes all of them at the end, with the volumes. Every key and
# token is made here, for this run only. Needs Docker with Compose, curl, jq, openssl and sudo.
set -euo pipefail

container=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
# shellcheck source=../images-env.sh
source "$container/images-env.sh"
read_images_env "$container/images.env"
base=https://127.0.0.1:8443
tenant=first-start
runner_name=first-start-runner

log() { printf '\n== %s\n' "$*"; }
ok() { printf 'ok      %s\n' "$*"; }
fail() {
    printf 'FAILED  %s\n' "$*" >&2
    exit 1
}
compose() {
    sudo docker compose --project-directory "$container" --file "$container/compose.yaml" --env-file "$container/.env" "$@"
}

mapping_file=$(absolute "$MAPPING_FILE")
jwt_key_file=$(absolute "$JWT_PUBLIC_KEY_FILE")
[ ! -e "$mapping_file" ] && [ ! -e "$jwt_key_file" ] && [ ! -e "$HOST_FILES_DIR" ] ||
    fail "$mapping_file, $jwt_key_file or $HOST_FILES_DIR exists already: this check makes them and removes them at the end."

work=$(mktemp -d)
finish() {
    local status=$?
    if [ "$status" -ne 0 ] && [ -f "$container/.env" ]; then
        log "logs of the containers"
        compose logs --no-color --timestamps --tail 300 || true
    fi
    if [ -f "$container/.env" ]; then
        compose down --volumes --remove-orphans > /dev/null 2>&1 || true
    fi
    sudo rm -f "$container/.env" "$HOST_FILES_DIR/db-password" "$HOST_FILES_DIR/authority.crt" "$HOST_FILES_DIR/runner-token"
    sudo rmdir "$HOST_FILES_DIR" 2> /dev/null || true
    rm -rf "$work" "$mapping_file" "$jwt_key_file"
    exit "$status"
}
trap finish EXIT

# The files that an administrator gives: the role mapping and the key of the signed tokens.
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$work/jwt.key" 2> /dev/null
openssl pkey -in "$work/jwt.key" -pubout -out "$jwt_key_file"
cat > "$mapping_file" <<'JSON'
{
  "role": {
    "admin": [["$.roles[?(@ == 'admin')]"]],
    "editor": [["$.roles[?(@ == 'editor')]"]],
    "viewer": [["$.roles[?(@ == 'viewer')]"]]
  },
  "tenants": "$.tenants"
}
JSON
base64url() { base64 --wrap 0 | tr '+/' '-_' | tr --delete '='; }
header=$(printf '{"alg":"RS512","typ":"JWT"}' | base64url)
claims=$(printf '{"user":"check","roles":["admin"],"tenants":["%s"],"exp":%d}' "$tenant" $(($(date +%s) + 3600)) | base64url)
signature=$(printf '%s.%s' "$header" "$claims" | openssl dgst -sha512 -sign "$work/jwt.key" -binary | base64url)
token="$header.$claims.$signature"

# request METHOD PATH [curl options]: the status of the answer; the body is in $work/body.
request() {
    local method=$1 path=$2
    shift 2
    curl --silent --insecure --max-time 60 --request "$method" --header "Authorization: Bearer $token" \
        --output "$work/body" --write-out '%{http_code}' "$base$path" "$@" || true
}
expect() {
    local wanted=$1 status
    shift
    status=$(request "$@")
    if [ "$status" != "$wanted" ]; then
        cat "$work/body" >&2 || true
        fail "$1 $2 answered $status, not $wanted"
    fi
    cat "$work/body"
}

# --- 1. The first start ------------------------------------------------------------------------

log "start.sh, the first time"
sudo bash "$container/start.sh" | tee "$work/first.out"
sudo test -s "$HOST_FILES_DIR/db-password" || fail "start.sh made no database password"
[ "$(sudo stat --format '%U %a' "$HOST_FILES_DIR/db-password")" = "root 600" ] ||
    fail "the database password is $(sudo stat --format '%U %a' "$HOST_FILES_DIR/db-password"), not root 600"
# The password is the pattern, read from its file: it is never on a command line.
if sudo grep --quiet --fixed-strings --file "$HOST_FILES_DIR/db-password" "$work/first.out"; then
    fail "start.sh printed the database password"
fi
ok "start.sh made the database password, a file of root with mode 600, and did not print it"
[ "$(sudo stat --format '%u %a' "$HOST_FILES_DIR/runner-token")" = "10001 400" ] ||
    fail "the token file is $(sudo stat --format '%u %a' "$HOST_FILES_DIR/runner-token"), not 10001 400"
ok "the token file of the runner belongs to user 10001, mode 400"
grep --quiet 'Next steps' "$work/first.out" || fail "start.sh did not print the next steps"
ok "start.sh printed the next steps"
expect 200 GET /alpha/v1/server > /dev/null
ok "a token signed with the key of images.env is accepted: mapping.json and the key are in the volume"

# --- 2. The runner -----------------------------------------------------------------------------

log "the administrator: tenant and runner"
tenant_id=$(expect 200 POST /v6/super-admin/tenants --header 'Content-Type: application/json' \
    --data "{\"name\": \"$tenant\"}" | jq --exit-status '.id')
expect 201 POST /alpha/v1/super-admin/runners --header 'Content-Type: application/json' \
    --data "{\"name\": \"$runner_name\", \"tenant_id\": $tenant_id, \"slots\": 1}" > "$work/answer.json"
# As the next steps of start.sh say.
jq --exit-status --raw-output --join-output '.enrolment.token' "$work/answer.json" |
    sudo tee "$HOST_FILES_DIR/runner-token" > /dev/null
ok "tenant $tenant and runner $runner_name created; the token is in its file"

log "start.sh, again"
sudo bash "$container/start.sh"
runner_connected() {
    [ "$(request GET /alpha/v1/super-admin/runners)" = 200 ] &&
        jq --exit-status --arg name "$runner_name" \
            '.[] | select(.name == $name) | .enrolled and (.open_connections // 0) >= 1' "$work/body" > /dev/null
}
deadline=$((SECONDS + 180))
until runner_connected; do
    [ "$SECONDS" -lt "$deadline" ] || fail "the runner did not enrol and connect (waited 180 s)"
    sleep 3
done
ok "the runner enrolled and connected"

log "all checks passed"
