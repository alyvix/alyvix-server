#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# Check of the .deb or the .rpm in a container of one distribution, without a running systemd
# (workflow packages.yml):
#
#  1. The package installs with the package manager of the system, which takes the libraries
#     from the repositories of the system. Files, owners, modes, accounts and folders are the
#     ones of nfpm.yaml, sysusers.d and tmpfiles.d; the executable starts.
#  2. The same package with a higher release installs over it as an upgrade, and keeps what an
#     administrator wrote.
#  3. The removal takes the program away and keeps the configuration and the state; a purge
#     (deb only) takes them away too.
#
# Usage, as root: package.sh PACKAGE UPGRADE_PACKAGE
set -euo pipefail

log() { printf '\n== %s\n' "$*"; }
ok() { printf 'ok      %s\n' "$*"; }
fail() {
    printf 'FAILED  %s\n' "$*" >&2
    exit 1
}

[ "$#" -eq 2 ] || fail "usage: package.sh PACKAGE UPGRADE_PACKAGE"
package=$(realpath "$1")
upgrade=$(realpath "$2")
case "$package" in
    *.deb) format=deb ;;
    *.rpm) format=rpm ;;
    *) fail "not a .deb or an .rpm: $package" ;;
esac
work=$(mktemp -d)
next_step='Next step: run alyvix-server --setup'

# Installs a package file with the package manager of the system; its output is in $work/output.
install_file() {
    if [ "$format" = deb ]; then
        DEBIAN_FRONTEND=noninteractive apt-get install --yes --no-install-recommends "$1" 2>&1 | tee "$work/output"
    else
        dnf install --assumeyes "$1" 2>&1 | tee "$work/output"
    fi
}

installed_version() {
    if [ "$format" = deb ]; then
        dpkg-query --show --showformat='${Version}' alyvix-server
    else
        rpm --query --queryformat '%{VERSION}-%{RELEASE}' alyvix-server
    fi
}

# expect_stat PATH "OWNER:GROUP MODE"
expect_stat() {
    local found
    found=$(stat --format '%U:%G %a' "$1" 2> /dev/null) || fail "$1 is missing"
    [ "$found" = "$2" ] || fail "$1 is $found, not $2"
    ok "$1 is $2"
}

# expect_account NAME: a system account without a login.
expect_account() {
    local entry uid shell
    entry=$(getent passwd "$1") || fail "the account $1 is missing"
    uid=$(cut -d: -f3 <<< "$entry")
    shell=$(cut -d: -f7 <<< "$entry")
    [ "$uid" -lt 1000 ] || fail "the account $1 has the uid $uid, not one of a system account"
    [ "$shell" = /usr/sbin/nologin ] || fail "the account $1 has the shell $shell"
    ok "the account $1 is a system account (uid $uid) without a login"
}

# cmp is not in every base image; cksum is part of coreutils.
same_file() { [ -f "$1" ] && [ "$(cksum < "$1")" = "$(cksum < "$2")" ]; }

expect_gone() {
    [ ! -e "$1" ] && [ ! -L "$1" ] || fail "$1 is still there"
    ok "$1 is gone"
}

# --- 1. First installation ------------------------------------------------------------------

log "system: $(grep '^PRETTY_NAME=' /etc/os-release)"
if [ "$format" = deb ]; then
    apt-get update
fi

log "first installation of $(basename "$package")"
install_file "$package"
grep --quiet --fixed-strings "$next_step" "$work/output" || fail "the first installation did not print the next step"
ok "the first installation printed the next step"

log "files of the package"
expect_stat /usr/lib/alyvix/server/alyvix-server "root:root 755"
[ "$(readlink /usr/bin/alyvix-server)" = /usr/lib/alyvix/server/alyvix-server ] ||
    fail "/usr/bin/alyvix-server does not point to /usr/lib/alyvix/server/alyvix-server"
ok "/usr/bin/alyvix-server points to /usr/lib/alyvix/server/alyvix-server"
expect_stat /usr/lib/alyvix/alyvix_client/alyvix_client.py "root:root 644"
for unit in alyvix-orchestrator alyvix-web-server alyvix-runner; do
    expect_stat "/usr/lib/systemd/system/$unit.service" "root:root 644"
done
expect_stat /usr/lib/sysusers.d/alyvix.conf "root:root 644"
expect_stat /usr/lib/tmpfiles.d/alyvix.conf "root:root 644"
expect_stat /etc/alyvix/certs/alyvix/public.pem "root:root 644"
expect_stat /etc/alyvix/certs/alyvix/signature/public.pem "root:root 644"
expect_stat /usr/share/alyvix/apparmor/alyvix-browsers "root:root 644"

