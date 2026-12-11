#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# End-to-end check of the container deployment (compose.yaml with check/compose.check.yaml):
#
#  1. PostgreSQL with TLS and the server start; the server runs as compose.yaml says (users,
#     capabilities, files).
#  2. An administrator creates a tenant, its OpenTelemetry channel, a secret, a test case and a
#     runner in the API, and gives the enrolment token to the runner container. The allow list
#     of the Python packages of the tenant is sent and read back in the text format.
#  3. The runner enrols and connects; it runs as compose.yaml says, and the browser starts with
#     its sandbox under the system call filter of the image.
#  4. A schedule is created; its run happens on the runner, and its measures reach the
#     collector.
#  5. The server is stopped, its secrets get a new master key in a one-time container on the
#     same volumes, and a new server container on those volumes runs the schedule again.
#
# Every password, key and token is made here, for this run only. Needs Docker with Compose,
# curl, jq, openssl and sudo (the secret files must belong to root and to the runner user).
#
# Images: ALYVIX_SERVER_IMAGE and ALYVIX_RUNNER_IMAGE (default alyvix-server:latest and
# alyvix-runner:latest), built as docs/containers.md says.
# ALYVIX_CHECK_TESTCASE: the test case file (default: portal_login.alyvix of the fixtures of the
# runtime checkout next to this repository).
# ALYVIX_CHECK_LICENSE_BUNDLE: a .tar.gz with the files of a license made for the host name
# `alyvix-server` (see docs/containers.md, "The license"). Without it the scheduler starts no
# run: the scheduled runs of steps 4 and 5 are left out, with a warning.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
testcase_file=${ALYVIX_CHECK_TESTCASE:-$here/../../../alyvix-alpha/alyvix/spec/fixtures/archives/portal_login.alyvix}
license_bundle=${ALYVIX_CHECK_LICENSE_BUNDLE:-}
runner_image=${ALYVIX_RUNNER_IMAGE:-alyvix-runner:latest}
base=https://127.0.0.1:8443
tenant=check
runner_name=check-runner-1

log() { printf '\n== %s\n' "$*"; }
ok() { printf 'ok      %s\n' "$*"; }
fail() {
    printf 'FAILED  %s\n' "$*" >&2
    exit 1
}
compose() {
    docker compose --project-directory "$here" -f "$here/compose.yaml" -f "$here/check/compose.check.yaml" "$@"
}
random() { openssl rand -hex 24; }

[ -f "$testcase_file" ] || fail "the test case file is missing: $testcase_file"

