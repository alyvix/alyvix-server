#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# Starts Alyvix Server with Docker Compose (compose.yaml), from the values of images.env, after
# build-images.sh. Run it as root:
#
#   sudo ./start.sh
#
# The first time it makes the database password (never printed), writes the files of the host
# with their owners and modes, puts mapping.json and the key of the signed tokens into the
# configuration volume, starts PostgreSQL and the server, and prints the next steps. With
# RUNNER_TENANT set in images.env it also makes the enrolment token of the runner (never printed),
# declares the runner in runners.json of the configuration volume, and starts it: the runner
# enrols by itself once a tenant with that name exists. Running it again keeps the password, the
# token and the volumes; it puts the files in again and restarts the server, so that a changed
# mapping.json is read.
#
# It also writes .env next to compose.yaml, so that every `docker compose` command run in this
# folder finds the same files and images.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=images-env.sh
source "$here/images-env.sh"
read_images_env "$here/images.env"

compose() { docker compose --project-directory "$here" --file "$here/compose.yaml" --env-file "$here/.env" "$@"; }

[ "$(id -u)" = 0 ] || fail "Run this script as root: sudo $0. The database password must be a file of root."
command -v docker > /dev/null ||
    fail "Docker is not installed. Install Docker Engine (https://docs.docker.com/engine/install/) and run this script again."
docker compose version > /dev/null 2>&1 ||
    fail "Docker Compose is missing. Install the Compose plugin of Docker (package docker-compose-plugin) and run this script again."
command -v curl > /dev/null || fail "curl is missing: install it, then run this script again."
for image in "$SERVER_IMAGE" "$RUNNER_IMAGE"; do
    docker image inspect "$image" > /dev/null 2>&1 ||
        fail "The image $image does not exist. Build the images first: $here/build-images.sh"
done
mapping=$(absolute "$MAPPING_FILE")
jwt_key=$(absolute "$JWT_PUBLIC_KEY_FILE")
[ -f "$mapping" ] ||
    fail "The role mapping $mapping is missing (MAPPING_FILE in images.env). Write it as the wiki page \"APIs and sign-in\" says: without it every request gets 401."
[ -f "$jwt_key" ] ||
    fail "The public key of the signed tokens $jwt_key is missing (JWT_PUBLIC_KEY_FILE in images.env). Make it as the wiki page \"APIs and sign-in\" says: without it every request gets 401."
grep --quiet 'BEGIN PUBLIC KEY' "$jwt_key" ||
    fail "$jwt_key is not a public key in PEM format (-----BEGIN PUBLIC KEY-----). Give the public key that checks the signed tokens."

# --- The files of the host ---------------------------------------------------------------------

password_file=$HOST_FILES_DIR/db-password
authority_file=$HOST_FILES_DIR/authority.crt
token_file=$HOST_FILES_DIR/runner-token
install --directory --mode 0755 "$HOST_FILES_DIR"
if [ ! -s "$password_file" ]; then
    # A new password would not open a database that was made with another one.
    if docker volume inspect alyvix_pgdata > /dev/null 2>&1; then
        fail "The database already exists, but its password file $password_file is missing or empty. Put the password back into that file, or remove the database with: docker compose down --volumes (this deletes every stored run)."
    fi
    (umask 0077 && head --bytes 24 /dev/urandom | od --address-radix n --format x1 | tr --delete ' \n' > "$password_file")
    echo "Made a new database password in $password_file (only root can read it)."
fi
# The orchestrator reads the password file only when it is root's with mode 0600 or 0400.
chown root:root "$password_file"
chmod 0600 "$password_file"
# Compose mounts the two files of the runner as they are: they must exist, even empty. The
# runner reads them as user 10001.
[ -e "$authority_file" ] || install --mode 0644 /dev/null "$authority_file"
[ -e "$token_file" ] || install --mode 0400 /dev/null "$token_file"
if [ -n "$RUNNER_TENANT" ] && [ ! -s "$token_file" ]; then
    # 32 random bytes in hex, as alyvix-server --new-runner-token makes them. Written in place:
    # Compose mounts the file, not its name.
    head --bytes 32 /dev/urandom | od --address-radix n --format x1 | tr --delete ' \n' > "$token_file"
    echo "Made a new enrolment token for the runner $RUNNER_NAME in $token_file (only the runner reads it)."
fi
chown 10001:10001 "$token_file"
chmod 0400 "$token_file"

cat > "$here/.env" <<ENV
# Written by start.sh from images.env: the files and the images of compose.yaml.
DB_PASSWORD_FILE=$password_file
AUTHORITY_FILE=$authority_file
RUNNER_TOKEN_FILE=$token_file
ALYVIX_SERVER_IMAGE=$SERVER_IMAGE
ALYVIX_RUNNER_IMAGE=$RUNNER_IMAGE
ALYVIX_RUNNER_MEMORY=$RUNNER_MEMORY
ENV

# --- Database and server -----------------------------------------------------------------------

