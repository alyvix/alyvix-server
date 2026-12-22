#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# End-to-end check of the container deployment (compose.yaml with check/compose.check.yaml and
# check/compose.nats.yaml):
#
#  1. PostgreSQL with TLS and the server start, with a runner declared in runners.json for a
#     tenant that does not exist yet; the role of the server is no superuser and owns its
#     database, and the superuser cannot log in over the network; the server runs as compose.yaml
#     says (users, capabilities, files).
#  2. An administrator creates the tenant, its OpenTelemetry channel, its NATS channel, a secret
#     and a test case in the API; the server registers the declared runner by itself.
#     The allow list of the Python packages of the tenant is sent and read back in the text
#     format. A NATS server that asks every client for a certificate starts, with a Telegraf that
#     reads the subjects of the channel as InfluxDB line protocol.
#  3. The runner enrols with its token and connects; it runs as compose.yaml says, it reaches the
#     runner endpoint of the server and not the database, and the browser starts with its sandbox
#     under the system call filter of the image.
#  4. A schedule is created; its run happens on the runner, and its measures reach the
#     collector, and Telegraf through NATS: the lines say what the API says of the measures.
#  5. A package with compiled code, which the runner image does not have, goes on the allow list
#     as uv writes it from the public package index (the steps of docs/packages.md); a test case
#     whose code node imports it runs once on the runner, which installs it by its hashes.
#  6. The server is stopped, its secrets get a new master key in a one-time container on the
#     same volumes, and a new server container on those volumes runs the schedule again.
#  7. NATS is stopped: a run still ends well and is stored, and the server writes one error.
#     NATS is started again: the next run reaches it.
#
# Every password, key and token is made here, for this run only. Needs Docker with Compose,
# curl, jq, openssl, python3 with venv, sudo (the secret files must belong to root and to the
# runner user), and the public package index.
#
# Images: ALYVIX_SERVER_IMAGE and ALYVIX_RUNNER_IMAGE (default alyvix-server:latest and
# alyvix-runner:latest), built as docs/containers.md says.
# ALYVIX_CHECK_TESTCASE: the test case file (default: portal_login.alyvix of the fixtures of the
# runtime checkout next to this repository).
# ALYVIX_CHECK_LICENSE_BUNDLE: a .tar.gz with the files of a license made for the host name
# `alyvix-server` (see docs/containers.md, "The license"). Without it the scheduler starts no
# run: the runs of steps 4, 5 and 6 are left out, with a warning.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
testcase_file=${ALYVIX_CHECK_TESTCASE:-$here/../../../alyvix-alpha/alyvix/spec/fixtures/archives/portal_login.alyvix}
runner_image=${ALYVIX_RUNNER_IMAGE:-alyvix-runner:latest}
tenant=check
runner_name=check-runner-1
compose_files=("$here/check/compose.check.yaml" "$here/check/compose.nats.yaml")
# The subject of the NATS channel of the tenant; check/telegraf.conf reads it, with `.v2` and
# `.selftest` after it.
nats_subject=alyvix.check
# shellcheck source=common.sh
source "$here/check/common.sh"

[ -f "$testcase_file" ] || fail "the test case file is missing: $testcase_file"

# --- NATS ------------------------------------------------------------------------------------

