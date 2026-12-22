#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# What an administrator does in the API for a runner that is a service of a host, against the
# orchestrator and the web server of the same machine (the job "Runner service" of the workflow
# Alpha, on Linux and on Windows). The job installs the server, the runtime and the service, and
# declares the runner in runners.json, between the four steps of this script:
#
#   check_service_runner.sh files WORK    the key of the signed tokens and mapping.json, in the
#                                         layout of the configuration folder of a server, in
#                                         WORK/config; a token of an administrator for the steps
#                                         below
#   check_service_runner.sh prepare WORK  once the web server answers: a tenant with the secret and
#                                         the parameter of the test case portal_login, and the
#                                         test case
#   check_service_runner.sh declared WORK once runners.json declares the runner service-runner
#                                         for that tenant: the server registers it by itself, with
#                                         one slot, not enrolled yet
#   check_service_runner.sh run WORK      once the service runs: it enrols and connects, reports
#                                         its runtime, Chromium and its browser sandbox, and one
#                                         run of the test case with the browser happens on it;
#                                         then a copy of the test case that asks for Firefox,
#                                         which the runner does not have, is asked to run twice:
#                                         both runs are stored as failed, and the journal of
#                                         systemd or the Application event log of Windows says
#                                         once that the test case cannot run
#
# The page of the test case is the site of the Compose check (packaging/container/check/site),
# which the step run serves on http://127.0.0.1:8080. The license is the one of the Compose check:
# the job puts its files in place and gives the orchestrator the host name it was made for. Needs
# curl, jq, openssl and python.
#
# ALYVIX_CHECK_TESTCASE: the test case file (default: portal_login.alyvix of the fixtures of the
# runtime checkout next to this repository).
# ALYVIX_CHECK_RUNTIME_PYTHON: the Python of the runtime that the job installed, for the step run.
set -euo pipefail

if [ "$#" -ne 2 ]; then
    echo "usage: check_service_runner.sh files|prepare|declared|run WORK" >&2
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
    wait_until 180 "the web server answers on HTTPS" https_answers
    wait_until 60 "GET /alpha/v1/server answers 200 to an administrator" api_answers
    create_tenant_with_testcase http://127.0.0.1:8080
    printf 'tenant_id=%s\ntestcase_id=%s\n' "$tenant_id" "$testcase_id" > "$work/ids"
}

runner_registered() {
    [ "$(request GET /alpha/v1/super-admin/runners)" = 200 ] &&
        jq --exit-status --arg name "$runner_name" '.[] | select(.name == $name)' "$work/body" > /dev/null
}
# runners.json is read every 15 seconds; no step in the API makes the runner.
declared() {
    # shellcheck source=/dev/null
    source "$work/ids"
    wait_until 60 "the server registered the runner of runners.json" runner_registered
    jq --exit-status --arg name "$runner_name" --argjson tenant "$tenant_id" \
        '.[] | select(.name == $name) | .tenant_id == $tenant and .slots == 1 and (.enrolled | not) and .revoked_at == null' "$work/body" > /dev/null ||
        fail "the registered runner is not the one of runners.json: $(jq --arg name "$runner_name" '.[] | select(.name == $name)' "$work/body")"
    ok "$runner_name of runners.json is registered for the tenant $tenant ($tenant_id) with one slot, not enrolled yet"
}

