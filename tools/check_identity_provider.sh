#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# An identity provider that speaks OpenID Connect for the job "Runner service" of the workflow
# Alpha on Linux: Keycloak in a container, over HTTPS, and what the server of the same machine
# does with the tokens that it signs.
#
#   check_identity_provider.sh start WORK  before the web server starts: an authority and a
#                                          certificate for https://localhost:8543; the authority
#                                          goes among the ones that this machine trusts; Keycloak
#                                          starts with the two realms of tools/keycloak and their
#                                          users get a password; WORK/identity-provider.json is
#                                          the member alpha.identity_provider of config.json
#   check_identity_provider.sh check WORK  once check_service_runner.sh prepare has made the
#                                          tenant: the routes of the tenant are asked with the ID
#                                          tokens of the users, as Studio sends them
#
# What `check` asks, with an ID token for each:
#   - an administrator reads and writes; a viewer of the tenant reads and does not write;
#   - an editor of another tenant is refused (403): only an administrator acts on a tenant that
#     its token does not name;
#   - a token for another application of the realm, a token of another realm with the same names,
#     and a token that ended more than a minute ago are not taken (401), nor is any of them by
#     the routes of the previous versions;
#   - after Keycloak gets a new signing key, a token signed with it is taken without a restart.
#
# Every password, key and certificate is made here, for this run only. The realm files hold no
# password. Needs Docker, curl, jq, openssl and sudo.
set -euo pipefail

if [ "$#" -ne 2 ]; then
    echo "usage: check_identity_provider.sh start|check WORK" >&2
    exit 2
fi
step=$1
mkdir -p "$2"
work=$(cd "$2" && pwd)
repository=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
# The tenant of check_service_runner.sh: a group of the realm has its name.
tenant=service-check
# No token of the key file: every request of `check` names its own.
token=none
# shellcheck source=../packaging/container/check/common.sh
source "$repository/packaging/container/check/common.sh"

image=quay.io/keycloak/keycloak:26.8.4
container=alyvix-check-keycloak
address=https://localhost:8543
realm=alyvix-check
client=alyvix-studio
provider="$work/identity-provider"
# The life of a token of the two realms, in seconds (accessTokenLifespan of the realm files).
token_life=10

realms_answer() {
    local name
    if [ "$(docker inspect --format '{{.State.Running}}' "$container" 2> /dev/null)" != true ]; then
        docker logs --tail 40 "$container" >&2 || true
        fail "Keycloak ended"
    fi
    for name in "$realm" another-realm; do
        curl --silent --fail --max-time 5 --cacert "$provider/ca.crt" --output /dev/null \
            "$address/realms/$name/.well-known/openid-configuration" || return 1
    done
}

# The command line of Keycloak for administrators, inside the container.
administer() { docker exec "$container" /opt/keycloak/bin/kcadm.sh "$@"; }
sign_in_as_administrator() {
    administer config credentials --server http://localhost:8080 --realm master --user admin \
        --password "$(cat "$provider/admin-password")" > /dev/null 2>&1 || fail "the administrator of Keycloak could not sign in"
}

start() {
    local pair
    mkdir -p "$provider/tls"
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout "$provider/authority.key" \
        -subj /CN=check-identity-authority -days 2 -out "$provider/ca.crt" 2> /dev/null
    openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout "$provider/tls/server.key" \
        -subj /CN=localhost -out "$provider/server.csr" 2> /dev/null
    openssl x509 -req -in "$provider/server.csr" -CA "$provider/ca.crt" -CAkey "$provider/authority.key" \
        -CAserial "$provider/authority.srl" -CAcreateserial -days 2 \
        -extfile <(printf 'subjectAltName=DNS:localhost,IP:127.0.0.1\nextendedKeyUsage=serverAuth\n') -out "$provider/tls/server.crt" 2> /dev/null
    # Keycloak reads its key as a user of its own.
    chmod 0644 "$provider/tls/server.key"
    # The server reads the keys of the provider over HTTPS with the authorities of the machine.
    sudo install -m 0644 "$provider/ca.crt" /usr/local/share/ca-certificates/alyvix-check-identity.crt
    sudo update-ca-certificates > /dev/null
    ok "an authority that this machine trusts, and a certificate for $address"

    (umask 0077 && printf '%s' "$(random)" > "$provider/admin-password" && printf '%s' "$(random)" > "$provider/user-password")
    # The password of the administrator goes through the environment, not the command line.
    # Keycloak reads a realm from a file with the name of the realm and -realm.json after it.
    KC_BOOTSTRAP_ADMIN_PASSWORD=$(cat "$provider/admin-password") docker run --detach --name "$container" \
        --publish 127.0.0.1:8543:8443 --env KC_BOOTSTRAP_ADMIN_USERNAME=admin --env KC_BOOTSTRAP_ADMIN_PASSWORD \
        --volume "$repository/tools/keycloak/alyvix-check-realm.json:/opt/keycloak/data/import/alyvix-check-realm.json:ro" \
        --volume "$repository/tools/keycloak/another-realm.json:/opt/keycloak/data/import/another-realm-realm.json:ro" \
        --volume "$provider/tls:/tls:ro" "$image" start-dev --import-realm \
        --https-certificate-file=/tls/server.crt --https-certificate-key-file=/tls/server.key > /dev/null
    wait_until 300 "Keycloak answers on $address with its two realms" realms_answer

    sign_in_as_administrator
    for pair in "$realm:ada" "$realm:vera" "$realm:otto" another-realm:ada; do
        administer set-password -r "${pair%%:*}" --username "${pair#*:}" --new-password "$(cat "$provider/user-password")" ||
            fail "the user ${pair#*:} of the realm ${pair%%:*} got no password"
    done
    ok "the users of the two realms have a password made for this run"

    # The roles of the realm and the groups of a user are in its ID token because the client has a
    # mapper for each (tools/keycloak): Keycloak puts neither there by itself.
    cat > "$work/identity-provider.json" <<JSON
{
  "issuer": "$address/realms/$realm",
  "jwks_url": "$address/realms/$realm/protocol/openid-connect/certs",
  "audience": "$client",
  "mapping": {
    "role": {
      "admin": [["\$.alyvix_roles[?(@ == 'alyvix-admin')]"]],
      "editor": [["\$.alyvix_roles[?(@ == 'alyvix-editor')]"]],
      "viewer": [["\$.alyvix_roles[?(@ == 'alyvix-viewer')]"]]
    },
    "tenants": "\$.alyvix_tenants"
  }
}
JSON
    ok "the member alpha.identity_provider of config.json is in $work/identity-provider.json"
}