# The authority of the NATS server of the check and the two certificates that it signs, for this
# run only: the one of the NATS server, and the one that the Alyvix server, Telegraf and the
# command line client present.
make_nats_files() {
    export CHECK_NATS_DIR="$work/nats"
    local tls="$CHECK_NATS_DIR/tls" name extensions
    mkdir -p "$tls" "$CHECK_NATS_DIR/out"
    # Telegraf writes as its own user.
    chmod 0777 "$CHECK_NATS_DIR/out"
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout "$work/nats-authority.key" \
        -subj /CN=check-nats-authority -days 2 -out "$tls/ca.crt" 2> /dev/null
    for name in server client; do
        extensions="extendedKeyUsage=${name}Auth"
        [ "$name" = client ] || extensions+=$'\nsubjectAltName=DNS:nats'
        openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout "$tls/$name.key" \
            -subj "/CN=check-nats-$name" -out "$work/nats-$name.csr" 2> /dev/null
        openssl x509 -req -in "$work/nats-$name.csr" -CA "$tls/ca.crt" -CAkey "$work/nats-authority.key" \
            -CAserial "$work/nats-authority.srl" -CAcreateserial -days 2 -extfile <(echo "$extensions") -out "$tls/$name.crt" 2> /dev/null
    done
    # The containers read the two keys as users of their own. The folder above is for the user of
    # this run only.
    chmod 0755 "$CHECK_NATS_DIR" "$tls"
    chmod 0644 "$tls"/*
    ok "made an authority for NATS, a certificate for the NATS server and one for its clients"
}

# The NATS channel of $tenant towards the NATS server of the check, with the certificate of the
# clients.
create_nats_channel() {
    local tls="$CHECK_NATS_DIR/tls" channel
    channel=$(jq --null-input --arg tenant "$tenant" --arg subject "$nats_subject" --rawfile ca "$tls/ca.crt" \
        --rawfile certificate "$tls/client.crt" --rawfile key "$tls/client.key" \
        '{tenant_name: $tenant, nats_ca: $ca, nats_cert: $certificate, nats_key: $key, nats_ip_port: "nats:4222",
          nats_subject_name: $subject, nats_influxdb_version: 1}')
    json 200 POST /v6/super-admin/nats-influxdb "$channel" > /dev/null
    ok "NATS channel of the tenant towards the NATS server of the check, subject $nats_subject"
}

# What Telegraf read from NATS: one JSON object for each line.
received() { sudo cat "$CHECK_NATS_DIR/out/received.jsonl" 2> /dev/null || true; }

# nats_client [OPTIONS] pub SUBJECT BODY: the command line client of NATS, which trusts the
# authority of the check.
nats_client() { compose run --rm --no-deps -T nats-box --server tls://nats:4222 --tlsca /tls/ca.crt "$@" < /dev/null; }
client_certificate=(--tlscert /tls/client.crt --tlskey /tls/client.key)

# Sends a line with the tag from=$1 and says whether Telegraf read a line with that tag: Telegraf
# is then connected and reads the subjects.
selftest_arrived() {
    nats_client "${client_certificate[@]}" pub "$nats_subject.selftest" "alyvix_selftest,from=$1 value=1i" > /dev/null 2>&1 &&
        received | jq --exit-status --slurp --arg from "$1" --arg subject "$nats_subject.selftest" \
            'any(.[]; .name == "alyvix_selftest" and .tags.from == $from and .tags.subject == $subject)' > /dev/null
}

# The messages that Telegraf could not read as line protocol.
telegraf_errors() { compose logs --no-color telegraf 2>&1 | grep --fixed-strings 'failed to handle message on subject' || true; }
one_telegraf_error() { [ "$(telegraf_errors | wc -l)" -eq 1 ]; }

# The measures of the run $1 as the API gives them: every item of the test case, then its points
# of that run.
api_measures() {
    local item
    expect 200 GET "/alpha/v1/$tenant/testcases/$testcase_id/measures/summary" > "$work/measures-summary.json"
    jq --raw-output '.measures[].item_ref' "$work/measures-summary.json" | while read -r item; do
        expect 200 GET "/alpha/v1/$tenant/testcases/$testcase_id/measures" --get --data-urlencode "item=$item" --data-urlencode limit=500 |
            jq --arg item "$item" --arg run "$1" '.points[] | select(.run_id == $run) |
                {item_ref: $item, measure: .name, status, duration_us, warning_ms, critical_ms, timeout_ms}'
    done | jq --slurp --sort-keys --compact-output 'sort'
}

# The measures of the run $1 as Telegraf read them from the lines of version 2.
nats_measures() {
    received | jq --slurp --sort-keys --compact-output --arg run "$1" \
        '[.[] | select(.name == "alyvix_measure" and .fields.run_id == $run) |
            {item_ref: .tags.item_ref, measure: .tags.measure, status: .tags.status, duration_us: .fields.duration_us,
             warning_ms: .fields.warning_ms, critical_ms: .fields.critical_ms, timeout_ms: .fields.timeout_ms}] | sort'
}

# Whether the lines of the run $1 reached Telegraf and say what the API says of its measures.
on_nats() {
    local sent got
    # Compared as JSON values: 4000.0 of the API is 4000 of Telegraf.
    sent=$(api_measures "$1" 2> /dev/null) && got=$(nats_measures "$1") &&
        jq --null-input --exit-status --argjson sent "$sent" --argjson got "$got" '($sent | length) > 0 and $sent == $got' > /dev/null
}

# check_on_nats RUN WHAT: waits until the measures of the run are on NATS as the API gives them,
# one line for each. Then every line must be on the subject of version 2, name the test case, and
# have a time inside the run.
check_on_nats() {
    local run=$1
    if ! (wait_until 120 "$2" on_nats "$run"); then
        echo "the measures of the run in the API:" >&2
        api_measures "$run" >&2 || true
        echo "the measures of the run that Telegraf read from NATS:" >&2
        nats_measures "$run" >&2
        exit 1
    fi
    expect 200 GET "/alpha/v1/$tenant/runs/$run" > "$work/nats-run.json"
    received | jq --slurp --exit-status --arg run "$run" --arg subject "$nats_subject.v2" --slurpfile stored "$work/nats-run.json" '
        ($stored[0].started_at | sub("\\.[0-9]+"; "") | sub("\\+00:00$"; "Z") | fromdateiso8601 * 1000000) as $start
        | [.[] | select(.fields.run_id == $run)]
        | all(.[]; .tags.subject == $subject and .tags.testcase == "portal_login"
            and .timestamp >= $start and .timestamp <= $start + 1000000 + $stored[0].duration_us)' > /dev/null ||
        fail "a line of the run $run is not on the subject $nats_subject.v2, does not name the test case, or has a time out of the run"
    ok "its lines are on the subject $nats_subject.v2, name the test case and have a time inside the run"
}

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

# --- Files of this run ---------------------------------------------------------------------

log "files of this run"
make_files
make_nats_files

# --- 1. Database and server ----------------------------------------------------------------

log "database"
start_database
# The role of the server, asked as the superuser on the socket inside the database container.
role=$(compose exec -T postgres psql --username postgres --dbname postgres --no-psqlrc --tuples-only --no-align --field-separator ' ' \
    --command "SELECT r.rolsuper, r.rolcreatedb, r.rolcreaterole, pg_get_userbyid(d.datdba) FROM pg_roles r, pg_database d
               WHERE r.rolname = 'alyvix' AND d.datname = 'alyvix_server'" < /dev/null) || fail "PostgreSQL could not be asked about the role alyvix"
[ "$role" = "f f f alyvix" ] ||
    fail "the role alyvix must not be a superuser nor create databases or roles, and must own alyvix_server (superuser, create databases, create roles, owner): $role"
ok "the role alyvix of the server is no superuser, creates no database and no role, and owns alyvix_server"
if compose exec -T postgres psql 'host=postgres dbname=postgres user=postgres sslmode=require' --no-password --command 'SELECT 1' \
    < /dev/null > "$work/superuser" 2>&1; then
    fail "the superuser postgres logged in over the network"
fi
grep --quiet --fixed-strings 'no pg_hba.conf entry' "$work/superuser" ||
    fail "the superuser postgres was refused over the network, but not by the access file: $(cat "$work/superuser")"
ok "the access file refuses the superuser postgres over the network"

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
echo "runners_file $(stat --format '%U:%G %a' /etc/alyvix/runners.json)"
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
[ "$(fact runners_file)" = "root:alyvix-web 640" ] || fail "runners.json is $(fact runners_file), not root:alyvix-web 640"
ok "the web server can read runners.json and not change it, other users cannot read it"
[ "$(fact host_name)" = alyvix-server ] || fail "the host name is $(fact host_name)"
ok "the host name is fixed: alyvix-server"
[ "$(fact license_keys)" = 2 ] || fail "the public keys of the license service are not in the configuration volume"
ok "the two public keys of the license service are in the configuration volume"
server_id=$(fact server_id)
inspected=$(docker inspect --format '{{.HostConfig.PidMode}}|{{.HostConfig.CapDrop}}|{{.HostConfig.SecurityOpt}}' "$(compose ps --quiet server)")
[[ "$inspected" == "|"*ALL*"no-new-privileges"* ]] || fail "the server container is started as: $inspected"
ok "the server container has its own process namespace, every capability dropped but six, no-new-privileges"

# --- 2. What an administrator does in the API ----------------------------------------------

log "the administrator: tenant, channels, secret, test case"
create_tenant
create_nats_channel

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

copy_authority

log "NATS"
compose up --detach nats telegraf
wait_until 120 "Telegraf is connected to NATS with its certificate and reads the subjects of the channel" selftest_arrived start
if nats_client pub "$nats_subject.selftest" 'alyvix_selftest,from=nobody value=1i' > "$work/refused" 2>&1; then
    cat "$work/refused" >&2
    fail "NATS took a message from a client without a certificate"
fi
tail --lines 2 "$work/refused"
ok "NATS refuses a client without a certificate"
# The only message of this check that is not line protocol: the count of the errors of Telegraf
# must stay one to the end.
nats_client "${client_certificate[@]}" pub "$nats_subject.selftest" 'this is not a line' > /dev/null 2>&1 ||
    fail "the command line client could not send a message to NATS"
wait_until 60 "Telegraf wrote an error for a message that is not line protocol" one_telegraf_error

# --- 3. The runner -------------------------------------------------------------------------

log "runner"
start_runner
jq --arg name "$runner_name" '.[] | select(.name == $name) | {executable_version, runtime_version, capabilities, browser_sandbox}' "$work/body"
jq --exit-status --arg name "$runner_name" '.[] | select(.name == $name) | .runtime_version != null and (.capabilities | index("browser") != null)' \
    "$work/body" > /dev/null || fail "the runner reported no runtime or no browser"
ok "the runner reported its runtime and the capability browser"
# Every image has Chromium: the runner found it and states it as its engine.
jq --exit-status --arg name "$runner_name" '.[] | select(.name == $name) | .capabilities | index("browser:chromium") != null' \
    "$work/body" > /dev/null || fail "the runner did not state the browser engine chromium"
ok "the runner stated the browser engine chromium"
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
echo "tmp $(awk '$2 == "/tmp" {print $4}' /proc/mounts)"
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
limits=$(docker inspect --format '{{.HostConfig.PidsLimit}} {{.HostConfig.Memory}} {{.HostConfig.MemorySwap}}' "$(compose ps --quiet runner)")
[ "$limits" = "2048 4294967296 4294967296" ] ||
    fail "the runner container has the limits $limits (processes, memory, memory with swap), not 2048 4294967296 4294967296"
[[ ",$(runner_fact tmp)," == *,size=2097152k,* ]] || fail "the /tmp of the runner is not limited to 2 GiB: $(runner_fact tmp)"
ok "the runner container has its limits: 2048 processes and threads, 4 GiB of memory and no swap, 2 GiB of /tmp"

# runner_connects HOST PORT: the exit code of connect_probe (common.sh) in the runner container.
runner_connects() { compose exec -T runner /opt/alyvix/runtime/bin/python -I -c "$connect_probe" "$1" "$2"; }
runner_connects server 7444 || fail "the runner container cannot open a connection to server:7444, so the probe below would prove nothing"
postgres_address=$(docker inspect --format '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$(compose ps --quiet postgres)")
[ -n "$postgres_address" ] || fail "the address of the database container could not be read"
for target in postgres "$postgres_address"; do
    reached=0
    runner_connects "$target" 5432 || reached=$?
    [ "$reached" = 3 ] ||
        fail "the runner container reached the database at $target:5432, or the probe failed (exit code $reached): the database must be on a network of its own (compose.yaml, networks)"
done
ok "the runner container reaches server:7444 and not the database, neither by its name nor at $postgres_address:5432"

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
licensed=yes
if [ -z "$license_bundle" ]; then
    licensed=no
    # The form of a warning of GitHub Actions; elsewhere it is a plain line.
    echo "::warning::No license was given (ALYVIX_CHECK_LICENSE_BUNDLE): the scheduled runs, their measures in the collector and the run with a package from the package index were NOT tried."
else
    wait_for_seat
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
    check_on_nats "$first_run" "its measures reached Telegraf through NATS, one line of version 2 for each, as the API gives them"
fi

# --- 5. A package with compiled code from the package index ---------------------------------

log "a package with compiled code from the package index"
# The run proves an installation only when the runtime of the image cannot import the package.
in_image=$(docker run --rm --entrypoint /opt/alyvix/runtime/bin/python "$runner_image" -I -c \
    'import importlib.util; print(importlib.util.find_spec("msgpack") is not None)') ||
    fail "the runtime of the runner image could not be asked for msgpack"
[ "$in_image" = False ] || fail "the runtime of the runner image has msgpack already (find_spec: $in_image)"
ok "the runtime of the runner image does not have msgpack"

# The steps of docs/packages.md, "What you need" and "Make the list", with uv.
mkdir "$work/allow-list"
(
    cd "$work/allow-list"
    echo 'msgpack==1.1.2' > requirements.in
    python3 -m venv allow-list-tools
    # A fixed version: the license of the check is on this machine while the tool runs.
    allow-list-tools/bin/python -m pip install uv==0.14.0
    allow-list-tools/bin/uv pip compile --python-version 3.12 requirements.in -o requirements.txt
    allow-list-tools/bin/uv pip compile --generate-hashes --python-version 3.12 requirements.txt -o allow-list.txt
)
cat "$work/allow-list/allow-list.txt"
expect 200 PUT "$packages_path" --header 'Content-Type: text/plain' --header 'Accept: text/plain' \
    --data-binary "@$work/allow-list/allow-list.txt" > /dev/null
# One file for each system and version of Python: many hashes, as for every package with
# compiled code.
expect 200 GET "$packages_path" |
    jq --exit-status '.packages == [.packages[] | select(.name == "msgpack" and .version == "1.1.2" and (.hashes | length) > 1)] and (.packages | length) == 1' > /dev/null ||
    fail "the allow list that uv wrote is not msgpack 1.1.2 with the hashes of its files"
ok "the allow list that uv wrote is taken as it is: msgpack 1.1.2 with $(grep --count -- '--hash=sha256:' "$work/allow-list/allow-list.txt") hashes"

# The test case, with the requirements.txt that uv wrote, made by the runtime of the image.
docker run --rm -i --entrypoint /opt/alyvix/runtime/bin/python "$runner_image" -I - "$(cat "$work/allow-list/requirements.txt")" \
    < "$here/check/package-testcase.py" > "$work/compiled_package.alyvix" ||
    fail "the runtime of the runner image did not write the test case"
package_testcase_id=$(expect 201 POST "/alpha/v1/$tenant/testcases?name=compiled_package" \
    --header 'Content-Type: application/vnd.alyvix.testcase+zip' --data-binary "@$work/compiled_package.alyvix" |
    jq --exit-status --raw-output '.id')
ok "test case with a code node that imports msgpack uploaded ($package_testcase_id)"

if [ "$licensed" = yes ]; then
    package_run=$(run_now "$package_testcase_id" 600)
    expect 200 GET "/alpha/v1/$tenant/runs/$package_run" | tee "$work/package-run.json" |
        jq '{id, trigger, exit, runner_id, error_code, error_message}'
    jq --exit-status --argjson runner "$runner_id" '.exit == "ok" and .runner_id == $runner' "$work/package-run.json" > /dev/null ||
        fail "the run of the test case with the package did not end well on $runner_name"
    ok "the run of the test case with the package ended well on $runner_name"
    extension=$(expect 200 GET "/alpha/v1/$tenant/runs/$package_run/values" |
        jq --raw-output '.values[] | select(.kind == "output" and .name == "extension") | .value')
    echo "the compiled module of the run: $extension"
    [[ "$extension" == /var/lib/alyvix-runner/packages/*.so ]] ||
        fail "the code node did not load the compiled module of msgpack from the packages of the runner"
    ok "the code node loaded the compiled module of msgpack from the packages that the runner installed"
    wheel=$(compose exec -T runner find /var/lib/alyvix-runner/packages -path '*/msgpack-1.1.2.dist-info/WHEEL' -exec cat {} +)
    echo "$wheel"
    grep --quiet '^Tag: cp312-cp312-manylinux' <<< "$wheel" || fail "the runner did not install a built file of msgpack for CPython 3.12 on Linux"
    ok "the runner installed the built file of msgpack for CPython 3.12 on Linux, not one of pure Python"
fi

# --- 6. A new master key, and a new server container on the same volumes ---------------------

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
    log "checks passed, without the runs: no license was given"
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
check_on_nats "$second_run" "the second run reached NATS: the certificate and the key of the channel were read with the new master key"

# --- 7. NATS away, and back ------------------------------------------------------------------

log "NATS away, and back"
# From here on a run happens only when it is asked for: the errors of the server can be counted.
switch_schedule false
json 204 PUT "/alpha/v1/$tenant/parameters" '{"parameters": {"base_url": "http://site:8080"}}' > /dev/null
# One slot: this run ends after every scheduled run that was still going.
asked_run=$(run_now "$testcase_id" 600)
check_on_nats "$asked_run" "a run asked with \"run now\" reached NATS"

compose stop nats
nats_stopped_at=$(date --utc +%Y-%m-%dT%H:%M:%SZ)
away_run=$(run_now "$testcase_id" 600)
expect 200 GET "/alpha/v1/$tenant/runs/$away_run" | jq --exit-status '.exit == "ok"' > /dev/null ||
    fail "the run with NATS away did not end well"
ok "with NATS away the run ended well and is stored"
publication_errors() {
    compose logs --no-color --since "$nats_stopped_at" server 2>&1 | grep --fixed-strings 'Unable to publish a run on NATS channel' || true
}
one_publication_error() { [ "$(publication_errors | wc -l)" -eq 1 ]; }
wait_until 90 "the server wrote one error for the run that it could not publish" one_publication_error
publication_errors

compose start nats
wait_until 120 "Telegraf is connected to NATS again" selftest_arrived back
back_run=$(run_now "$testcase_id" 600)
check_on_nats "$back_run" "the next run reached NATS: the server opened a new connection"

one_telegraf_error || {
    telegraf_errors >&2
    fail "Telegraf could not read as line protocol a message that the server sent"
}
received | jq --slurp --exit-status --arg subject "$nats_subject" 'all(.[]; .tags.subject != $subject and .tags.from != "nobody")' > /dev/null ||
    fail "a line arrived on the subject of version 1 of the line protocol, or from the client without a certificate"
ok "Telegraf read every line that the server sent; nothing came on the subject of version 1, nothing from the client without a certificate"

log "all checks passed"
