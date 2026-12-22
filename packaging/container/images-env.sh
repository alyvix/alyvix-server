# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# Reads images.env for build-images.sh and start.sh, which source this file. The file is read as
# KEY=VALUE lines and never run as shell code; every value is checked before it is used, so a
# value can never become a command or an option of one.

fail() {
    printf 'Error: %s\n' "$*" >&2
    exit 1
}

# Every key of images.env, each set as a shell variable of the same name.
IMAGES_ENV_KEYS=(SERVER_PACKAGE SERVER_PACKAGE_SHA256 RUNTIME_WHEEL SERVER_IMAGE RUNNER_IMAGE BROWSERS
    EXTRA_PYTHON_PACKAGES HOST_FILES_DIR MAPPING_FILE JWT_PUBLIC_KEY_FILE RUNNER_MEMORY RUNNER_TENANT RUNNER_NAME
    RUNNER_LOCATION RUNNER_SLOTS)

# Where an administrator finds the checksum of the server package.
SHA256_HELP='Take it from the file SHA256SUMS published next to the package, or compute it on a copy you trust with: sha256sum FILE (Linux) or Get-FileHash -Algorithm SHA256 FILE (Windows).'

# Letters, digits and . _ / + -; "*" and "?" too where a value may match many files.
PATH_PATTERN='^[A-Za-z0-9._/+-]+$'
GLOB_PATTERN='^[A-Za-z0-9._/+*?-]+$'
URL_PATTERN='^https://[A-Za-z0-9._~:/?#@!$&()*+,;=%-]+$'
# A name of Docker, with an optional registry, port and tag; Docker checks the rest.
IMAGE_PATTERN='^[A-Za-z0-9][A-Za-z0-9._/:-]{0,254}$'
# The name or the location of a runner, as runners.json takes them.
LABEL_PATTERN='^[A-Za-z0-9._-]{1,64}$'
# The name of a tenant, without what JSON would have to escape.
TENANT_PATTERN='^[^"\\[:cntrl:]]*$'
# One requirement as pip writes it: a name, extras in [], and versions.
PYTHON_PACKAGE_PATTERN='^[A-Za-z0-9][][A-Za-z0-9._,<>=!~+-]*$'