work=$(mktemp -d)
finish() {
    local status=$?
    if [ "$status" -ne 0 ]; then
        log "logs of the containers"
        compose logs --no-color --timestamps --tail 300 || true
    fi
    compose down --volumes --remove-orphans > /dev/null 2>&1 || true
    sudo rm -rf "$work"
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

# request METHOD PATH [curl options]: the status of the answer; the body is in $work/body.
request() {
    local method=$1 path=$2
    shift 2
    local status
    status=$(curl --silent --insecure --max-time 60 --request "$method" --header "Authorization: Bearer $token" \
        --output "$work/body" --write-out '%{http_code}' "$base$path" "$@") || true
    echo "${status:-000}"
}

# expect STATUS METHOD PATH [curl options]: the body of the answer, or a failure with it.
expect() {
    local wanted=$1 status
    shift
    status=$(request "$@")
    if [ "$status" != "$wanted" ]; then
        cat "$work/body" >&2 || true
        echo >&2
        fail "$1 $2 answered $status, not $wanted"
    fi
    cat "$work/body"
}

json() { expect "$1" "$2" "$3" --header 'Content-Type: application/json' --data "$4"; }

# --- Files of this run ---------------------------------------------------------------------

log "files of this run"
# The database password, a file of root with mode 0600, as the orchestrator asks.
export DB_PASSWORD_FILE="$work/db-password"
(umask 0077 && random > "$DB_PASSWORD_FILE")
sudo chown root:root "$DB_PASSWORD_FILE"
# Filled once the server and the runner exist. A bind mount keeps the file, so it is written in
# place, never replaced.
export AUTHORITY_FILE="$work/authority.crt" RUNNER_TOKEN_FILE="$work/runner-token"
touch "$AUTHORITY_FILE" "$RUNNER_TOKEN_FILE"
export CHECK_OTEL_DIR="$work/otel"
mkdir "$CHECK_OTEL_DIR"
# The collector writes as its own user.
chmod 0777 "$CHECK_OTEL_DIR"
export ALYVIX_LOG_LEVEL=debug

# The key file of the signed tokens and the role mapping, as an administrator gives them.
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$work/jwt.key" 2> /dev/null
seed="$work/seed"
mkdir -p "$seed/etc/alyvix/certs/jwt"
openssl pkey -in "$work/jwt.key" -pubout -out "$seed/etc/alyvix/certs/jwt/public.pem"
cat > "$seed/etc/alyvix/mapping.json" <<'JSON'
{
  "role": {
    "admin": [["$.roles[?(@ == 'admin')]"]],
    "editor": [["$.roles[?(@ == 'editor')]"]],
    "viewer": [["$.roles[?(@ == 'viewer')]"]]
  },
  "tenants": "$.tenants"
}
JSON
if [ -n "$license_bundle" ]; then
    tar --extract --gzip --file "$license_bundle" --directory "$seed"
fi

base64url() { base64 --wrap 0 | tr '+/' '-_' | tr --delete '='; }
header=$(printf '{"alg":"RS512","typ":"JWT"}' | base64url)
claims=$(printf '{"user":"check","roles":["admin"],"tenants":["%s"],"exp":%d}' "$tenant" $(($(date +%s) + 3 * 3600)) | base64url)
signature=$(printf '%s.%s' "$header" "$claims" | openssl dgst -sha512 -sign "$work/jwt.key" -binary | base64url)
token="$header.$claims.$signature"
ok "made a database password, a key for the signed tokens and a token of an administrator"

# --- 1. Database and server ----------------------------------------------------------------

log "database"
compose up --detach --wait --wait-timeout 180 postgres
ok "PostgreSQL 18 runs with TLS"

log "configuration of the server"
# A one-time container on the volumes of the server puts the files in place before the first
# start, as an administrator does.
(cd "$seed" && tar --create --file - etc $([ -d var ] && echo var)) |
    compose run --rm --no-deps -T --entrypoint tar server --extract --file - --no-same-owner --no-overwrite-dir --directory /
ok "mapping.json and the key of the signed tokens are in the configuration volume"

https_answers() { [ "$(curl --silent --insecure --max-time 5 --output /dev/null --write-out '%{http_code}' "$base/" || true)" != 000 ]; }
api_answers() { [ "$(request GET /alpha/v1/server)" = 200 ]; }
start_server() {
    compose up --detach --no-deps "$@" server
    wait_until 180 "the web server answers on HTTPS" https_answers
    wait_until 60 "GET /alpha/v1/server answers 200 to an administrator" api_answers
}
log "server"
start_server

facts() {
    compose exec -T server bash -s <<'SCRIPT'
set -u
for p in /proc/[0-9]*; do
    command=$(tr '\0' ' ' < "$p/cmdline" 2> /dev/null) || continue
    uid=$(awk '/^Uid:/ {print $2}' "$p/status" 2> /dev/null) || continue
    case "$command" in
        *"alyvix-server --orchestrator"*) echo "orchestrator_uid $uid" ;;
        *"alyvix-server --webserver"*)
            echo "web_server_uid $uid"
            awk '/^Cap(Prm|Eff|Amb):/ {print "web_server_capabilities " $2}' "$p/status"
            ;;
    esac
done
echo "web_account_uid $(id -u alyvix-web)"
echo "password_file $(stat --format '%U %a' /run/secrets/alyvix_db_password)"
echo "master_key $(stat --format '%U %a' /var/lib/alyvix/secrets/master.key)"
echo "server_id $(cat /etc/alyvix/server_id)"
echo "server_id_file $(stat --format '%U:%G %a' /etc/alyvix/server_id)"
echo "host_name $(cat /proc/sys/kernel/hostname)"
echo "license_keys $(cat /etc/alyvix/certs/alyvix/public.pem /etc/alyvix/certs/alyvix/signature/public.pem | grep --count 'BEGIN PUBLIC KEY')"
if grep --quiet --extended-regexp '"(encrypted_)?password"' /etc/alyvix/config.json; then
    echo "config_password yes"
