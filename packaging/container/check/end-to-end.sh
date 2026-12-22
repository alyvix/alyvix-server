#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# The deployment of the end-to-end check with Alyvix Studio (apps/desktop/e2e/real-server.test.ts
# of the Studio repository): compose.yaml with check/compose.check.yaml and
# check/compose.end-to-end.yaml, prepared as an administrator does it, and left running for the
# test.
#
#   end-to-end.sh start FOLDER           starts it: the tenant `end-to-end` with its OpenTelemetry
#                                        channel, a personal access token of the role editor for
#                                        Studio, a package index with one package on the allow
#                                        list, the runner declared in runners.json and its
#                                        enrolment, the license. FOLDER
#                                        must not exist; it gets the files of this run and
#                                        studio.env, the variables of the test.
#   end-to-end.sh stop FOLDER EVIDENCE   writes the logs of the containers and the file of the
#                                        collector into EVIDENCE, removes the containers, their
#                                        volumes and FOLDER.
#
# Studio records the page of the service `site` on the machine of the check, and the runner opens
# the address that was recorded, so both reach it at http://site:8080: the port is published on
# 127.0.0.1, and the name `site` must be 127.0.0.1 in /etc/hosts of the machine.
#
# Needs a license (ALYVIX_CHECK_LICENSE_BUNDLE, see check.sh): without it no run starts. Needs
# Docker with Compose, curl, jq, openssl and sudo. Images: ALYVIX_SERVER_IMAGE and
# ALYVIX_RUNNER_IMAGE, as for check.sh.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
tenant=end-to-end
runner_name=end-to-end-runner-1
site=http://site:8080/order/
compose_files=("$here/check/compose.check.yaml" "$here/check/compose.end-to-end.yaml")
# shellcheck source=common.sh
source "$here/check/common.sh"

usage() { fail "usage: end-to-end.sh start FOLDER, or end-to-end.sh stop FOLDER EVIDENCE"; }
[ $# -ge 2 ] || usage
action=$1
work=$2

# The variables of compose.yaml for this run, read again by `stop`.
compose_env="$work/compose.env"

# The package of the index of the check, which a test case of Studio imports.
package=alyvix-check-greeting
package_version=1.0
# A package of pure Python, built here as a wheel into the folder of the index, and the allow list
# of the tenant with the hash of that wheel.
make_index() {
    local module=alyvix_check_greeting
    local info="$module-$package_version.dist-info" source="$work/package" folder="$CHECK_INDEX_DIR/simple/$package"
    local wheel="$folder/$module-$package_version-py3-none-any.whl" digest
    mkdir -p "$source/$module" "$source/$info" "$folder"
    echo 'WORD = "hello from the index of the check"' > "$source/$module/__init__.py"
    printf 'Metadata-Version: 2.1\nName: %s\nVersion: %s\n' "$package" "$package_version" > "$source/$info/METADATA"
    printf 'Wheel-Version: 1.0\nGenerator: end-to-end.sh\nRoot-Is-Purelib: true\nTag: py3-none-any\n' > "$source/$info/WHEEL"
    printf '%s,,\n' "$module/__init__.py" "$info/METADATA" "$info/WHEEL" "$info/RECORD" > "$source/$info/RECORD"
    (cd "$source" && python3 -m zipfile -c "$wheel" "$module" "$info")
    digest=$(sha256sum "$wheel" | cut -d ' ' -f 1)
    json 200 PUT "/alpha/v1/super-admin/tenants/$tenant_id/packages" \
        "{\"packages\": [{\"name\": \"$package\", \"version\": \"$package_version\", \"hashes\": [\"$digest\"]}]}" > /dev/null
    ok "$package $package_version in the index of the runner and in the allow list of $tenant"
}

start() {
    [ -n "$license_bundle" ] ||
        fail "ALYVIX_CHECK_LICENSE_BUNDLE is not set: without a license no run starts, so the chain cannot be checked."
    [ ! -e "$work" ] || fail "$work exists already: the check makes it and removes it at the end."
    mkdir -p "$work"
    chmod 0700 "$work"

    log "files of this run"
    make_files
    # The collector writes its file as the user of the check, who reads it.
    export CHECK_COLLECTOR_USER
    CHECK_COLLECTOR_USER="$(id -u):$(id -g)"
    export CHECK_INDEX_DIR="$work/index"
    mkdir "$CHECK_INDEX_DIR"
    declare -p DB_PASSWORD_FILE AUTHORITY_FILE RUNNER_TOKEN_FILE CHECK_OTEL_DIR CHECK_COLLECTOR_USER CHECK_INDEX_DIR ALYVIX_LOG_LEVEL |
        sed 's/^declare -x //' > "$compose_env"

    log "database"
    start_database
    log "server"
    start_server

    log "the administrator: tenant, channel, token of Studio"
    create_tenant
    copy_authority
    local created
    created=$(json 201 POST /alpha/v1/super-admin/tokens \
        "{\"name\": \"Studio of the end-to-end check\", \"role\": \"editor\", \"tenant_id\": $tenant_id, \"expires_in_days\": 1}")
    (umask 0077 && jq --exit-status --raw-output --join-output '.token' <<< "$created" > "$work/studio-token")
    ok "a personal access token of the role editor of $tenant, in a file of this user"
    # The certificate that the web server shows, which Studio asks the user to trust.
    compose exec -T server cat /etc/alyvix/certs/webserver/self_signed/cert.crt > "$work/server.crt"
    grep --quiet 'BEGIN CERTIFICATE' "$work/server.crt" || fail "the certificate of the web server is missing"
    ok "the certificate of the web server"

    log "package index, runner, site and collector"
    make_index
    compose up --detach index
    start_runner
    curl --silent --fail --max-time 10 --output /dev/null "$site" ||
        fail "$site does not answer on this machine: the name site must be 127.0.0.1 in /etc/hosts"
    ok "the site answers at $site on this machine"
    wait_for_seat

    cat > "$work/studio.env" <<ENV
ALYVIX_E2E_SERVER=$base
ALYVIX_E2E_TENANT=$tenant
ALYVIX_E2E_TOKEN_FILE=$work/studio-token
ALYVIX_E2E_CERTIFICATE_FILE=$work/server.crt
ALYVIX_E2E_SITE=$site
ALYVIX_E2E_RUNNER_ID=$runner_id
ALYVIX_E2E_COLLECTOR_FILE=$CHECK_OTEL_DIR/received.jsonl
ALYVIX_E2E_PACKAGE=$package==$package_version
ENV
    log "the deployment runs; the variables of the test are in $work/studio.env"
}

stop() {
    local evidence=$1
    if [ ! -f "$compose_env" ]; then
        # `start` ended before it started a container.
        sudo rm -rf "$work"
        ok "no deployment was started in $work"
        return
    fi
    set -a
    # shellcheck source=/dev/null
    source "$compose_env"
    set +a
    mkdir -p "$evidence"
    compose logs --no-color --timestamps > "$evidence/containers.log" 2>&1 || true
    if [ -f "$CHECK_OTEL_DIR/received.jsonl" ]; then
        cp "$CHECK_OTEL_DIR/received.jsonl" "$evidence/collector.jsonl"
    fi
    compose down --volumes --remove-orphans
    sudo rm -rf "$work"
    ok "the deployment of the end-to-end check is removed; its logs are in $evidence"
}

case "$action" in
    start) start ;;
    stop)
        [ $# -eq 3 ] || usage
        stop "$3"
        ;;
    *) usage ;;
esac
