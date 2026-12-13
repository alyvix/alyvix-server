# syntax=docker/dockerfile:1
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# Two images from one file, with the same executable:
#   --target server   the orchestrator and the web server, no Python and no browser
#   --target runner   the role `runner`, with the runtime, its browser and a fixed font set
#
# Nothing is compiled here. The build context is a folder prepared beforehand, by
# build-images.sh from images.env or by hand (see docs/containers.md), that holds only:
#   alyvix-server                  the executable: from the .deb package, or built on Ubuntu 24.04
#   entrypoint.sh, runner.json     from this folder
#   certs/                         packaging/certs: the public keys of the license service
#   wheels/alyvix_alpha-*.whl      the runtime for Linux x86-64 (runner only)
# The base image has the C library of Ubuntu 24.04, which is as new as or newer than the one of
# every build of the executable and of the runtime.
#
# Build arguments of the runner (images.env sets them):
#   BROWSERS                 the browsers to install, separated by spaces (default: chromium)
#   EXTRA_PYTHON_PACKAGES    more Python packages for the runtime, as pip writes them

FROM ubuntu:24.04 AS base
# The certificate authorities of outgoing TLS connections, and the libraries the executable is
# linked with: the sound libraries come with the RDP client, libacl sets access lists.
RUN apt-get update \
    && apt-get install --yes --no-install-recommends ca-certificates libasound2t64 libopus0 libacl1 \
    && rm -rf /var/lib/apt/lists/*
COPY --chmod=0755 alyvix-server /usr/lib/alyvix/server/alyvix-server

FROM base AS server
# The account of the web server, and the folders of packaging/linux/tmpfiles.d that become
# volumes: a new named volume takes the owner and the mode of the folder it is mounted on.
RUN useradd --system --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin alyvix-web \
    && install --directory --mode 0755 /etc/alyvix /var/lib/alyvix
COPY --chmod=0755 entrypoint.sh /usr/local/bin/alyvix-entrypoint
# The public keys of the license service. The entry point puts them into the configuration
# volume when it does not have them.
COPY --chmod=0644 certs/alyvix/public.pem /usr/share/alyvix/certs/alyvix/public.pem
COPY --chmod=0644 certs/alyvix/signature/public.pem /usr/share/alyvix/certs/alyvix/signature/public.pem
# 8443: HTTPS of the web server. 7444: the runner endpoint, for the runners only.
EXPOSE 8443 7444
ENTRYPOINT ["/usr/local/bin/alyvix-entrypoint"]

FROM base AS runner
# The browser library takes its binaries from here, for the build below and for the check of
# the sandbox; the runner gives the same folder to each run (`browsers` in runner.json).
ENV PLAYWRIGHT_BROWSERS_PATH=/opt/alyvix/browsers
# Python for the virtual environment of the runtime, the library the driver of the browser
# library needs, and the fonts that pages are drawn with. Only these fonts and the ones the
# browser installer adds are in the image, so a screenshot does not depend on the host.
RUN apt-get update \
    && apt-get install --yes --no-install-recommends python3 python3-venv libatomic1 fontconfig \
        fonts-dejavu-core fonts-liberation fonts-noto-core fonts-noto-color-emoji \
    && rm -rf /var/lib/apt/lists/*
# The runtime in its own environment. The wheel is mounted for this step only: it is in no layer.
RUN --mount=type=bind,source=wheels,target=/wheels \
    python3 -m venv /opt/alyvix/runtime \
    && /opt/alyvix/runtime/bin/python -m pip install --no-cache-dir /wheels/alyvix_alpha-*.whl
# Packages that every test case of this image may import. The list is split into words, never
# matched against file names (set -f).
ARG EXTRA_PYTHON_PACKAGES=""
RUN set -f; if [ -n "$EXTRA_PYTHON_PACKAGES" ]; then \
        /opt/alyvix/runtime/bin/python -m pip install --no-cache-dir $EXTRA_PYTHON_PACKAGES; \
    fi
# The browsers and the system packages they need. Every user may read them; only root may change
# them.
ARG BROWSERS="chromium"
RUN /opt/alyvix/runtime/bin/alyvix browsers install $BROWSERS --with-deps \
    && rm -rf /var/lib/apt/lists/* \
    && chmod -R a+rX,go-w /opt/alyvix
# The account of the runner, and its state folder: key, certificate and Python packages.
RUN useradd --system --uid 10001 --user-group --no-create-home --home-dir /nonexistent \
        --shell /usr/sbin/nologin alyvix-runner \
    && install --directory --owner 10001 --group 10001 --mode 0700 /var/lib/alyvix-runner \
    && install --directory --mode 0755 /etc/alyvix
COPY --chmod=0644 runner.json /etc/alyvix/runner.json
USER 10001:10001
ENTRYPOINT ["/usr/lib/alyvix/server/alyvix-server", "--runner"]