else
    echo "config_password no"
fi
SCRIPT
}
fact() { awk -v key="$1" '$1 == key {sub(/^[^ ]+ /, ""); print}' <<< "$server_facts"; }
server_facts=$(facts)
[ "$(fact orchestrator_uid)" = 0 ] || fail "the orchestrator does not run as root"
ok "the orchestrator runs as root"
[ -n "$(fact web_server_uid)" ] && [ "$(fact web_server_uid)" = "$(fact web_account_uid)" ] ||
    fail "the web server does not run as alyvix-web"
ok "the web server runs as alyvix-web"
if [ -z "$(fact web_server_capabilities)" ] || fact web_server_capabilities | grep --quiet --invert-match '^0000000000000000$'; then
    fail "the web server holds a capability: $(fact web_server_capabilities | tr '\n' ' ')"
fi
ok "the web server holds no capability"
[ "$(fact password_file)" = "root 600" ] || fail "the password file is $(fact password_file), not root 600"
ok "the database password is a file of root, mode 600"
[ "$(fact config_password)" = no ] || fail "config.json holds a password"
ok "config.json holds no password, clear or encrypted"
[ "$(fact master_key)" = "root 600" ] || fail "the master key is $(fact master_key), not root 600"
ok "the master key is in the state volume, root 600"
[ "$(fact server_id_file)" = "root:alyvix-web 640" ] || fail "the server id file is $(fact server_id_file), so the web server cannot read it"
ok "the web server can read the server id, other users cannot"
[ "$(fact host_name)" = alyvix-server ] || fail "the host name is $(fact host_name)"
ok "the host name is fixed: alyvix-server"
[ "$(fact license_keys)" = 2 ] || fail "the public keys of the license service are not in the configuration volume"
ok "the two public keys of the license service are in the configuration volume"
server_id=$(fact server_id)
inspected=$(docker inspect --format '{{.HostConfig.PidMode}}|{{.HostConfig.CapDrop}}|{{.HostConfig.SecurityOpt}}' "$(compose ps --quiet server)")
[[ "$inspected" == "|"*ALL*"no-new-privileges"* ]] || fail "the server container is started as: $inspected"
ok "the server container has its own process namespace, every capability dropped but six, no-new-privileges"

# --- 2. What an administrator does in the API ----------------------------------------------

log "the administrator: tenant, channel, secret, test case, runner"
tenant_id=$(json 200 POST /v6/super-admin/tenants "{\"name\": \"$tenant\"}" | jq --exit-status '.id')
ok "tenant $tenant ($tenant_id)"

# The collector speaks plain HTTP inside the Compose network; the channel still needs a CA.
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout /dev/null -subj /CN=check-collector \
    -days 2 -out "$work/collector-ca.crt" 2> /dev/null
# A channel is sent to only when its three credentials are stored.
channel=$(jq --null-input --arg tenant "$tenant" --rawfile ca "$work/collector-ca.crt" --arg authorization "Bearer $(random)" \
    --arg secret "$(random)" \
    '{tenant_name: $tenant, ca_certificate: $ca, endpoint: "http://otel-collector:4318", service_name: "alyvix-check",
      deployment_environment: "check", authorization_header: $authorization, tenant_secret: $secret}')
json 200 POST /v6/super-admin/otel "$channel" > /dev/null
ok "OpenTelemetry channel of the tenant towards the collector"

json 204 PUT "/alpha/v1/$tenant/secrets/password" "{\"value\": \"$(random)\"}" > /dev/null
ok "the secret that the test case asks for"

# The allow list of the Python packages as a requirements file with hashes, sent and read back
# with the curl options of docs/packages.md: written as the server writes it, it comes back the same.
packages_path="/alpha/v1/super-admin/tenants/$tenant_id/packages"
repeat64() { printf "$1%.0s" {1..64}; }
printf 'numpy==2.1.0 \\\n    --hash=sha256:%s \\\n    --hash=sha256:%s\nrequests==2.32.3 \\\n    --hash=sha256:%s\n' \
    "$(repeat64 0)" "$(repeat64 a)" "$(repeat64 b)" > "$work/requirements.txt"