if [ "$format" = deb ]; then
    config_files=$(dpkg-query --show --showformat='${Conffiles}\n' alyvix-server)
else
    config_files=$(rpm --query --configfiles alyvix-server)
fi
for key in /etc/alyvix/certs/alyvix/public.pem /etc/alyvix/certs/alyvix/signature/public.pem; do
    grep --quiet --fixed-strings "$key" <<< "$config_files" || fail "$key is not a configuration file of the package"
    ok "$key is a configuration file of the package"
done

log "accounts and folders made by the installation"
expect_account alyvix-web
expect_account alyvix-runner
expect_stat /etc/alyvix "root:root 755"
expect_stat /var/lib/alyvix "root:root 755"
expect_stat /var/lib/alyvix/secrets "root:root 700"
expect_stat /var/lib/alyvix/certs "root:root 755"
expect_stat /var/lib/alyvix/certs/internal "root:root 755"
expect_stat /var/log/alyvix "root:root 755"
expect_stat /var/log/alyvix/orchestrator "root:root 700"
expect_stat /var/log/alyvix/webserver "alyvix-web:alyvix-web 750"

log "the executable starts"
if ldd /usr/lib/alyvix/server/alyvix-server | grep 'not found'; then
    fail "the executable needs a library that is not installed (above)"
fi
ok "every library of the executable is installed"
/usr/lib/alyvix/server/alyvix-server --help > "$work/help" || fail "alyvix-server --help ended with an error"
grep --quiet -- '--orchestrator' "$work/help" || fail "alyvix-server --help printed no list of options"
ok "alyvix-server --help runs"
first_version=$(installed_version)
program_version=$(alyvix-server --version)
[ "$program_version" = "alyvix-server ${first_version%-*}" ] ||
    fail "the executable says '$program_version', the package is version $first_version"
ok "the executable says the version of the package: $program_version"

# --- 2. Upgrade -----------------------------------------------------------------------------

log "what an administrator writes before the upgrade"
printf '{"check": "written by the administrator"}\n' > /etc/alyvix/config.json
cp /etc/alyvix/config.json "$work/config.json"
echo "# changed by the administrator" >> /etc/alyvix/certs/alyvix/public.pem
cp /etc/alyvix/certs/alyvix/public.pem "$work/public.pem"
web_uid=$(id -u alyvix-web)
ok "config.json written, the license key changed"

log "upgrade to $(basename "$upgrade")"
install_file "$upgrade"
if grep --quiet --fixed-strings "$next_step" "$work/output"; then
    fail "the upgrade printed the next step of a first installation"
fi
ok "the upgrade printed no next step"
upgraded_version=$(installed_version)
[ "$upgraded_version" != "$first_version" ] || fail "the version is still $first_version after the upgrade"
ok "version $first_version became $upgraded_version"
same_file /etc/alyvix/config.json "$work/config.json" || fail "the upgrade changed config.json"
ok "config.json is as the administrator wrote it"
same_file /etc/alyvix/certs/alyvix/public.pem "$work/public.pem" || fail "the upgrade replaced the changed license key"
ok "the changed license key is kept"
[ "$(id -u alyvix-web)" = "$web_uid" ] || fail "the account alyvix-web has another uid after the upgrade"
ok "the account alyvix-web is the same"
expect_stat /usr/lib/alyvix/server/alyvix-server "root:root 755"
alyvix-server --help > /dev/null || fail "alyvix-server --help ended with an error after the upgrade"
ok "alyvix-server --help runs after the upgrade"

# --- 3. Removal -----------------------------------------------------------------------------

log "removal"
if [ "$format" = deb ]; then
    DEBIAN_FRONTEND=noninteractive apt-get remove --yes alyvix-server
else
    dnf remove --assumeyes alyvix-server
fi
expect_gone /usr/bin/alyvix-server
expect_gone /usr/lib/alyvix
expect_gone /usr/lib/systemd/system/alyvix-orchestrator.service
expect_gone /usr/lib/systemd/system/alyvix-web-server.service
expect_gone /usr/lib/systemd/system/alyvix-runner.service
expect_gone /usr/share/alyvix/apparmor/alyvix-browsers
same_file /etc/alyvix/config.json "$work/config.json" || fail "the removal took config.json away"
ok "config.json is kept"
[ -d /var/lib/alyvix/secrets ] || fail "the removal took /var/lib/alyvix/secrets away"
ok "/var/lib/alyvix/secrets is kept"
expect_account alyvix-web

if [ "$format" = deb ]; then
    log "purge"
    DEBIAN_FRONTEND=noninteractive apt-get purge --yes alyvix-server
    expect_gone /etc/alyvix
    expect_gone /var/lib/alyvix
    expect_gone /var/log/alyvix
fi

log "all checks passed"