echo "== starting PostgreSQL"
compose up --detach --wait --wait-timeout 180 postgres
# A database made by an earlier compose.yaml has the role of the server as its superuser. The
# question goes over the socket inside the container, which trusts its own users.
superuser=$(compose exec -T postgres psql --username alyvix --dbname postgres --no-psqlrc --tuples-only --no-align \
    --command "SELECT rolsuper FROM pg_roles WHERE rolname = 'alyvix'" < /dev/null) ||
    fail "PostgreSQL could not be asked whether the role alyvix is a superuser. See why with: cd $here && docker compose logs postgres"
[ "$superuser" = f ] ||
    fail "The database was made by an earlier compose.yaml, in which the role alyvix of the server is the superuser of PostgreSQL. Move the data to a database of the current files, as docs/containers.md says in \"A database made by an earlier compose.yaml\" (the runs and the settings are kept), then run this script again."

echo "== putting mapping.json, the key of the signed tokens and runners.json into the configuration volume"
seed=$(mktemp -d)
trap 'rm -rf "$seed"' EXIT
install -D --mode 0644 "$mapping" "$seed/etc/alyvix/mapping.json"
install -D --mode 0644 "$jwt_key" "$seed/etc/alyvix/certs/jwt/public.pem"
if [ -n "$RUNNER_TENANT" ]; then
    # The server accepts only the runners of this file, each by the SHA-256 of its token. The
    # values were checked when images.env was read: none needs escaping in JSON.
    token_sha256=$(tr --delete '[:space:]' < "$token_file" | sha256sum | cut --delimiter ' ' --fields 1)
    printf '{\n  "runners": [\n    {"name": "%s", "tenant": "%s", "location": "%s", "slots": %s, "token_sha256": "%s"}\n  ]\n}\n' \
        "$RUNNER_NAME" "$RUNNER_TENANT" "$RUNNER_LOCATION" "$RUNNER_SLOTS" "$token_sha256" > "$seed/etc/alyvix/runners.json"
    chmod 0644 "$seed/etc/alyvix/runners.json"
fi
# A one-time container on the volumes of the server; the orchestrator sets the owners and the
# modes at its start.
tar --create --file - --directory "$seed" etc |
    compose run --rm --no-deps -T --entrypoint tar server \
        --extract --file - --no-same-owner --no-overwrite-dir --directory /

echo "== starting the server"
# A new container reads the two files again; the license stays, because the host name and the
# volumes are the same.
compose up --detach --wait --no-deps --force-recreate server
answers=no
for _ in $(seq 1 60); do
    if curl --silent --insecure --max-time 5 --output /dev/null https://127.0.0.1:8443/; then
        answers=yes
        break
    fi
    sleep 3
done
[ "$answers" = yes ] ||
    fail "The server does not answer on https://127.0.0.1:8443 after 3 minutes. See why with: cd $here && docker compose logs server"

# The runner trusts the server through the certificate of its internal authority. Written in
# place: Compose mounts the file, not its name.
compose exec -T server cat /var/lib/alyvix/certs/internal/ca.crt > "$authority_file" || true
grep --quiet 'BEGIN CERTIFICATE' "$authority_file" ||
    fail "The certificate of the internal authority could not be copied from the server. See why with: cd $here && docker compose logs server"

# --- The runner of RUNNER_TENANT ----------------------------------------------------------------

if [ -n "$RUNNER_TENANT" ]; then
    echo "== starting the runner"
    compose up --detach runner
    cat <<TEXT

Alyvix Server and its runner $RUNNER_NAME run. The server answers on https://127.0.0.1:8443 (this
machine only). The runner is declared for the tenant "$RUNNER_TENANT", and enrols by itself once a
tenant with that name exists. To create the tenant, with a token of an administrator:
     POST https://127.0.0.1:8443/v6/super-admin/tenants     {"name": "$RUNNER_TENANT"}
See the runner with GET /alpha/v1/super-admin/runners: it is "enrolled", with its connections.
Without a license no scheduled run starts: see the wiki page "Install with containers".
Logs: cd $here && docker compose logs runner
TEXT
    exit 0
fi

cat <<TEXT

Alyvix Server runs. It answers on https://127.0.0.1:8443, on this machine only.
Next steps, in the folder $here
(the wiki page "Install with containers" explains each one):

1. The license. Without it no scheduled run starts.
     docker compose stop server
     docker compose run --rm --no-deps -T server --license-request > license-request.txt
     (send license-request.txt to Alyvix; you get license.txt back)
     docker compose run --rm --no-deps --volume "\$PWD/license.txt:/tmp/license.txt:ro" server --import-license /tmp/license.txt
     docker compose up --detach server

2. The runner. No runner is declared yet: set RUNNER_TENANT in images.env to the name of the
   tenant that the runner serves (and RUNNER_NAME, RUNNER_LOCATION, RUNNER_SLOTS if you want
   other values), then run this script again. It makes the token of the runner, declares the
   runner in runners.json of the server and starts it:
     sudo $here/start.sh

3. The tenant, with a token of an administrator. The runner enrols by itself once it exists:
     POST https://127.0.0.1:8443/v6/super-admin/tenants     {"name": "<the name of RUNNER_TENANT>"}
TEXT