expect 200 PUT "$packages_path" --header 'Content-Type: text/plain' --header 'Accept: text/plain' \
    --data-binary "@$work/requirements.txt" > "$work/sent.txt"
expect 200 GET "$packages_path" --header 'Accept: text/plain' > "$work/read.txt"
cmp --silent "$work/requirements.txt" "$work/sent.txt" && cmp --silent "$work/requirements.txt" "$work/read.txt" ||
    fail "the allow list did not come back as it was sent"
# Without Accept the list is JSON, and a line that is not name==version is refused with its number.
expect 200 GET "$packages_path" | jq --exit-status '[.packages[] | .hashes | length] == [2, 1]' > /dev/null
printf 'numpy==2.1.0 --hash=sha256:%s\nrequests>=2\n' "$(repeat64 0)" > "$work/refused.txt"
expect 422 PUT "$packages_path" --header 'Content-Type: text/plain' --data-binary "@$work/refused.txt" |
    jq --exit-status '.code == "invalid_request" and .details[0].line == 2' > /dev/null
# The test case of this check asks for no package: the empty list of before is put back.
expect 200 PUT "$packages_path" --header 'Content-Type: text/plain' --data-binary '' > /dev/null
ok "the allow list of the tenant, sent and read back as a requirements file with hashes"

testcase_id=$(expect 201 POST "/alpha/v1/$tenant/testcases?name=portal_login" \
    --header 'Content-Type: application/vnd.alyvix.testcase+zip' --data-binary "@$testcase_file" | jq --exit-status --raw-output '.id')
ok "test case uploaded ($testcase_id)"

created=$(json 201 POST /alpha/v1/super-admin/runners "{\"name\": \"$runner_name\", \"tenant_id\": $tenant_id, \"slots\": 1}")
runner_id=$(jq --exit-status '.runner.id' <<< "$created")
# Written in place, then given to the user of the runner.
jq --exit-status --raw-output --join-output '.enrolment.token' <<< "$created" > "$RUNNER_TOKEN_FILE"
sudo chown 10001:10001 "$RUNNER_TOKEN_FILE"
sudo chmod 0400 "$RUNNER_TOKEN_FILE"
ok "runner $runner_name ($runner_id) created; its token is a file of the runner user, mode 400"

compose exec -T server cat /var/lib/alyvix/certs/internal/ca.crt > "$AUTHORITY_FILE"
chmod 0644 "$AUTHORITY_FILE"
grep --quiet 'BEGIN CERTIFICATE' "$AUTHORITY_FILE" || fail "the certificate of the internal authority is missing"
ok "the certificate of the internal authority, copied for the runner"

# --- 3. The runner -------------------------------------------------------------------------

log "runner"
compose up --detach site otel-collector runner
runner_connected() {
    [ "$(request GET /alpha/v1/super-admin/runners)" = 200 ] &&
        jq --exit-status --arg name "$runner_name" \
            '.[] | select(.name == $name) | .enrolled and (.open_connections // 0) >= 1' "$work/body" > /dev/null
}
wait_until 180 "the runner enrolled and connected" runner_connected
jq --arg name "$runner_name" '.[] | select(.name == $name) | {executable_version, runtime_version, capabilities, browser_sandbox}' "$work/body"
jq --exit-status --arg name "$runner_name" '.[] | select(.name == $name) | .runtime_version != null and (.capabilities | index("browser") != null)' \
    "$work/body" > /dev/null || fail "the runner reported no runtime or no browser"
ok "the runner reported its runtime and the capability browser"
# What the runner found when it started, with the check of the runtime.
jq --exit-status --arg name "$runner_name" '.[] | select(.name == $name) | .browser_sandbox == true' "$work/body" > /dev/null ||
    fail "the runner did not report a browser that starts with its sandbox"
ok "the runner reported that the browser starts with its sandbox"

