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
# which the step run serves on http://127.0.0.1:8080. The license is the one of the Compose check:
# the job puts its files in place and gives the orchestrator the host name it was made for. Needs
# curl, jq, openssl and python.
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
    wait_until 180 "the web server answers on HTTPS" https_answers
    wait_until 60 "GET /alpha/v1/server answers 200 to an administrator" api_answers
    create_tenant_with_testcase http://127.0.0.1:8080
    register_runner "$work/runner-token"
    printf 'runner_id=%s\ntestcase_id=%s\n' "$runner_id" "$testcase_id" > "$work/ids"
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
    check_runner_report
    wait_until 30 "the page of the test case answers at http://127.0.0.1:8080/login/" site_answers
    run_with_browser
    check_browser_sandbox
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
