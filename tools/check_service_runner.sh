#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# What an administrator does in the API for a runner that is a service of a host, against the
# orchestrator and the web server of the same machine (the job "Runner service" of the workflow
# Alpha, on Linux and on Windows). The job installs the server, the runtime and the service between
# the three steps of this script:
#
#   check_service_runner.sh files WORK    the key of the signed tokens and mapping.json, in the
#                                         layout of the configuration folder of a server, in
#                                         WORK/config; a token of an administrator for the steps
#                                         below
#   check_service_runner.sh prepare WORK  once the web server answers: a tenant with the secret and
#                                         the parameter of the test case portal_login, the test
#                                         case, and a runner of the tenant, whose one-time
#                                         enrolment token is written to WORK/runner-token
#   check_service_runner.sh run WORK      once the service runs: it enrols and connects, reports
#                                         its runtime, Chromium and its browser sandbox, and one
#                                         run of the test case with the browser happens on it
#
# The page of the test case is the site of the Compose check (packaging/container/check/site),
# which the job serves on http://127.0.0.1:8080. The license is the one of the Compose check: the
# job puts its files in place and gives the orchestrator the host name it was made for. Needs
# curl, jq and openssl.
#
# ALYVIX_CHECK_TESTCASE: the test case file (default: portal_login.alyvix of the fixtures of the
# runtime checkout next to this repository).
set -euo pipefail

if [ "$#" -ne 2 ]; then
    echo "usage: check_service_runner.sh files|prepare|run WORK" >&2
    exit 2
fi
step=$1
# The absolute path of a folder. In the bash of Git for Windows it is written D:/a/b (pwd -W): the
# programs of Windows take it too, also after the @ of curl, which "/d/a/b" is not converted in.
absolute() { (cd "$1" && { pwd -W 2> /dev/null || pwd; }); }
mkdir -p "$2"
work=$(absolute "$2")
repository=$(absolute "$(dirname "${BASH_SOURCE[0]}")/..")
testcase_file=${ALYVIX_CHECK_TESTCASE:-$repository/../alyvix-alpha/alyvix/spec/fixtures/archives/portal_login.alyvix}
tenant=service-check
runner_name=service-runner
# shellcheck source=../packaging/container/check/common.sh
source "$repository/packaging/container/check/common.sh"

files() {
    make_signing_files "$work/config"
    (umask 0077 && printf '%s' "$token" > "$work/admin-token")
    ok "the key of the signed tokens, mapping.json and a token of an administrator in $work"
}

prepare() {
    [ -f "$testcase_file" ] || fail "the test case file is missing: $testcase_file"
    wait_until 180 "the web server answers on HTTPS" https_answers
    wait_until 60 "GET /alpha/v1/server answers 200 to an administrator" api_answers

    local tenant_id testcase_id created runner_id
    tenant_id=$(json 200 POST /v6/super-admin/tenants "{\"name\": \"$tenant\"}" | jq --exit-status '.id')
    ok "tenant $tenant ($tenant_id)"
    json 204 PUT "/alpha/v1/$tenant/secrets/password" "{\"value\": \"$(random)\"}" > /dev/null
    json 204 PUT "/alpha/v1/$tenant/parameters" '{"parameters": {"base_url": "http://127.0.0.1:8080"}}' > /dev/null
    ok "the secret and the parameter of the test case: the page of the site on this machine"
    testcase_id=$(expect 201 POST "/alpha/v1/$tenant/testcases?name=portal_login" \
        --header 'Content-Type: application/vnd.alyvix.testcase+zip' --data-binary "@$testcase_file" | jq --exit-status --raw-output '.id')
    ok "test case uploaded ($testcase_id)"

    created=$(json 201 POST /alpha/v1/super-admin/runners "{\"name\": \"$runner_name\", \"tenant_id\": $tenant_id, \"slots\": 1}")
    runner_id=$(jq --exit-status '.runner.id' <<< "$created")
    (umask 0077 && jq --exit-status --raw-output --join-output '.enrolment.token' <<< "$created" > "$work/runner-token")
    printf 'runner_id=%s\ntestcase_id=%s\n' "$runner_id" "$testcase_id" > "$work/ids"
    ok "runner $runner_name ($runner_id) created; its enrolment token is in $work/runner-token"
}

run() {
    local runner_id testcase_id sandbox run_id
    # shellcheck source=/dev/null
    source "$work/ids"
    # The runner checks its browser before it connects, for two minutes at most.
    wait_until 300 "the service runner enrolled and connected" runner_connected
    jq --arg name "$runner_name" '.[] | select(.name == $name) | {executable_version, runtime_version, capabilities, browser_sandbox}' \
        "$work/body" | tee "$work/runner.json"
    jq --exit-status '.runtime_version != null and (.capabilities | index("browser:chromium") != null)' "$work/runner.json" > /dev/null ||
        fail "the service runner reported no runtime or no Chromium"
    ok "the service runner reported its runtime and the browser engine chromium"
    sandbox=$(jq --raw-output '.browser_sandbox' "$work/runner.json")

    wait_for_seat
    run_id=$(run_now "$testcase_id" 600)
    expect 200 GET "/alpha/v1/$tenant/runs/$run_id" | tee "$work/run.json" |
        jq '{id, trigger, exit, runner_id, runner_identity, hostname, browser, browser_version, error_code, error_message}'
    jq --exit-status --argjson runner "$runner_id" '.exit == "ok" and .runner_id == $runner and .browser == "chromium"' "$work/run.json" > /dev/null ||
        fail "the run of the test case did not end well with Chromium on the service runner"
    ok "the run of the test case opened the page with Chromium on the service runner and ended well"

    case "$sandbox" in
        true) ok "the service runner reported that the browser starts with its sandbox" ;;
        false) fail "the service runner reported that the browser starts only WITHOUT its sandbox (browser_sandbox false)" ;;
        *) fail "the service runner reported that the browser does not start (browser_sandbox $sandbox)" ;;
    esac
}

case "$step" in
    files) files ;;
    prepare)
        token=$(cat "$work/admin-token")
        prepare
        ;;
    run)
        token=$(cat "$work/admin-token")
        run
        ;;
    *)
        echo "usage: check_service_runner.sh files|prepare|run WORK" >&2
        exit 2
        ;;
esac