runner_facts=$(compose exec -T runner bash -s <<'SCRIPT'
set -u
grep --extended-regexp '^(Uid|CapPrm|CapEff|CapBnd|CapAmb|NoNewPrivs|Seccomp):' /proc/1/status
# Sockets in the state LISTEN. The name resolver of Docker has one on 127.0.0.11 in every
# container of a Compose network: it is not of the runner.
echo "listening $(awk '$4 == "0A" && $2 !~ /^0B00007F:/ {print $2}' /proc/net/tcp /proc/net/tcp6 | tr '\n' ' ')"
echo "state $(stat --format '%U %a' /var/lib/alyvix-runner)"
echo "identity $(stat --format '%U %a' /var/lib/alyvix-runner/identity.json)"
case ",$(awk '$2 == "/" {print $4}' /proc/mounts)," in
    *,ro,*) echo "root_file_system read-only" ;;
    *) echo "root_file_system writable" ;;
esac
SCRIPT
)
echo "$runner_facts"
runner_fact() { awk -v key="$1" '$1 == key {sub(/^[^ \t]+[ \t]+/, ""); print}' <<< "$runner_facts"; }
[[ "$(runner_fact Uid:)" == "10001"* ]] || fail "the runner does not run as 10001"
for capability in CapPrm: CapEff: CapBnd: CapAmb:; do
    [ "$(runner_fact "$capability")" = 0000000000000000 ] || fail "the runner holds capabilities ($capability)"
done
[ "$(runner_fact NoNewPrivs:)" = 1 ] && [ "$(runner_fact Seccomp:)" = 2 ] || fail "the runner has no no-new-privs or no system call filter"
ok "the runner runs as 10001 with no capability, no-new-privileges and a system call filter"
[ -z "$(runner_fact listening)" ] || fail "the runner listens on a port: $(runner_fact listening)"
ok "the runner listens on no port"
[ "$(runner_fact root_file_system)" = read-only ] || fail "the root file system of the runner is writable"
ok "the root file system of the runner is read-only"
[ "$(runner_fact state)" = "alyvix-runner 700" ] && [ "$(runner_fact identity)" = "alyvix-runner 600" ] ||
    fail "the state of the runner is $(runner_fact state), its key file $(runner_fact identity)"
ok "the key and the certificate of the runner are in its volume, for its user only"

compose exec -T runner /opt/alyvix/runtime/bin/python -I -c 'import alyvix._native' ||
    fail "the native module of the runtime does not load in the image"
ok "the native module of the runtime loads: the wheel needs nothing that the image lacks"

# The browser with its sandbox, as the runtime starts it first. It fails when the sandbox
# cannot start, instead of going on without it.
sandboxed='
from playwright.sync_api import sync_playwright
with sync_playwright() as playwright:
    browser = playwright.chromium.launch(chromium_sandbox=True)
    page = browser.new_page()
    page.goto("data:text/html,<title>sandboxed</title>")
    print(page.title())
    browser.close()
'
[ "$(compose exec -T --env HOME=/tmp runner /opt/alyvix/runtime/bin/python -I -c "$sandboxed")" = sandboxed ] ||
    fail "the browser does not start with its sandbox under the system call filter of the image"
ok "the browser starts with its sandbox under the system call filter of the image"
# For the record, not a check: the same container with the default filter of Docker.
if docker run --rm --read-only --tmpfs /tmp --cap-drop ALL --security-opt no-new-privileges:true --env HOME=/tmp \
    --entrypoint /opt/alyvix/runtime/bin/python "$runner_image" -I -c "$sandboxed" > /dev/null 2>&1; then
    echo "note    with the default filter of Docker the sandbox starts too on this host"
else
    echo "note    with the default filter of Docker the sandbox does not start on this host"
fi

# --- 4. A run on schedule ------------------------------------------------------------------

log "license"
seats() {
    [ "$(request GET /alpha/v1/server)" = 200 ] && jq --exit-status '(.scheduler.seats // 0) >= 1' "$work/body" > /dev/null
}
licensed=yes
if [ -z "$license_bundle" ]; then
    licensed=no
    # The form of a warning of GitHub Actions; elsewhere it is a plain line.
    echo "::warning::No license was given (ALYVIX_CHECK_LICENSE_BUNDLE): the scheduled runs and their measures in the collector were NOT tried."
elif ! waited=$(wait_until 60 "the license gives the scheduler a seat" seats 2>&1); then
    expect 200 GET /v6/super-admin/license_status | jq '{service_status, subscription_plan, expiration_date, licensed_sessions}' >&2 || true
    fail "the license of ALYVIX_CHECK_LICENSE_BUNDLE gives no seat, so no run can start (docs/containers.md, \"The license\")"
