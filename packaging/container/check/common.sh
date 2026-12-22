# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# What check.sh, end-to-end.sh, kubernetes.sh and tools/check_service_runner.sh share: the helpers,
# and the steps of an administrator that prepare the Compose deployment of the checks. Sourced,
# never run. The script that sources it sets, before it calls them:
#   here           the folder of compose.yaml
#   compose_files  the Compose files that come after compose.yaml, as an array (Compose only)
#   work           an empty folder of this run
#   tenant         the name of the tenant to create
#   runner_name    the name of the runner to declare
# ALYVIX_CHECK_LICENSE_BUNDLE: see check.sh.
# shellcheck shell=bash disable=SC2154

license_bundle=${ALYVIX_CHECK_LICENSE_BUNDLE:-}
base=https://127.0.0.1:8443

log() { printf '\n== %s\n' "$*"; }
ok() { printf 'ok      %s\n' "$*"; }
fail() {
    printf 'FAILED  %s\n' "$*" >&2
    exit 1
}
compose() {
    local files=(-f "$here/compose.yaml") file
    for file in "${compose_files[@]}"; do
        files+=(-f "$file")
    done
    docker compose --project-directory "$here" "${files[@]}" "$@"
}
random() { openssl rand -hex 24; }

# Python code that ends with 0 when it opens a TCP connection to the host argv[1], port argv[2],
# within 5 seconds, and with 3, printing the reason, when it does not. Any other exit code: the
# probe itself failed.
connect_probe='
import socket, sys
try:
    socket.create_connection((sys.argv[1], int(sys.argv[2])), timeout=5).close()
except OSError as error:
    print(f"{sys.argv[1]}:{sys.argv[2]}: {error}")
    sys.exit(3)
'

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
base64url() { base64 --wrap 0 | tr '+/' '-_' | tr --delete '='; }

# The files of this run in $work, as an administrator gives them: the database password, the
# empty file of the authority, the token of the runner, the folder of the collector, and in $seed
# the role mapping, the key of the signed tokens, runners.json and the license. Sets $token, a
# token of an administrator of $tenant.
make_files() {
    # The database password, a file of root with mode 0600, as the orchestrator asks.
    export DB_PASSWORD_FILE="$work/db-password"
    (umask 0077 && random > "$DB_PASSWORD_FILE")
    sudo chown root:root "$DB_PASSWORD_FILE"
    # Filled once the server exists. A bind mount keeps the file, so it is written in place, never
    # replaced.
    export AUTHORITY_FILE="$work/authority.crt" RUNNER_TOKEN_FILE="$work/runner-token"
    touch "$AUTHORITY_FILE"
    export CHECK_OTEL_DIR="$work/otel"
    mkdir "$CHECK_OTEL_DIR"
    # The collector writes as its own user.
    chmod 0777 "$CHECK_OTEL_DIR"
    export ALYVIX_LOG_LEVEL=debug

    seed="$work/seed"
    make_signing_files "$seed/etc/alyvix"
    # The runner is declared before the tenant exists: the server registers it when the tenant
    # comes. Its token is a file of the runner user.
    declare_runner "$RUNNER_TOKEN_FILE" "$seed/etc/alyvix/runners.json"
    sudo chown 10001:10001 "$RUNNER_TOKEN_FILE"
    sudo chmod 0400 "$RUNNER_TOKEN_FILE"
    if [ -n "$license_bundle" ]; then
        tar --extract --gzip --file "$license_bundle" --directory "$seed"
    fi
    ok "made a database password, a key for the signed tokens and a token of an administrator"
}

# A new enrolment token of the runner $runner_name in the file $1, for this user only, and the
# file $2, runners.json, which declares that runner with one slot for the tenant $tenant and the
# SHA-256 of the token: what alyvix-server --new-runner-token and an administrator do.
declare_runner() {
    local token_file=$1 runners_file=$2 sha256
    (umask 0077 && openssl rand -hex 32 | tr --delete '\n' > "$token_file")
    sha256=$(sha256sum "$token_file" | cut --delimiter ' ' --fields 1)
    mkdir -p "$(dirname "$runners_file")"
    jq --null-input --arg name "$runner_name" --arg tenant "$tenant" --arg sha256 "$sha256" \
        '{runners: [{name: $name, tenant: $tenant, slots: 1, token_sha256: $sha256}]}' > "$runners_file"
    ok "runner $runner_name declared in $runners_file for the tenant $tenant; its token is in $token_file"
}