# read_images_env FILE: sets the variables, or ends the script with what to correct.
read_images_env() {
    local file=$1 line key value number=0
    [ -f "$file" ] || fail "$file is missing. Take it again from packaging/container of the repository alyvix/alyvix-server."
    IMAGES_ENV_DIR=$(cd "$(dirname "$file")" && pwd)
    for key in "${IMAGES_ENV_KEYS[@]}"; do
        unset "$key"
    done
    while IFS= read -r line || [ -n "$line" ]; do
        number=$((number + 1))
        line=${line%$'\r'}
        [[ "$line" =~ ^[[:space:]]*(#|$) ]] && continue
        [[ "$line" =~ ^([A-Z][A-Z0-9_]*)=(.*)$ ]] ||
            fail "$file, line $number: write KEY=VALUE, with no spaces around \"=\"."
        key=${BASH_REMATCH[1]}
        value=${BASH_REMATCH[2]}
        # Spaces at the end of a line are not part of the value.
        value=${value%"${value##*[![:space:]]}"}
        [[ " ${IMAGES_ENV_KEYS[*]} " == *" $key "* ]] ||
            fail "$file, line $number: $key is not a key of images.env. The keys are: ${IMAGES_ENV_KEYS[*]}."
        printf -v "$key" '%s' "$value"
    done < "$file"
    for key in "${IMAGES_ENV_KEYS[@]}"; do
        [ -n "${!key+set}" ] || fail "$file has no line for $key. Take that line again from the images.env of the repository."
    done

    if [[ "$SERVER_PACKAGE" == https://* ]]; then
        [[ "$SERVER_PACKAGE" =~ $URL_PATTERN ]] ||
            fail "SERVER_PACKAGE in $file is not a valid address. Write the https:// address of the .deb, or a file name."
    else
        [[ "$SERVER_PACKAGE" =~ $GLOB_PATTERN ]] ||
            fail "SERVER_PACKAGE in $file must name the .deb of the server, with letters, digits, . _ / + - * ? only."
    fi
    [[ "$SERVER_PACKAGE_SHA256" =~ ^([0-9A-Fa-f]{64})?$ ]] ||
        fail "SERVER_PACKAGE_SHA256 in $file must be empty or the SHA-256 checksum of the server package: 64 hexadecimal digits. $SHA256_HELP"
    [[ "$SERVER_PACKAGE" != https://* || -n "$SERVER_PACKAGE_SHA256" ]] ||
        fail "SERVER_PACKAGE in $file is an https:// address, so SERVER_PACKAGE_SHA256 must hold the SHA-256 checksum of that package. $SHA256_HELP"
    [[ "$RUNTIME_WHEEL" =~ $GLOB_PATTERN ]] ||
        fail "RUNTIME_WHEEL in $file must name the wheel of the runtime, with letters, digits, . _ / + - * ? only."
    for key in SERVER_IMAGE RUNNER_IMAGE; do
        [[ "${!key}" =~ $IMAGE_PATTERN ]] ||
            fail "$key in $file is not an image name. Write a name such as alyvix-server:latest or registry.example.com/alyvix-server:2.9.1."
    done
    [ "$SERVER_IMAGE" != "$RUNNER_IMAGE" ] || fail "SERVER_IMAGE and RUNNER_IMAGE in $file are the same name. Give each image its own name."
    local word words
    read -r -a words <<< "$BROWSERS"
    [[ " ${words[*]} " == *" chromium "* ]] ||
        fail "BROWSERS in $file must hold chromium: the runner checks its browser with it when it starts."
    for word in "${words[@]}"; do
        [[ " chromium firefox webkit " == *" $word "* ]] ||
            fail "BROWSERS in $file holds \"$word\". Write some of: chromium firefox webkit."
    done
    read -r -a words <<< "$EXTRA_PYTHON_PACKAGES"
    for word in "${words[@]}"; do
        [[ "$word" =~ $PYTHON_PACKAGE_PATTERN ]] ||
            fail "EXTRA_PYTHON_PACKAGES in $file holds \"$word\". Write packages as pip does, for example requests==2.32.3, separated by spaces."
    done
    [[ "$HOST_FILES_DIR" =~ $PATH_PATTERN && "$HOST_FILES_DIR" == /?* ]] ||
        fail "HOST_FILES_DIR in $file must be a folder that starts with \"/\" (not \"/\" itself), with letters, digits, . _ / + - only."
    for key in MAPPING_FILE JWT_PUBLIC_KEY_FILE; do
        [[ "${!key}" =~ $PATH_PATTERN ]] ||
            fail "$key in $file must name a file, with letters, digits, . _ / + - only."
    done
    [[ "$RUNNER_MEMORY" =~ ^[1-9][0-9]*[mg]$ ]] ||
        fail "RUNNER_MEMORY in $file must be a number followed by m or g, for example 4g."
    [[ "$RUNNER_TENANT" =~ $TENANT_PATTERN ]] ||
        fail "RUNNER_TENANT in $file must be the name of a tenant, without \" or \\. Leave it empty to declare no runner."
    for key in RUNNER_NAME RUNNER_LOCATION; do
        [[ "${!key}" =~ $LABEL_PATTERN ]] ||
            fail "$key in $file must have 1 to 64 letters, digits, \".\", \"_\" or \"-\"."
    done
    [[ "$RUNNER_SLOTS" =~ ^([1-9]|[1-5][0-9]|6[0-4])$ ]] ||
        fail "RUNNER_SLOTS in $file must be a number from 1 to 64: how many runs the runner executes at the same time."
}

# absolute PATH: PATH as it is when it starts with "/", else taken from the folder of images.env.
absolute() {
    if [[ "$1" == /* ]]; then
        printf '%s\n' "$1"
    else
        printf '%s/%s\n' "$IMAGES_ENV_DIR" "$1"
    fi
}