else
    echo "$waited"
fi

log "schedule"
schedule=$(jq --null-input --arg testcase "$testcase_id" \
    '{testcase_id: $testcase, interval_minutes: 1, parameters: {base_url: "http://site:8080"}}')
saved=$(json 201 POST "/alpha/v1/$tenant/schedules" "$schedule")
jq '.warnings' <<< "$saved"
schedule_id=$(jq --exit-status '.schedule.id' <<< "$saved")
ok "schedule $schedule_id: every minute, the page of the site service"
# While the server is replaced below, the runner is away for a while: a run that came due then
# would fail with no_runner_available, so the schedule is off meanwhile.
switch_schedule() {
    json 200 PUT "/alpha/v1/$tenant/schedules/$schedule_id" "$(jq --argjson enabled "$1" '. + {enabled: $enabled}' <<< "$schedule")" > /dev/null
}

# The scheduled runs of the test case, the newest first.
good_runs() {
    [ "$(request GET "/alpha/v1/$tenant/runs?testcase_id=$testcase_id&limit=100")" = 200 ] &&
        jq '[.runs[] | select(.trigger == "schedule")]' "$work/body"
}
runs_at_least() {
    local runs
    runs=$(good_runs) || return 1
    if jq --exit-status 'any(.exit == "failed")' <<< "$runs" > /dev/null; then
        jq '.[] | select(.exit == "failed") | {id, error_code, error_message}' <<< "$runs" >&2
        fail "a scheduled run failed"
    fi
    jq --exit-status --argjson count "$1" 'length >= $count' <<< "$runs" > /dev/null
}
newest_run() { good_runs | jq --raw-output '.[0].id'; }
check_newest_run() {
    good_runs | jq '.[0] | {id, trigger, exit, state, runner_id, location, duration_us, browser, browser_version}'
    good_runs | jq --exit-status --argjson runner "$runner_id" '.[0] | .runner_id == $runner and .location == "default"' > /dev/null ||
        fail "the run did not happen on the runner container"
    ok "the run happened on $runner_name"
}
arrived() {
    sudo test -f "$CHECK_OTEL_DIR/received.jsonl" &&
        sudo grep --quiet --fixed-strings "$1" "$CHECK_OTEL_DIR/received.jsonl" &&
        sudo grep --quiet --fixed-strings 'alyvix.measure.duration' "$CHECK_OTEL_DIR/received.jsonl" &&
        sudo grep --quiet --fixed-strings 'open_login' "$CHECK_OTEL_DIR/received.jsonl"
}

if [ "$licensed" = yes ]; then
    wait_until 300 "a scheduled run of the test case is stored" runs_at_least 1
    check_newest_run
    first_run=$(newest_run)
    wait_until 120 "its trace and the gauge of its measure open_login reached the collector" arrived "$first_run"
fi

# --- 5. A new master key, and a new server container on the same volumes ---------------------

log "new master key and a new server container"
switch_schedule false
compose stop server
compose run --rm --no-deps -T server --new-master-key | tee "$work/rotation"
grep --quiet 'master key' "$work/rotation" || fail "--new-master-key in a one-time container did not end well"
ok "--new-master-key ran in a one-time container on the volumes of the stopped server"
start_server --force-recreate
server_facts=$(facts)
[ "$(fact server_id)" = "$server_id" ] && [ "$(fact host_name)" = alyvix-server ] ||
    fail "the new container has another server id or host name"
ok "the new container has the server id of the configuration volume and the same host name"
wait_until 180 "the runner connected again with its certificate" runner_connected
if [ "$licensed" = no ]; then
    log "checks passed, without the scheduled runs: no license was given"
    exit 0
fi
wait_until 60 "the license still gives the scheduler a seat" seats
# Counted while the schedule is off and the old container is gone: no run of before comes later.
stored=$(good_runs | jq 'length')
switch_schedule true
wait_until 300 "a scheduled run of the new container is stored" runs_at_least $((stored + 1))
check_newest_run
second_run=$(newest_run)
[ "$second_run" != "$first_run" ] || fail "no new run"
wait_until 120 "the second run reached the collector: the secrets were read with the new master key" arrived "$second_run"

log "all checks passed"