# id_token REALM CLIENT USER: the ID token that Keycloak gives the user for the client, which is
# what Studio sends to the server.
id_token() {
    curl --silent --fail --max-time 30 --cacert "$provider/ca.crt" "$address/realms/$1/protocol/openid-connect/token" \
        --data grant_type=password --data "client_id=$2" --data "username=$3" --data scope=openid \
        --data-urlencode "password@$provider/user-password" | jq --exit-status --raw-output '.id_token'
}

# status_with TOKEN METHOD PATH [curl options]: the status of the answer to a request with the token.
status_with() {
    local token=$1
    shift
    request "$@"
}

# answers WANTED WHAT TOKEN METHOD PATH [curl options]
answers() {
    local wanted=$1 what=$2 status
    shift 2
    status=$(status_with "$@")
    if [ "$status" != "$wanted" ]; then
        cat "$work/body" >&2 || true
        echo >&2
        fail "$what: $2 $3 answered $status, not $wanted"
    fi
    ok "$what ($wanted)"
}

check() {
    local testcases="/alpha/v1/$tenant/testcases" parameters="/alpha/v1/$tenant/parameters"
    # The parameters as check_service_runner.sh prepare wrote them: nothing changes.
    local write=(--header 'Content-Type: application/json' --data '{"parameters": {"base_url": "http://127.0.0.1:8080"}}')
    local ada vera otto other_application other_realm ended ends_at rotated

    expect 200 GET /alpha/v1/sign-in | tee "$work/sign-in.json"
    echo
    jq --exit-status --arg issuer "$address/realms/$realm" --arg client "$client" \
        '.identity_provider == {issuer: $issuer, client_id: $client}' "$work/sign-in.json" > /dev/null ||
        fail "GET /alpha/v1/sign-in does not name the identity provider of config.json"
    ok "GET /alpha/v1/sign-in names the provider and the client, for Studio"

    ada=$(id_token "$realm" "$client" ada)
    # Kept to the end: by then it has ended, and the minute that the clocks may differ by is over.
    ended=$ada
    ends_at=$((SECONDS + token_life + 60))
    answers 200 "an administrator of the tenant reads its test cases with the ID token of the provider" "$ada" GET "$testcases"
    answers 204 "the administrator writes the parameters of the tenant" "$ada" PUT "$parameters" "${write[@]}"
    answers 401 "the routes of the previous versions do not take the token of the provider" "$ada" GET /v6/super-admin/tenants

    vera=$(id_token "$realm" "$client" vera)
    answers 200 "a viewer of the tenant reads its test cases" "$vera" GET "$testcases"
    answers 403 "the viewer does not write the parameters" "$vera" PUT "$parameters" "${write[@]}"

    otto=$(id_token "$realm" "$client" otto)
    answers 403 "an editor of another tenant is refused" "$otto" GET "$testcases"

    other_application=$(id_token "$realm" another-application ada)
    answers 401 "a token of the same user for another application of the realm is not taken" "$other_application" GET "$testcases"

    other_realm=$(id_token another-realm "$client" ada)
    answers 401 "a token of another realm with the same user, client, role and group is not taken" "$other_realm" GET "$testcases"

    # A new signing key with a higher priority: Keycloak signs with it from now on.
    sign_in_as_administrator
    administer create components -r "$realm" -s name=rsa-check-new -s providerId=rsa-generated \
        -s providerType=org.keycloak.keys.KeyProvider -s 'config.priority=["200"]' -s 'config.keySize=["2048"]' > /dev/null 2>&1 ||
        fail "Keycloak did not make a new signing key"
    rotated=$(id_token "$realm" "$client" ada)
    # The first part of a token names its key.
    [ "${rotated%%.*}" != "${ada%%.*}" ] || fail "Keycloak did not sign with its new key"
    # The server asks the provider for its keys once a minute at most.
    new_key_taken() {
        local fresh
        fresh=$(id_token "$realm" "$client" ada) && [ "$(status_with "$fresh" GET "$testcases")" = 200 ]
    }
    wait_until 150 "after Keycloak got a new signing key, a token signed with it is taken without a restart of the server" new_key_taken

    if [ "$SECONDS" -lt $((ends_at + 5)) ]; then
        sleep $((ends_at + 5 - SECONDS))
    fi
    answers 401 "the first token, which ended more than a minute ago, is not taken any more" "$ended" GET "$testcases"
}

case "$step" in
    start) start ;;
    check) check ;;
    *)
        echo "usage: check_identity_provider.sh start|check WORK" >&2
        exit 2
        ;;
esac