# The key of the signed tokens and the role mapping, as an administrator gives them, in the
# layout of the configuration folder $1 of a server: certs/jwt/public.pem and mapping.json. Sets
# $token, a token of an administrator of $tenant for three hours.
make_signing_files() {
    local config=$1
    openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$work/jwt.key" 2> /dev/null
    mkdir -p "$config/certs/jwt"
    openssl pkey -in "$work/jwt.key" -pubout -out "$config/certs/jwt/public.pem"
    cat > "$config/mapping.json" <<'JSON'
{
  "role": {
    "admin": [["$.roles[?(@ == 'admin')]"]],
    "editor": [["$.roles[?(@ == 'editor')]"]],
    "viewer": [["$.roles[?(@ == 'viewer')]"]]
  },
  "tenants": "$.tenants"
}
JSON

    local header claims signature
    header=$(printf '{"alg":"RS512","typ":"JWT"}' | base64url)
    claims=$(printf '{"user":"check","roles":["admin"],"tenants":["%s"],"exp":%d}' "$tenant" $(($(date +%s) + 3 * 3600)) | base64url)
    signature=$(printf '%s.%s' "$header" "$claims" | openssl dgst -sha512 -sign "$work/jwt.key" -binary | base64url)
    token="$header.$claims.$signature"
}

# PostgreSQL, then the files of $seed in the volumes of the server.
start_database() {
    compose up --detach --wait --wait-timeout 180 postgres
    ok "PostgreSQL 18 runs with TLS"

    log "configuration of the server"
    # A one-time container on the volumes of the server puts the files in place before the first
    # start, as an administrator does.
    # shellcheck disable=SC2046
    (cd "$seed" && tar --create --file - etc $([ -d var ] && echo var)) |
        compose run --rm --no-deps -T --entrypoint tar server --extract --file - --no-same-owner --no-overwrite-dir --directory /
    ok "mapping.json and the key of the signed tokens are in the configuration volume"
}

https_answers() { [ "$(curl --silent --insecure --max-time 5 --output /dev/null --write-out '%{http_code}' "$base/" || true)" != 000 ]; }
api_answers() { [ "$(request GET /alpha/v1/server)" = 200 ]; }
start_server() {
    compose up --detach --no-deps "$@" server
    wait_until 180 "the web server answers on HTTPS" https_answers
    wait_until 60 "GET /alpha/v1/server answers 200 to an administrator" api_answers
}

# The tenant ($tenant_id) and its OpenTelemetry channel towards the collector of the check.
create_tenant() {
    tenant_id=$(json 200 POST /v6/super-admin/tenants "{\"name\": \"$tenant\"}" | jq --exit-status '.id')
    ok "tenant $tenant ($tenant_id)"

    # The collector speaks plain HTTP inside the Compose network; the channel still needs a CA.
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout /dev/null -subj /CN=check-collector \
        -days 2 -out "$work/collector-ca.crt" 2> /dev/null
    # A channel is sent to only when its three credentials are stored.
    local channel
    channel=$(jq --null-input --arg tenant "$tenant" --rawfile ca "$work/collector-ca.crt" --arg authorization "Bearer $(random)" \
        --arg secret "$(random)" \
        '{tenant_name: $tenant, ca_certificate: $ca, endpoint: "http://otel-collector:4318", service_name: "alyvix-check",
          deployment_environment: "check", authorization_header: $authorization, tenant_secret: $secret}')
    json 200 POST /v6/super-admin/otel "$channel" > /dev/null
    ok "OpenTelemetry channel of the tenant towards the collector"
}

# The certificate of the internal authority, copied for the runner.
copy_authority() {
    compose exec -T server cat /var/lib/alyvix/certs/internal/ca.crt > "$AUTHORITY_FILE"
    chmod 0644 "$AUTHORITY_FILE"
    grep --quiet 'BEGIN CERTIFICATE' "$AUTHORITY_FILE" || fail "the certificate of the internal authority is missing"
    ok "the certificate of the internal authority, copied for the runner"
}

runner_connected() {
    [ "$(request GET /alpha/v1/super-admin/runners)" = 200 ] &&
        jq --exit-status --arg name "$runner_name" \
            '.[] | select(.name == $name) | .enrolled and (.open_connections // 0) >= 1' "$work/body" > /dev/null
}
# The site, the collector and the runner ($runner_id); the list of the runners stays in
# $work/body.
start_runner() {
    compose up --detach site otel-collector runner
    wait_until 180 "the runner enrolled and connected" runner_connected
    runner_id=$(jq --exit-status --arg name "$runner_name" '.[] | select(.name == $name) | .id' "$work/body")
}

