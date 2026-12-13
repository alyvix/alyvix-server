#!/bin/sh
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# Before the files of the package go away. On a removal it stops and disables the services; on an
# upgrade it does nothing, so the services run on until the new version restarts them.
#
# Arguments: deb gives `remove` on a removal and `upgrade <new version>` on an upgrade; rpm gives
# the number of versions left once this one is gone (0 on a removal).
set -eu

case "${1:-}" in
    remove | 0) ;;
    *) exit 0 ;;
esac

set -- alyvix-orchestrator.service alyvix-web-server.service alyvix-runner.service
# A failure here must not block the removal: it is reported and the removal goes on.
if [ -d /run/systemd/system ]; then
    systemctl stop "$@" || echo "Warning: systemd could not stop every Alyvix service." >&2
fi
# Without a running systemd (a container, a chroot) systemctl removes the links by itself.
systemctl disable --quiet "$@" || echo "Warning: systemd could not disable every Alyvix service." >&2