site_answers() { curl --silent --fail --max-time 5 --output /dev/null http://127.0.0.1:8080/login/; }
stop_site() {
    local status=$?
    kill "$site" 2> /dev/null || true
    if [ "$status" -ne 0 ]; then
        echo "== the log of the site"
        cat "$work/site.log" || true
    fi
}

# What the orchestrator writes for an administrator whatever the level of the log is, one message
# for each line: the journal of systemd, or the errors of its source in the Application event log
# of Windows.
platform_log() {
    case "$(uname -s)" in
        Linux) sudo journalctl --unit alyvix-orchestrator --no-pager --output cat ;;
        *)
            pwsh -NoProfile -Command "Get-WinEvent -FilterHashtable @{ LogName = 'Application'; Level = 2 } -ErrorAction SilentlyContinue |
                Where-Object ProviderName -eq 'AlyvixOrchestrator' | ForEach-Object { \$_.Properties[0].Value }"
            ;;
    esac
}
cannot_run_lines() { platform_log | grep --fixed-strings 'The test case "portal_login_firefox"' | grep --fixed-strings 'cannot run' || true; }
one_cannot_run_line() { [ "$(cannot_run_lines | wc -l)" -eq 1 ]; }

# A test case that no place can run: the only runner has Chromium, and the test case asks for
# Firefox. Each of its runs is stored as failed, and the log that an administrator sees says so
# once, not once for each run.
no_place() {
    local firefox_id request_id runs
    "${ALYVIX_CHECK_RUNTIME_PYTHON:?the Python of the runtime}" -I "$repository/tools/firefox_testcase.py" "$testcase_file" > "$work/firefox.alyvix"
    firefox_id=$(expect 201 POST "/alpha/v1/$tenant/testcases?name=portal_login_firefox" \
        --header 'Content-Type: application/vnd.alyvix.testcase+zip' --data-binary "@$work/firefox.alyvix" | jq --exit-status --raw-output '.id')
    ok "a copy of the test case that asks for Firefox, which the runner does not have ($firefox_id)"
    for _ in 1 2; do
        request_id=$(json 202 POST "/alpha/v1/$tenant/testcases/$firefox_id/run-now" '{}' | jq --exit-status --raw-output '.request_id')
        wait_until 120 "a run that no place can take ended" run_request_ended "$request_id"
        jq . "$work/body"
    done
    runs=$(expect 200 GET "/alpha/v1/$tenant/runs?testcase_id=$firefox_id&limit=100")
    jq '[.runs[] | {id, exit, error_code, error_message}]' <<< "$runs"
    jq --exit-status '(.runs | length) == 2 and all(.runs[]; .exit == "failed" and .error_code == "capability_missing")' <<< "$runs" > /dev/null ||
        fail "the two runs are not stored as failed with the code capability_missing"
    ok "both runs are stored as failed with the code capability_missing"
    if ! (wait_until 60 "the log that an administrator sees says once that the test case cannot run" one_cannot_run_line); then
        echo "the lines of the log about the test case:" >&2
        cannot_run_lines >&2
        exit 1
    fi
    # A second message would come with the second run: it is looked for once more after a pause.
    sleep 5
    one_cannot_run_line || fail "the log says more than once that the test case cannot run"
    cannot_run_lines
}

run() {
    # shellcheck source=/dev/null
    source "$work/ids"
    # The page of the test case lives as long as this step: on Windows the job ends the programs
    # that an earlier step started.
    python -m http.server --bind 127.0.0.1 --directory "$repository/packaging/container/check/site" 8080 > "$work/site.log" 2>&1 &
    site=$!
    trap stop_site EXIT
    # The runner checks its browser before it connects, for two minutes at most.
    wait_until 300 "the service runner enrolled and connected" runner_connected
    runner_id=$(jq --exit-status --arg name "$runner_name" '.[] | select(.name == $name) | .id' "$work/body")
    check_runner_report
    wait_until 30 "the page of the test case answers at http://127.0.0.1:8080/login/" site_answers
    run_with_browser
    check_browser_sandbox
    no_place
}

case "$step" in
    files) files ;;
    prepare)
        token=$(cat "$work/admin-token")
        prepare
        ;;
    declared)
        token=$(cat "$work/admin-token")
        declared
        ;;
    run)
        token=$(cat "$work/admin-token")
        run
        ;;
    *)
        echo "usage: check_service_runner.sh files|prepare|declared|run WORK" >&2
        exit 2
        ;;
esac
