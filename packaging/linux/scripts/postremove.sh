#!/bin/sh
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# After the files of the package are gone. A removal keeps the configuration, the secrets, the
# license and the logs (/etc/alyvix, /var/lib/alyvix, /var/log/alyvix), and the accounts. Only a
# purge of the deb package deletes the folders; rpm has no purge.
#
# Arguments: deb gives `remove`, `purge`, `upgrade <new version>` and others; rpm gives the
# number of versions left (0 on a removal).
set -eu

case "${1:-}" in
    remove | 0) ;;
    purge)
        rm -rf /etc/alyvix /var/lib/alyvix /var/log/alyvix /var/lib/alyvix-runner
        ;;
    *) exit 0 ;;
esac

if [ -d /run/systemd/system ]; then
    systemctl daemon-reload
fi