run_request_ended() {
    [ "$(request GET "/alpha/v1/$tenant/run-requests/$1")" = 200 ] &&
        jq --exit-status '.state | IN("finished", "not_started", "not_stored")' "$work/body" > /dev/null
}
# "Run now" for the test case $1 of $tenant, at any place, waiting at most $2 seconds for its end.
# Prints the id of the stored run; fails when the run did not start or was not stored. What the
# scheduler said of the request goes to the standard error.
run_now() {
    local request_id
    request_id=$(json 202 POST "/alpha/v1/$tenant/testcases/$1/run-now" '{}' | jq --exit-status --raw-output '.request_id') || exit 1
    wait_until "$2" "the run asked with \"run now\" ended" run_request_ended "$request_id" >&2
    jq . "$work/body" >&2
    jq --exit-status '.state == "finished"' "$work/body" > /dev/null || fail "the run was not executed and stored: $(jq --raw-output '.reason' "$work/body")"
    jq --raw-output '.run_id' "$work/body"
}

# The tenant $tenant ($tenant_id) for runs of the test case of $testcase_file (portal_login of
# the fixtures of the runtime), without a channel: its secret `password` and its parameter
# base_url=$1, the address of the site. The test case is uploaded ($testcase_id).
create_tenant_with_testcase() {
    [ -f "$testcase_file" ] || fail "the test case file is missing: $testcase_file"
    tenant_id=$(json 200 POST /v6/super-admin/tenants "{\"name\": \"$tenant\"}" | jq --exit-status '.id')
    ok "tenant $tenant ($tenant_id)"
    json 204 PUT "/alpha/v1/$tenant/secrets/password" "{\"value\": \"$(random)\"}" > /dev/null
    json 204 PUT "/alpha/v1/$tenant/parameters" "{\"parameters\": {\"base_url\": \"$1\"}}" > /dev/null
    ok "the secret and the parameter of the test case: the site at $1"
    testcase_id=$(expect 201 POST "/alpha/v1/$tenant/testcases?name=portal_login" \
        --header 'Content-Type: application/vnd.alyvix.testcase+zip' --data-binary "@$testcase_file" | jq --exit-status --raw-output '.id')
    ok "test case uploaded ($testcase_id)"
}

# What the runner $runner_name said when it connected, read from the list of the runners in
# $work/body (runner_connected): its runtime and Chromium. Sets $browser_sandbox.
check_runner_report() {
    jq --arg name "$runner_name" '.[] | select(.name == $name) | {executable_version, runtime_version, capabilities, browser_sandbox}' \
        "$work/body" | tee "$work/runner-report.json"
    jq --exit-status '.runtime_version != null and (.capabilities | index("browser:chromium") != null)' "$work/runner-report.json" > /dev/null ||
        fail "$runner_name reported no runtime or no Chromium"
    ok "$runner_name reported its runtime and the browser engine chromium"
    browser_sandbox=$(jq --raw-output '.browser_sandbox' "$work/runner-report.json")
}

# One run of the test case $testcase_id with "run now", once the license gives a seat: it must
# happen on the runner $runner_id with Chromium and end well.
run_with_browser() {
    local run_id
    wait_for_seat
    run_id=$(run_now "$testcase_id" 600)
    expect 200 GET "/alpha/v1/$tenant/runs/$run_id" | tee "$work/run.json" |
        jq '{id, trigger, exit, runner_id, runner_identity, hostname, browser, browser_version, error_code, error_message}'
    jq --exit-status --argjson runner "$runner_id" '.exit == "ok" and .runner_id == $runner and .browser == "chromium"' "$work/run.json" > /dev/null ||
        fail "the run of the test case did not end well with Chromium on $runner_name"
    ok "the run of the test case opened the page with Chromium on $runner_name and ended well"
}

# Fails unless $runner_name reported a browser that starts with its sandbox ($browser_sandbox).
check_browser_sandbox() {
    case "$browser_sandbox" in
        true) ok "$runner_name reported that the browser starts with its sandbox" ;;
        false) fail "$runner_name reported that the browser starts only WITHOUT its sandbox (browser_sandbox false)" ;;
        *) fail "$runner_name reported that the browser does not start (browser_sandbox $browser_sandbox)" ;;
    esac
}

seats() {
    [ "$(request GET /alpha/v1/server)" = 200 ] && jq --exit-status '(.scheduler.seats // 0) >= 1' "$work/body" > /dev/null
}
# Waits until the license of ALYVIX_CHECK_LICENSE_BUNDLE gives the scheduler a seat.
wait_for_seat() {
    local waited
    if ! waited=$(wait_until 60 "the license gives the scheduler a seat" seats 2>&1); then
        expect 200 GET /v6/super-admin/license_status | jq '{service_status, subscription_plan, expiration_date, licensed_sessions}' >&2 || true
        fail "the license of ALYVIX_CHECK_LICENSE_BUNDLE gives no seat, so no run can start (docs/containers.md, \"The license\")"
    fi
    echo "$waited"
}
