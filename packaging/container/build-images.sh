#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# Builds the two images of Alyvix Server from the values of images.env, with no compiler: the
# server comes out of its .deb package, the runtime is a wheel. build-images.ps1 does the same
# on Windows.
#
#   ./build-images.sh
#
# Needs Docker with BuildKit (the default builder since Docker 23), and curl when SERVER_PACKAGE
# is an https:// address. The package is opened in a container of the base image, so the host
# needs no dpkg.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=images-env.sh
source "$here/images-env.sh"
read_images_env "$here/images.env"

# one_file PATTERN WHAT HELP: the one file that PATTERN of images.env names.
one_file() {
    local matches
    mapfile -t matches < <(compgen -G "$(absolute "$1")" || true)
    case ${#matches[@]} in
        1) printf '%s\n' "${matches[0]}" ;;
        0) fail "No file matches $1, $2 in images.env. $3" ;;
        *) fail "More than one file matches $1, $2 in images.env: ${matches[*]}. Keep one, or write its whole name in images.env." ;;
    esac
}

command -v docker > /dev/null ||
    fail "Docker is not installed. Install Docker Engine (https://docs.docker.com/engine/install/) and run this script again."
docker info > /dev/null 2>&1 ||
    fail "Docker does not answer. Start it, or run this script as a user who may use it (root, or a member of the group docker)."

# The wheel is looked for first: nothing is built when it is missing.
wheel=$(one_file "$RUNTIME_WHEEL" "RUNTIME_WHEEL" "Download the artifact wheel-linux-x64 of the workflow \"Wheels\" of the repository alyvix/alyvix and put the .whl next to images.env, or build it (see images.env).")
[[ "$(basename "$wheel")" == alyvix_alpha-*.whl ]] ||
    fail "$wheel is not a wheel of the runtime: its name must start with alyvix_alpha- and end with .whl. Keep the name the wheel was built with."

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
context=$work/context
mkdir -p "$context/wheels" "$context/certs" "$work/package"

# --- The server, out of its package ------------------------------------------------------------

package=$work/alyvix-server.deb
if [[ "$SERVER_PACKAGE" == https://* ]]; then
    command -v curl > /dev/null || fail "curl is missing: install it to download SERVER_PACKAGE, or download the .deb yourself and write its name in images.env."
    echo "== downloading the server package from $SERVER_PACKAGE"
    curl --fail --location --proto '=https' --tlsv1.2 --silent --show-error --output "$package" "$SERVER_PACKAGE" ||
        fail "The server package could not be downloaded from $SERVER_PACKAGE. Check SERVER_PACKAGE in images.env."
else
    local_package=$(one_file "$SERVER_PACKAGE" "SERVER_PACKAGE" "Download the artifact alyvix-server-linux-packages of the workflow \"Linux packages\" of the repository alyvix/alyvix-server (Actions > Linux packages > the last run > Artifacts), unzip it and put the .deb next to images.env.")
    cp "$local_package" "$package"
fi
# The executable of the package runs as root in the server image: take only the package expected.
if [ -n "$SERVER_PACKAGE_SHA256" ]; then
    command -v sha256sum > /dev/null || fail "sha256sum is missing: install coreutils to check SERVER_PACKAGE_SHA256."
    checksum=$(sha256sum "$package")
    [ "${checksum%% *}" = "${SERVER_PACKAGE_SHA256,,}" ] ||
        fail "The server package does not match SERVER_PACKAGE_SHA256 in images.env, so it is not used: it is damaged or not the package expected. Download it again from a source you trust. If the package is right, the checksum in images.env is wrong. $SHA256_HELP"
    echo "== the server package has the checksum of SERVER_PACKAGE_SHA256"
fi

echo "== opening the server package"
# dpkg-deb of the base image writes the files of the package as a tar stream; the tar of the host
# unpacks it as the user of this script.
docker run --rm --interactive --network none ubuntu:24.04 \
    sh -c 'cat > /tmp/package.deb && dpkg-deb --fsys-tarfile /tmp/package.deb' < "$package" |
    tar --extract --directory "$work/package" ||
    fail "The file of SERVER_PACKAGE is not a .deb package. Download it again."
executable=$work/package/usr/lib/alyvix/server/alyvix-server
[ -f "$executable" ] && [ -d "$work/package/etc/alyvix/certs/alyvix" ] ||
    fail "The file of SERVER_PACKAGE is not a package of Alyvix Server: it has no /usr/lib/alyvix/server/alyvix-server. Take the .deb of the workflow \"Linux packages\"."

# --- The build context: only the files that the Dockerfile copies ------------------------------

install --mode 0755 "$executable" "$context/alyvix-server"
cp -R "$work/package/etc/alyvix/certs/alyvix" "$context/certs/alyvix"
cp "$here/entrypoint.sh" "$here/runner.json" "$context/"
cp "$wheel" "$context/wheels/"

# --- The two images ----------------------------------------------------------------------------

# Two plain builds: the second one takes the shared first stage from the cache of the first.
export DOCKER_BUILDKIT=1
echo "== building $SERVER_IMAGE"
docker build --file "$here/Dockerfile" --target server --tag "$SERVER_IMAGE" "$context"
echo "== building $RUNNER_IMAGE (browsers: $BROWSERS)"
docker build --file "$here/Dockerfile" --target runner --tag "$RUNNER_IMAGE" \
    --build-arg "BROWSERS=$BROWSERS" --build-arg "EXTRA_PYTHON_PACKAGES=$EXTRA_PYTHON_PACKAGES" "$context"

echo
echo "Built $SERVER_IMAGE and $RUNNER_IMAGE."
echo "Next, on Linux: sudo $here/start.sh"
