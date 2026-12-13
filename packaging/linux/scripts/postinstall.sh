#!/bin/sh
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# After the files of the package are in place, on a first installation and on an upgrade.
# It asks nothing. It creates the accounts and the folders of Alyvix and tells systemd about the
# units. On an upgrade it restarts the services that were running; on a first installation it
# enables nothing (the server cannot start before it has a database) and prints the next step.
#
# Arguments: deb gives `configure <old version>` (no old version on a first installation),
# rpm gives the number of versions installed once this one is (1 on a first installation).
set -eu

NEXT_STEP='Next step: run alyvix-server --setup'

case "${1:-}" in
    configure)
        if [ -n "${2:-}" ]; then action=upgrade; else action=install; fi
        ;;
    1) action=install ;;
    [0-9]*) action=upgrade ;;
    # deb: abort-upgrade, abort-remove and the like put back a state that was already complete.
    *) exit 0 ;;
esac

systemd-sysusers /usr/lib/sysusers.d/alyvix.conf
systemd-tmpfiles --create /usr/lib/tmpfiles.d/alyvix.conf

# Inside a container or a chroot there is no systemd to talk to.
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload
    if [ "$action" = upgrade ]; then
        # Only the units that run: an upgrade starts nothing that was stopped.
        systemctl try-restart alyvix-orchestrator.service alyvix-web-server.service alyvix-runner.service
    fi
fi

if [ "$action" = install ]; then
    echo "$NEXT_STEP"
fi
