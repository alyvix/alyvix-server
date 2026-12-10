# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# The executable is built outside (it needs a private crate) and copied in. The base image is
# the system it was built on, so the C library is the same.
FROM ubuntu:24.04
# `ps` for the check, the certificate authorities that outgoing TLS connections need, and the
# sound libraries the executable is linked with.
RUN apt-get update && apt-get install --yes --no-install-recommends procps ca-certificates libasound2t64 libopus0 libacl1 && rm -rf /var/lib/apt/lists/* && useradd --system --no-create-home --shell /usr/sbin/nologin alyvix-web
COPY alyvix-server /usr/lib/alyvix/server/alyvix-server
COPY entrypoint.sh /usr/local/bin/entrypoint.sh
ENTRYPOINT ["bash", "/usr/local/bin/entrypoint.sh"]
