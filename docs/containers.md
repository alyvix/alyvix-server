<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Alyvix Server in containers

Back to the [README](../README.md).

Alyvix Server ships as two container images, built from one file
([packaging/container/Dockerfile](../packaging/container/Dockerfile)) with the same executable:

| Image | Target | What runs in it |
| --- | --- | --- |
| `alyvix-server` | `server` | The orchestrator as root and the web server as `alyvix-web`, two processes of one container, as the two systemd units on a host. No Python and no browser. |
| `alyvix-runner` | `runner` | The role `alyvix-server --runner` as user 10001, the runtime in its own virtual environment, its browser and a fixed font set. |

Two ways to start them:

- **Compose**: [packaging/container/compose.yaml](../packaging/container/compose.yaml), with
  PostgreSQL 18 with TLS, the server and one runner. This is the deployment that the workflow
  `containers.yml` starts and checks end to end. The short way is
  [one file and two commands](#one-file-and-two-commands).
- **Kubernetes**: the Helm chart [packaging/helm/alyvix](../packaging/helm/alyvix/README.md). The
  workflow lints and renders it, and installs it in a cluster of one node made with kind, where a
  runner enrols and runs a test case with the browser.

The rules that stay the same everywhere:

- The database password and the enrolment token of a runner come only from mounted files, never
  from the environment.
- The server drops every capability and adds back only six (see [Capabilities](#capabilities)),
  with `no-new-privileges`.
- A runner is an unprivileged user with no capability and no listening port. It holds no
  database address. In Compose its network does not reach the database; in Kubernetes the
  address of the database goes into the blocked ranges of the runners (see
  [The network of the runners](#the-network-of-the-runners)).
- A runner serves one tenant. Each runner is one entry of `runners.json` on the server, with the
  SHA-256 of its own token, and has its own volume. The server accepts only the declared runners
  (see [docs/alpha.md](alpha.md#runners)); no step in the API makes one.
- The orchestrator never starts a program from a path that a configuration value chooses.

## One file and two commands

An administrator needs no compiler and no source code: the server comes out of its `.deb`
package, and the runtime is a wheel. Everything to choose is in one file,
[packaging/container/images.env](../packaging/container/images.env), with a comment on each
value:

| Value | What it chooses | Used by |
| --- | --- | --- |
| `SERVER_PACKAGE` | The `.deb` of the server: a file (`*` matches any text, so the default takes the one `.deb` next to `images.env`) or an `https://` address | build |
| `SERVER_PACKAGE_SHA256` | The SHA-256 checksum of that package. Needed for an `https://` address, checked when given for a file: the build stops when the package does not match (see [Base images and checksums](#base-images-and-checksums)) | build |
| `RUNTIME_WHEEL` | The wheel of the runtime for Linux x86-64 (`alyvix_alpha-*.whl`) | build |
| `SERVER_IMAGE`, `RUNNER_IMAGE` | The names and tags of the two images | build, start |
| `BROWSERS` | The browsers of the runner image: `chromium` (needed), `firefox`, `webkit` | build |
| `EXTRA_PYTHON_PACKAGES` | More Python packages in the runtime of the runner image, as pip writes them | build |
| `RUNNER_MEMORY` | The memory of the runner container, `4g` by default (see [Limits of a runner](#limits-of-a-runner)) | start |
| `HOST_FILES_DIR` | The folder of the host for the database password, the authority certificate and the token of the runner (default `/srv/alyvix`) | start |
| `RUNNER_TENANT` | The name of the tenant of the runner. Empty (the default): no runner is declared or started | start |
| `RUNNER_NAME`, `RUNNER_LOCATION`, `RUNNER_SLOTS` | The name (default `runner-1`), the location (default `default`) and the slots (default `1`) of the runner in `runners.json` | start |
| `MAPPING_FILE`, `JWT_PUBLIC_KEY_FILE` | The role mapping and the public key of the signed tokens | start |

Until a release is published, the `.deb` is the artifact `alyvix-server-linux-packages` of the
workflow **Linux packages** of this repository, and the wheel is the artifact `wheel-linux-x64` of
the workflow **Wheels** of `alyvix/alyvix` (or `python3 -m pip wheel . --no-deps` in a checkout of
its branch `alpha`). Put both next to `images.env`, then:

```bash
cd packaging/container
./build-images.sh       # on Windows with Docker Desktop: .\build-images.ps1
sudo ./start.sh         # Linux only
```

```mermaid
flowchart LR
    subgraph admin["Administrator"]
        env["images.env"]
        deb["alyvix-server_*.deb"]
        whl["alyvix_alpha-*.whl"]
        keys["mapping.json<br/>jwt-public.pem"]
    end
    subgraph build["build-images.sh / build-images.ps1"]
        open["ubuntu:24.04 container:<br/>dpkg-deb opens the package"]
        context["build context:<br/>executable, license keys,<br/>entrypoint.sh, runner.json, wheel"]
        images["docker build twice:<br/>SERVER_IMAGE, RUNNER_IMAGE"]
    end
    subgraph start["start.sh (root)"]
        files["HOST_FILES_DIR:<br/>db-password (made, root 0600),<br/>authority.crt, runner-token (made, 10001 0400)"]
        declared["runners.json:<br/>RUNNER_NAME, RUNNER_TENANT,<br/>SHA-256 of runner-token"]
        dotenv[".env next to compose.yaml"]
        compose["docker compose:<br/>postgres, server, then runner"]
    end
    env -->|"package, wheel, names, browsers"| build
    deb -->|"read"| open
    open -->|"/usr/lib/alyvix/server/alyvix-server,<br/>/etc/alyvix/certs/alyvix"| context
    whl -->|"copied"| context
    context -->|"build context"| images
    env -->|"folder, files, image names"| start
    keys -->|"tar into the volume alyvix-config"| compose
    env -->|"RUNNER_TENANT and the runner"| declared
    files -->|"token, hashed"| declared
    declared -->|"tar into the volume alyvix-config"| compose
    files -->|"file paths"| dotenv
    dotenv -->|"read by every docker compose command"| compose
    images -->|"image names"| compose
```

_What the two commands do with `images.env`. Nothing in `images.env` is run as a command: both
scripts read it as `KEY=VALUE` lines and check every value before they use it._

**build-images.sh** (and **build-images.ps1**, the same for Windows):

- Looks for the wheel first, so nothing is built when it is missing, then takes the package (or
  downloads it with `curl`, `https` only).
- Opens the package with `dpkg-deb` in a container of `ubuntu:24.04`, the base of both images:
  the host needs only Docker, no `dpkg` and no `ar`.
- Builds the two targets with two plain `docker build` commands rather than `docker buildx bake`:
  a bake file would be one more file to keep in step with `images.env`, and the second build takes
  the shared first stage from the cache of the first one. BuildKit is needed (the default builder
  since Docker 23).
- `BROWSERS` and `EXTRA_PYTHON_PACKAGES` become the build arguments of the same names of the runner
  target.

**start.sh** runs as root, on Linux only: the Compose deployment needs the owners and the modes of
Linux files (a password file of root with mode `0600`, a token file of user 10001), which a
Windows folder shared with Docker Desktop does not keep. That is why there is no `start.ps1`.

1. It checks the images, `mapping.json` and the key, before it changes anything.
2. In `HOST_FILES_DIR` it makes the database password when the file is missing or empty (24
   random bytes as hex; it is never printed), owner root, mode `0600`. It refuses to make a new
   one when the database volume already exists, because the old database would not open with it.
   It creates `authority.crt` empty. With `RUNNER_TENANT` set it fills `runner-token`, when it
   is missing or empty, with 32 random bytes as hex (never printed); it gives the token file to
   user 10001 with mode `0400`. A token that is there is kept.
3. It writes `.env` next to `compose.yaml`, so every `docker compose` command run in that folder
   finds the same files and images.
4. It starts PostgreSQL, and stops when the database was made by an earlier `compose.yaml`
   (see [A database made by an earlier compose.yaml](#a-database-made-by-an-earlier-composeyaml)).
   It puts `mapping.json` and the key into the configuration volume with a
   one-time container, and with `RUNNER_TENANT` set also `runners.json`, which declares the runner
   `RUNNER_NAME` of that tenant with `RUNNER_LOCATION`, `RUNNER_SLOTS` and the SHA-256 of the
   token. Without `RUNNER_TENANT` it leaves `runners.json` of the volume as it is, so that an
   administrator may declare more runners there. It starts (or replaces) the server container and waits for HTTPS on
   `127.0.0.1:8443`. A replaced container keeps its license: the host name and the volumes stay.
5. It copies the certificate of the internal authority into `authority.crt`.
6. With `RUNNER_TENANT` set it starts the runner too, which enrols by itself once a tenant with
   that name exists, and prints how to create the tenant. Otherwise it prints the next steps: the
   license, `RUNNER_TENANT` in `images.env` and `sudo ./start.sh` again, and the tenant.

Running it again is safe: it keeps the password, the token and the volumes, and it puts
`mapping.json`, the key and `runners.json` in again, so a changed mapping or runner is read by the
new server container.

The steps by hand, below, stay valid and show what the scripts do.

## The Compose deployment

```mermaid
flowchart LR
    admin["Administrator (browser or API client)"]
    subgraph host["Host"]
        files["Files of the host:<br/>DB_PASSWORD_FILE<br/>AUTHORITY_FILE<br/>RUNNER_TOKEN_FILE"]
        subgraph database["Network database (internal)"]
            postgres["postgres<br/>PostgreSQL 18, TLS only"]
        end
        subgraph network["Network default"]
            subgraph server["server (alyvix-server image), on both networks"]
                orchestrator["alyvix-server --orchestrator<br/>root, six capabilities"]
                web["alyvix-server --webserver<br/>alyvix-web, no capability"]
            end
            runner["runner (alyvix-runner image)<br/>alyvix-server --runner, user 10001"]
            otel["OpenTelemetry collector<br/>(yours, or the one of the check)"]
        end
        subgraph volumes["Named volumes"]
            config["alyvix-config: /etc/alyvix"]
            state["alyvix-state: /var/lib/alyvix"]
            rstate["runner-state: /var/lib/alyvix-runner"]
            pg["pgtls, pgdata"]
        end
    end

    admin -->|"HTTPS 127.0.0.1:8443"| web
    web -->|"loopback HTTPS 7443, caller checked in /proc"| orchestrator
    orchestrator -->|"TLS, verify-full"| postgres
    web -->|"TLS, verify-full"| postgres
    runner -->|"TLS 1.3 to server:7444, dials out only"| orchestrator
    orchestrator -->|"OTLP/HTTP traces and gauges"| otel
    files -.->|"secrets mounted in /run/secrets"| server
    files -.->|"secrets mounted in /run/secrets"| runner
    config -.-|"runners.json: the runners that the orchestrator accepts"| server
    state -.- server
    rstate -.- runner
    pg -.- postgres
```

_The containers of `compose.yaml`. Only port 8443 of the web server is published, on the loopback
address of the host; the runner endpoint (7444) stays inside the default network, and the
database is on the internal network `database`, which only the server joins besides it. Dotted
lines are mounts._

The service `pg-tls-init` runs once before PostgreSQL: it makes the certificates of the database
with `alyvix-server --db-tls-init`, under the host name `postgres`, and an access file that allows
over the network only the role `alyvix`, only to the databases `alyvix_server` and `postgres`, and
only with TLS (`hostssl alyvix_server,postgres alyvix ... scram-sha-256`, `hostnossl ... reject`).

When the volume `pgdata` is new, the image of PostgreSQL makes the cluster with its bootstrap
superuser `postgres` and runs
[packaging/container/pg-init-role.sh](../packaging/container/pg-init-role.sh): the role `alyvix`
of the server logs in with the password of `DB_PASSWORD_FILE`, is no superuser, creates no
database and no role, and owns the database `alyvix_server`. The superuser then loses its
password: it logs in only on the socket inside the database container
(`docker compose exec postgres psql --username postgres`). The password goes to `psql` through
its environment, never on a command line or into a log.

### A database made by an earlier compose.yaml

Earlier versions of `compose.yaml` made the role `alyvix` the superuser of PostgreSQL, and a
volume `pgdata` keeps its cluster. `start.sh` stops with a message when it finds such a
database. Move the data into a database made by the current files, in `packaging/container`:

```bash
docker compose stop runner server
# Every run and setting of the server, without owners: the restore makes them the role's.
docker compose exec -T postgres pg_dump --username alyvix --format custom --no-owner --no-acl alyvix_server > alyvix_server.dump
docker compose down
docker volume rm alyvix_pgdata alyvix_pgtls
docker compose up --detach --wait postgres
docker compose exec -T postgres pg_restore --username alyvix --dbname alyvix_server --no-owner --no-acl < alyvix_server.dump
sudo ./start.sh
```

`pg_restore` names each statement it could not apply. When it names one, do not run `start.sh`
on the incomplete database: keep `alyvix_server.dump`, which holds every run, and send the
message of `pg_restore` to the support of Alyvix. The dump holds the data of the server in clear
(no secret: those are in the state volume): delete it once the server runs. The volumes of the server and of the runner are not
touched.

## Building the images

Nothing is compiled inside an image. `build-images.sh` takes the executable out of the `.deb`
(built on Enterprise Linux 9, whose C library is older than the one of Ubuntu 24.04, the base of
both images). To build from the sources instead, build the executable and the wheel on Ubuntu
24.04, so that the C and C++ libraries they need are the same, and prepare the build context by
hand:

```bash
# Next to this repository: alyvix-alpha (the runtime) and siwuerthphoenix-timeperiod (see the
# README, "Building").
(cd alyvix-server && cargo build --release --locked)
python3 -m pip wheel ./alyvix-alpha --no-deps --wheel-dir context/wheels

# The build context holds only the files the Dockerfile copies.
install --mode 0755 alyvix-server/target/release/alyvix-server context/alyvix-server
cp alyvix-server/packaging/container/entrypoint.sh alyvix-server/packaging/container/runner.json context/
cp --recursive alyvix-server/packaging/certs context/certs

docker build --file alyvix-server/packaging/container/Dockerfile --target server --tag alyvix-server:latest context
docker build --file alyvix-server/packaging/container/Dockerfile --target runner --tag alyvix-runner:latest context
```

The runner target takes two build arguments: `BROWSERS` (default `chromium`) and
`EXTRA_PYTHON_PACKAGES` (default none), as in `images.env`.

A runner states the browser engines of its image when it connects. A test case whose settings
name another engine (Firefox or WebKit on an image with `BROWSERS=chromium`) gets the warning
`capability_missing` when it is saved with a schedule, and a run of it does not start, with the
message: `No runner of the tenant has the browser Firefox. An administrator can add it to a runner
(the container image is built with the browsers of BROWSERS, for example "chromium firefox"), or
the test case can use another browser: its settings, Browser engine.` Build the image with that
engine in `BROWSERS`, or change the engine of the test case.

- **The private crate `timeperiod` is compiled into the executable on the build machine.** Its
  sources are never part of a build context, of an image layer or of any file of the images.
- The wheel is mounted for one step of the build only (`RUN --mount=type=bind`), so it is in no
  layer. The runtime is installed from it into `/opt/alyvix/runtime`, then
  `alyvix browsers install --with-deps` adds the browser and the system packages it needs, in
  `/opt/alyvix/browsers`. Every user may read `/opt/alyvix`; only root may change it.
- **Fonts.** The runner image has `fonts-dejavu-core`, `fonts-liberation`, `fonts-noto-core` and
  `fonts-noto-color-emoji`, and the fonts that the browser installer adds. A screenshot does not
  depend on the fonts of the host. The versions are the ones of Ubuntu 24.04 on the day of the
  build: they are not pinned.
- Both images use the BuildKit syntax (`COPY --chmod`, `RUN --mount`), which `docker build` uses
  by default.

### Base images and checksums

**The server package.** Its executable runs as root in the server image, so `build-images.sh`
and `build-images.ps1` check it against `SERVER_PACKAGE_SHA256` of `images.env`. The value is
needed when `SERVER_PACKAGE` is an `https://` address, and checked when it is given for a file.
The workflow "Linux packages" writes the file `SHA256SUMS` next to the packages (in the artifact
`alyvix-server-linux-packages`; no release is published yet). Or compute the
value on a copy you trust: `sha256sum alyvix-server_2.9.1-1_amd64.deb` on Linux,
`Get-FileHash -Algorithm SHA256 .\alyvix-server_2.9.1-1_amd64.deb` on Windows. When the package
does not match, the build stops and says so; download the package again, and take the
checksum again from where the package is published.

**The base images stay tags.** `ubuntu:24.04` (both images), `postgres:18.7` (Compose and the
check of the chart), `docker/dockerfile:1` (the syntax line of the Dockerfile) and `almalinux:9`
(the build of the Linux packages) are named by tag, not by digest. A tag moves to the image with
the latest security updates; a digest would keep the old image, with its known faults, until
somebody moves it by hand. To pin them, for a build that must be the same every time, write the
digest after the tag, and change it when the tag moves:

```bash
docker pull ubuntu:24.04 && docker image inspect --format '{{index .RepoDigests 0}}' ubuntu:24.04
# ubuntu@sha256:<64 hexadecimal digits>: write FROM ubuntu:24.04@sha256:<...> in the Dockerfile,
# and image: postgres:18.7@sha256:<...> in compose.yaml, the same way.
```

## Configuration

The server takes its settings from the `ALYVIX_*` variables of `compose.yaml` (see the README,
"Configuration"). The entry point writes a minimal `/etc/alyvix/config.json` at the first start,
with only `server.database.password_file`, because that key is never read from the environment.
The file stays in the configuration volume and the orchestrator may change its owner and mode at
every start, so **do not mount `config.json` read-only**: the orchestrator would log `Unable to
protect` at every start.

The runner takes its settings from `/etc/alyvix/runner.json` of the image
([packaging/container/runner.json](../packaging/container/runner.json)) and
`ALYVIX_RUNNER_ORCHESTRATOR` (the address of the runner endpoint, `server:7444` in Compose). The
keys are described in [docs/alpha.md](alpha.md#on-the-machine-of-the-runner).

`compose.yaml` mounts three files of the host, which you name with variables:

| Variable | File | Owner and mode on the host |
| --- | --- | --- |
| `DB_PASSWORD_FILE` | The password of the database role `alyvix`, which is no superuser. PostgreSQL takes it when it makes its cluster, the orchestrator at every start | root, `0600` or `0400`: the orchestrator refuses any other |
| `AUTHORITY_FILE` | The certificate of the internal authority of the server. Not a secret, but nobody may change it | readable by user 10001 |
| `RUNNER_TOKEN_FILE` | The enrolment token of the runner. The server knows only its SHA-256, from `runners.json` | user 10001, `0400` |

Compose mounts a file of the host as it is: the owner and the mode that the container sees are
those of the host file. Compose refuses to start any service while one of the three variables is
missing, so create the authority file empty before the first start, and fill it in place later (a
bind mount keeps the file, not its name).

Optional variables: `ALYVIX_SERVER_IMAGE` and `ALYVIX_RUNNER_IMAGE` (the images, default
`alyvix-server:latest` and `alyvix-runner:latest`), `ALYVIX_LOG_LEVEL` (default `error`),
`ALYVIX_RUNNER_MEMORY` (the memory of the runner, default `4g`; `start.sh` writes it from
`RUNNER_MEMORY` of `images.env`).

## First start, step by step

Run the commands from `packaging/container`, as root or with `sudo` where a file must belong to
root.

1. **Files.** Write the database password into a file of root with mode `0600`, and the token of
   the runner (32 random bytes as hex, as `alyvix-server --new-runner-token` makes them) into a
   file of user 10001 with mode `0400`; create the authority file empty.

   ```bash
   export DB_PASSWORD_FILE=/srv/alyvix/db-password AUTHORITY_FILE=/srv/alyvix/authority.crt RUNNER_TOKEN_FILE=/srv/alyvix/runner-token
   sudo install -d -m 0755 /srv/alyvix
   openssl rand -hex 24 | sudo install -m 0600 -o root -g root /dev/stdin "$DB_PASSWORD_FILE"
   openssl rand -hex 32 | tr --delete '\n' | sudo install -m 0400 -o 10001 -g 10001 /dev/stdin "$RUNNER_TOKEN_FILE"
   sudo touch "$AUTHORITY_FILE"
   ```

2. **Database.** `docker compose up --detach --wait postgres`.
3. **The key of the signed tokens, the role mapping and the runner.** A new installation has no
   `mapping.json` and no `certs/jwt/public.pem`: until they are given, every request gets 401.
   `runners.json` declares the runner: its name, the name of its tenant (which may be created
   later) and the SHA-256 of its token. Put the three files into the configuration volume with a
   one-time container, before the first start of the server (here they are in
   `seed/etc/alyvix/`):

   ```bash
   sha256=$(sudo cat "$RUNNER_TOKEN_FILE" | sha256sum | cut --delimiter ' ' --fields 1)
   printf '{"runners": [{"name": "runner-1", "tenant": "demo", "slots": 2, "token_sha256": "%s"}]}\n' "$sha256" > seed/etc/alyvix/runners.json
   tar --create --file - --directory seed etc |
       docker compose run --rm --no-deps -T --entrypoint tar server \
           --extract --file - --no-same-owner --no-overwrite-dir --directory /
   ```

4. **Server.** `docker compose up --detach server`. The orchestrator creates the master key, the
   internal authority and the server id at its first start.
5. **License.** See [The license](#the-license). Without a valid license the scheduler starts no
   run.
6. **The authority for the runner.**

   ```bash
   docker compose exec -T server cat /var/lib/alyvix/certs/internal/ca.crt | sudo tee "$AUTHORITY_FILE" > /dev/null
   ```

7. **Runner.** `docker compose up --detach runner`. While its tenant does not exist the
   orchestrator answers its enrolment with `enrolment_waiting`, and the runner tries again by
   itself, with a pause of at most 30 seconds, and says why in its log once.
8. **Tenant.** In the API, as an administrator: create the tenant `demo`
   (`POST /v6/super-admin/tenants`) and its channels. The orchestrator reads `runners.json`
   every 15 seconds and registers the runner for the tenant; the runner enrols with its token,
   keeps its key and its certificate in its volume, and connects one time for each slot.
   `GET /alpha/v1/super-admin/runners` shows it as `enrolled`, with `open_connections`. A runner
   that cannot reach the server yet, or whose token is not declared yet, tries again by itself;
   one whose token was used ends, and the restart policy starts it again.

```mermaid
sequenceDiagram
    participant A as Administrator
    participant W as Web server (server container)
    participant O as Orchestrator (server container)
    participant R as Runner container
    participant C as Runtime and browser (runner container)
    participant T as OpenTelemetry collector
    participant F as runners.json (alyvix-config volume)
    A->>R: token file (user 10001, mode 0400) and authority file
    A->>F: name, tenant name, slots, SHA-256 of the token (start.sh with RUNNER_TENANT)
    O->>F: read at the start and every 15 seconds
    A->>R: docker compose up runner
    R->>O: TLS 1.3 to server:7444 without a certificate, enrol (token, certificate request)
    O-->>R: enrolment_waiting while the tenant does not exist: the runner tries again
    A->>W: POST /v6/super-admin/tenants (the name of runners.json)
    O->>O: next read of runners.json: the runner is registered for the tenant
    R->>O: enrol again (token, certificate request)
    O-->>R: enrolled (client certificate, 30 days), kept in /var/lib/alyvix-runner
    R->>C: alyvix browsers check, once when the runner starts
    R->>O: TLS 1.3 with the client certificate, hello (versions, capabilities, browser_sandbox)
    O-->>R: welcome (name, slots, heartbeat), then prepare for each package list of the tenant
    A->>W: POST /alpha/v1/{tenant}/schedules
    Note over O: the scheduler finds the run due, the license gives a seat
    O->>R: start (time limit), then the test case file
    R->>C: a new folder in /tmp, alyvix session --stdio in it
    C->>C: the browser starts with its sandbox under runner-seccomp.json
    O->>C: the session of the run, relayed by the runner
    C-->>O: answers and events, relayed by the runner
    R-->>O: the report file
    O->>O: stores the run in PostgreSQL
    O->>T: trace of the run and gauge alyvix.measure.duration (OTLP/HTTP)
```

_The enrolment of the runner container and one scheduled run on it. The runner is declared before
its tenant exists and waits for it; no step in the API makes the runner. The messages between the
orchestrator and the runner are described in [docs/alpha.md](alpha.md#runners)._

## Volumes and what to protect

| Volume | Path | What it holds | Protect |
| --- | --- | --- | --- |
| `alyvix-state` | `/var/lib/alyvix` | `secrets/master.key` (**the raw master key**: on Linux there is no protection bound to the machine), the secrets store, the license and its local key, the internal authority | **The most sensitive volume.** Whoever reads it can decrypt every secret of the server. Restrict access to it and to its backups; export the secrets as well (below). |
| `alyvix-config` | `/etc/alyvix` | `config.json` (no password), `mapping.json`, `runners.json`, the JWT key, `server_id` | Back it up: the license is bound to `server_id`. Whoever can change `runners.json` decides which runners get the runs of a tenant. |
| `runner-state` | `/var/lib/alyvix-runner` | `identity.json` (the key and the certificate of the runner), the Python packages of the test cases | Whoever holds the key can connect as that runner and receive the runs of its tenant. If it is lost or in doubt, revoke the runner (take it out of `runners.json`, or `DELETE` it in the API), or give it a new token. |
| `pgdata` | `/var/lib/postgresql` | The database | Database backups as usual. |
| `pgtls` | `/pgtls` | The key and the certificates of PostgreSQL, `pg_hba.conf` | Read-only for the server. |

The master key file belongs to root with mode `0600`, and the orchestrator sets this again at every
start. The secrets store can be exported to a file encrypted with a passphrase
(`--export-secrets`, see [SECURITY.md](../SECURITY.md#15-disaster-recovery)).

## Capabilities

**Server.** `cap_drop: [ALL]`, then only:

| Capability | Why |
| --- | --- |
| `SYS_PTRACE` | The orchestrator finds which process is on the other end of a loopback connection through `/proc/<pid>/fd` and `/proc/<pid>/exe`. For a process of another user (the web server) the kernel allows that only with this capability. Without it, the web server gets 403 for every request. |
| `CHOWN`, `FOWNER`, `DAC_OVERRIDE` | The orchestrator sets the owner and the mode of the files of both services. |
| `SETUID`, `SETGID` | The entry point starts the web server as `alyvix-web`. |

With `no-new-privileges`, and the container has its own process namespace: never start it with
`pid: host`, because `SYS_PTRACE` would then reach the processes of the host. The web server holds
no capability at all: the change of user drops them, and `setpriv --no-new-privs` keeps it that way.

**Runner.** User 10001, `cap_drop: [ALL]` and nothing added, `no-new-privileges`, a read-only root
file system, `/tmp` as a `tmpfs` for the folders of the runs. It has no listening port and holds
no database address: it dials the runner endpoint of the server, and the pages of the test cases.

## Limits of a runner

The code of a test case runs in a runner and is not trusted. One run must not take the memory,
the processes or the disk of the machine. The limits hold for the whole runner (all its slots
together), because the runner gives each run a process group, not a container of its own.

| Limit | Compose (`compose.yaml`) | Helm chart (`values.yaml`) | Linux service (`alyvix-runner.service`) |
| --- | --- | --- | --- |
| Memory | `mem_limit`, 4 GiB (`RUNNER_MEMORY` of `images.env`) | `runner.resources.limits.memory`, 4 GiB; request 1 GiB | `MemoryMax=4G` |
| Swap | none (`memswap_limit` equal to the memory) | none (Kubernetes gives no swap by default) | `MemorySwapMax=0` |
| Processes and threads | `pids_limit: 2048` | the `podPidsLimit` of the kubelet (a setting of the cluster) | `TasksMax=2048` |
| CPU | none | `runner.resources.limits.cpu`, 4; request 0.5 | none |
| `/tmp` (the folders of the runs) | 2 GiB `tmpfs`, counted in the memory | `runner.tmpSize`, 2 GiB | the private `/tmp` of the service, on the disk of the machine |

**How the defaults were chosen.** One slot runs Chromium and the runtime: about 1 GiB at most for
an ordinary web page, and about 300 processes and threads. 4 GiB holds three slots with the
shared memory of the browsers and some files in `/tmp`; 2048 tasks hold about six slots and still
stop a process that forks without end. Without swap, a run that takes too much memory ends at once
instead of making every other run slow.

**How to raise them.** A runner with more slots, or with heavy pages, needs more: count about
1 GiB for each slot.

- Compose: `RUNNER_MEMORY=8g` in `images.env`, then `sudo ./start.sh`. For more processes or a
  larger `/tmp`, change `pids_limit` or the `size` of `/tmp` in `compose.yaml`.
- Helm: `runner.resources.limits.memory`, `runner.tmpSize` and `runner.shmSize` in your values.
- Linux service: `sudo systemctl edit alyvix-runner`, then for example `[Service]`,
  `MemoryMax=8G` and `TasksMax=4096`, and `sudo systemctl restart alyvix-runner`.

**What a user sees.** When the memory is full, the kernel ends the largest process of the runner,
which is nearly always the browser of one run: that run fails, the other runs go on (the unit
sets `OOMPolicy=continue` so that systemd does not stop the whole runner for it). If the kernel
ends the runner itself, the container or the unit starts it again, and the runs it had are stored as failed with the code `runner_lost`. When the processes are at
the limit, a new process or thread cannot start and the run that asks for it fails. When `/tmp`
is full, the run that writes fails with "No space left on device" in its log; in Kubernetes the
kubelet evicts a runner pod whose `/tmp` grows over `runner.tmpSize`, so all its runs end with
`runner_lost` and the Deployment starts a new pod. A run that fails
for one of these reasons again and again is the sign to raise the limit.

## The network of the runners

The code of a test case runs in a runner and is not trusted. A runner must reach the runner
endpoint of the server and the applications under test, and nothing that would give it more.

```mermaid
flowchart LR
    subgraph defaultnet["Network default"]
        runner["runner"]
        server["server<br/>(on both networks)"]
    end
    subgraph database["Network database, internal"]
        postgres["postgres"]
    end
    apps["Applications under test,<br/>the internet"]
    runner -->|"TLS to server:7444"| server
    server -->|"TLS to postgres:5432"| postgres
    runner -->|"through the host"| apps
    runner -. "no route: not on the network" .-> postgres
```

_Compose. PostgreSQL is only on the internal network `database`, which the server joins besides
the default network; the runner, and every other service, is only on the default network, so it
neither resolves the name `postgres` nor reaches its address. The check of the workflow tries
both._

```mermaid
flowchart LR
    subgraph cluster["Cluster"]
        runners["Runner pods of the release"]
        server["Server pod"]
        other["Other pods"]
        dns["DNS"]
    end
    apps["Applications under test,<br/>the database if not blocked"]
    blocked["runnerBlockedRanges<br/>default 169.254.0.0/16, fd00:ec2::/32"]
    runners -->|"TCP 7444, Service release-server-runners"| server
    runners -->|"port 53"| dns
    runners -->|"any other address"| apps
    runners -. "refused by the NetworkPolicy" .-> blocked
    other -->|"TCP 8443, Service release-server"| server
    other -. "refused: TCP 7444" .-> server
    other -. "refused: every port" .-> runners
```

_The Helm chart, with `networkPolicy.enabled` (the default). The server takes HTTPS from
anywhere and the runner endpoint only from the runner pods of the release. The runner endpoint
has a Service of its own, always `ClusterIP`, so a `LoadBalancer` or a `NodePort` for HTTPS
(`server.service.type`) does not publish it outside the cluster. The server's own traffic out
(database, NATS, OpenTelemetry, identity provider) is not limited. A runner pod takes nothing
in, and goes out to DNS, to the runner endpoint and to every address but the blocked ranges.
The check of the workflow tries, from a pod that is not a runner, that HTTPS answers and the
runner endpoint does not._

**Kubernetes.** The policies work only with a network plugin that enforces NetworkPolicies
(Calico, Cilium and most others do; kind does from v0.24). The default blocked ranges are the
link-local ones, where the metadata service of a cloud node gives the credentials of the node
(`169.254.169.254`, and `fd00:ec2::254` on AWS). Private ranges are not blocked, because the
applications under test are often there. Add to `networkPolicy.runnerBlockedRanges` the ranges of
the pods and of the Services of the cluster and the address of the database, unless a test case
must reach one of them: a runner still reaches DNS and the runner endpoint, which have rules of
their own.

**Docker host.** Compose cannot block an address outside its networks: a runner container
reaches everything the host reaches, the metadata service of a cloud machine included. On a
cloud machine, close it for the containers on the host: drop what the containers send to it in
the chain `DOCKER-USER` of the firewall, which Docker keeps for the rules of the administrator
(`iptables -I DOCKER-USER -d 169.254.169.254 -j DROP`, and the same with `ip6tables` for
`fd00:ec2::254`; make the rule permanent with the firewall tools of the host), or make the
metadata service answer only on the host itself (on AWS: tokens required and a hop limit of 1,
which a container behind the bridge of Docker does not reach). The server does not use the
metadata service either.

## The browser sandbox and the system call filter

The browser of a run protects itself with a sandbox: it puts its renderer processes into a new
user namespace and moves them into an empty folder there. For that it needs the system calls
`clone` and `unshare` with namespace flags, `setns` and `chroot`.

The default filter of Docker allows these calls only to a container that holds `CAP_SYS_ADMIN`
(`chroot` with `CAP_SYS_CHROOT`). The runner holds no capability, so under that filter the sandbox
cannot start; the runtime then starts the browser without it and logs a warning. Giving the
container `CAP_SYS_ADMIN` would be far worse than a missing sandbox.

So the runner uses its own filter,
[packaging/container/runner-seccomp.json](../packaging/container/runner-seccomp.json): the default
filter of Docker (`profiles/seccomp/default.json` of `github.com/moby/profiles`, commit
`9ee3204f0d0cfa19ca2c6a7b0fcf5a2b353954ae`) with one rule added at the top, which allows
`chroot`, `clone`, `setns` and `unshare` without a capability. Everything else is as in the
default filter. The rule holds for every process of the container, not only for the browser: the
code of a test case may create user and network namespaces too. Inside its own user namespace a
process holds every capability, though only over what that namespace owns: it gets no right on
the files, the processes or the network of the host, and `no-new-privileges` still holds. What is
given up is kernel surface: in such a namespace the code reaches parts of the kernel (for example
the configuration of network interfaces, packet filters and mounts of its own) that the default
filter of Docker keeps away from an unprivileged container, and a fault in one of those parts
of the kernel can be used to break out of the container. This is accepted because a browser
without its sandbox is the larger danger: every page that a test case opens is then one fault of
the browser away from the account of the runner. Keep the kernel of the hosts of the runners up to date; where
that is not enough, run the runners without the filter (the browser then starts without its
sandbox) or on a host of their own.

On an Ubuntu host from 23.10 on, AppArmor also restricts unprivileged user namespaces
(`kernel.apparmor_restrict_unprivileged_userns = 1`) to programs under a profile that allows them.
A container of Docker runs under the default AppArmor profile of Docker: on the Ubuntu 24.04
machines of the workflow the sandbox starts with the filter of the runner and does not start with
the default filter of Docker. A container that runs without AppArmor, as the pods of kind do, gets
no user namespace there, and the warning of the runner names the setting (wiki page "Install with
containers", section "The sandbox of the browser and AppArmor").

**What a runner says.** A runner checks once, when it starts, whether the browser starts with its
sandbox (`alyvix browsers check`, the same start as a run). It writes a warning when the browser
starts only without it, and says the result in every `hello`: the registry keeps it as
`browser_sandbox`, which `GET /alpha/v1/super-admin/runners` shows (`true`; `false` for a browser
without its sandbox; `null` when the browser does not start or the runtime is missing), and the
orchestrator writes a warning when a runner connects with `false`. A runner container that says
`false` was started without `runner-seccomp.json`, or on a host whose AppArmor stops the user
namespaces: start it again with the filter of the runner.

When the filter is updated, take the new default filter of Docker and add the same rule again.

## The license

A run on a runner needs a seat of the license. The license is valid only on the installation it was
made for: it is bound to

- the **host name** of the server container (`hostname: alyvix-server` in `compose.yaml`,
  `server.hostname` in the chart),
- the **server id** in `/etc/alyvix/server_id` (configuration volume),
- the **local key** in `/var/lib/alyvix/certs/local` (state volume).

Keep the three for the life of the installation. A new container on the same volumes with the same
host name keeps the license; the check of the workflow tries this.

The server also needs the two public keys of the license service in
`/etc/alyvix/certs/alyvix/` (`public.pem` encrypts the request, `signature/public.pem` checks the
signature of a license). The image holds them (`packaging/certs` in the repository), and the
entry point puts them into the configuration volume when it does not have them. They are public
keys: they make no license.

To ask for a license, stop the server and use one-time containers (see the next section):
`docker compose run --rm --no-deps server --license-request` prints the request, and
`--import-license FILE` installs the answer (the file must be mounted into the one-time container,
for example with `--volume ./license.txt:/tmp/license.txt:ro`). These two commands in a container
are not tried by the workflow: it uses a prepared license (below).

**The license of the check.** The check needs a license that gives at least one seat. The workflow
takes it from the secret `ALYVIX_CHECK_LICENSE_BUNDLE`: the base64 text of a `.tar.gz` with these
files of an installation whose host name was `alyvix-server`:

```text
etc/alyvix/server_id
var/lib/alyvix/certs/local/private.key
var/lib/alyvix/certs/local/public.pem
var/lib/alyvix/license/license.txt
```

The check puts them into the volumes before the first start of the server. Without the secret the
check leaves out the scheduled runs and what follows from them, and says so with a warning: the
schedule is still saved, and the rest is checked.

## One-time commands

The admin commands that need the volumes of the server (`--new-master-key`, `--import-secrets`,
`--export-secrets`, `--license-request`, `--migrate-legacy`) run in a one-time container on the
same volumes:

```bash
docker compose stop server
docker compose run --rm --no-deps server --new-master-key
docker compose up --detach server
```

**Stop the server first.** A command such as `--new-master-key` refuses to run while the
orchestrator runs, but it looks for it on the loopback address of its own container, which is not
the one of the server container: it cannot see the running server, and only the order of the
commands above protects the store. The commands that ask for a passphrase (`--export-secrets`,
`--import-secrets`) need a terminal: leave out `-T`, and mount the export file into the container.

## Kubernetes

The chart [packaging/helm/alyvix](../packaging/helm/alyvix/README.md) applies the same rules. It
takes a list of runners and makes one workload with one replica and one volume for each, because
each runner has its own token and its own key. The password Secret is mounted with
`defaultMode: 0400` and the server pod has no `fsGroup`, so the file belongs to root as the
orchestrator asks. No value of the chart holds a secret, only names of existing Secrets and
ConfigMaps. The chart makes the token Secret of each runner itself (read back with `lookup` at
every upgrade, so the token is kept) and a Secret with `runners.json`, which declares the runners
of the list with the SHA-256 of their tokens. `mapping.json` and the key of the signed tokens come
from the ConfigMap of `server.jwtConfigMap`; an init container copies them and `runners.json` into
the configuration volume at every start of the server pod, because the orchestrator sets the owner
and the mode of these files and a mounted ConfigMap or Secret is read-only. The container
`runners-file` of the server pod copies `runners.json` again whenever the Secret of the chart changes, so a new list of runners does not start the server again. The filter of the runners must be copied to the nodes. NetworkPolicies
limit the network of the runner pods and of the runner endpoint (see
[The network of the runners](#the-network-of-the-runners)).

## What the workflow checks

The workflow [containers.yml](../.github/workflows/containers.yml) builds the executable and the
wheel on Ubuntu 24.04, packs the executable into its `.deb` with `nfpm`, puts the `.deb` and the
wheel next to `images.env`, and builds both images with `build-images.sh` from `images.env` as it
is in the repository. Then it runs
[packaging/container/check/check.sh](../packaging/container/check/check.sh) against
`compose.yaml` plus [check/compose.check.yaml](../packaging/container/check/compose.check.yaml),
which adds a static page and an OpenTelemetry collector that writes what it receives to a file,
and [check/compose.nats.yaml](../packaging/container/check/compose.nats.yaml), which adds a NATS
server that asks every client for a certificate and a Telegraf that reads the subjects of the
NATS channel as InfluxDB line protocol,
and then [check/first-start.sh](../packaging/container/check/first-start.sh), which starts the
deployment again from nothing with `start.sh`, as an administrator does. Every password, key and
token of the checks is made at run time. It also runs `helm lint` and `helm template` on the
chart, and the job "Helm chart in a cluster" runs
[check/kubernetes.sh](../packaging/container/check/kubernetes.sh) with the same images: in a
cluster of one node made with kind it installs PostgreSQL with TLS and the chart with the commands
of the wiki page "Install with containers", imports the license, adds one runner to the list of
the chart and runs a test case with the browser on it. The nodes of kind are containers, so their pods run without AppArmor;
on the Ubuntu 24.04 machine of the job, where `kernel.apparmor_restrict_unprivileged_userns` is 1,
the browser of such a pod gets no user namespace and starts only without its sandbox. The script
therefore sets that kernel setting to 0 on the machine before it makes the cluster, and then
requires the sandbox. What real nodes need is on the wiki page "Install with containers",
section "The sandbox of the browser and AppArmor"; AppArmor profiles on Kubernetes nodes are not
tried.

| Point | State |
| --- | --- |
| The images built by `build-images.sh` from `images.env` as it is in the repository, with the server taken out of a `.deb` | Tried |
| `start.sh` from `images.env`: PostgreSQL and the server start; the database password is made, root `0600`, and is not in the output; without `RUNNER_TENANT` no runner starts and the next steps say to set it | Tried |
| `start.sh` puts `mapping.json` and the key into the configuration volume: a token signed with that key is accepted | Tried |
| `start.sh` run again with `RUNNER_TENANT`: the token is made (user 10001, `0400`, 64 characters, not in the output), `runners.json` declares the runner with its SHA-256, the runner waits while its tenant does not exist and enrols and connects once it is created; a third run keeps the token | Tried |
| `build-images.ps1` on Windows with Docker Desktop | **Not tried** |
| `SERVER_PACKAGE` as an `https://` address | **Not tried**: no release is published yet (an address without `SERVER_PACKAGE_SHA256` is refused before any download: tried) |
| `SERVER_PACKAGE_SHA256`: a package with a wrong checksum is refused, the right checksum builds | Tried with `build-images.sh`; `build-images.ps1` **not tried** |
| The `.deb` of the workflow "Linux packages" (built on Enterprise Linux 9) in the images | **Not tried**: the workflow packs the executable it built on Ubuntu 24.04 |
| The wheel of the workflow "Wheels" of `alyvix/alyvix` (manylinux) in the runner image | **Not tried**: the workflow builds the wheel on Ubuntu 24.04 |
| `BROWSERS` other than `chromium`, and `EXTRA_PYTHON_PACKAGES` | **Not tried** |
| PostgreSQL 18 with TLS only; the server connects to it with `password_file` | Tried |
| The role `alyvix` of the server is no superuser, creates no database and no role, and owns `alyvix_server`; the superuser `postgres` is refused over the network by the access file | Tried (in the cluster of kind too: the role is no superuser) |
| `start.sh` on a database made by an earlier `compose.yaml` stops with the steps of [A database made by an earlier compose.yaml](#a-database-made-by-an-earlier-composeyaml), and those steps | **Not tried** |
| The orchestrator runs as root, the web server as `alyvix-web` with no capability | Tried |
| The server container: every capability dropped but six, `no-new-privileges`, its own process namespace | Tried |
| The password file is root's with mode `0600`; `config.json` holds no password | Tried |
| `/var/lib/alyvix` holds the raw master key (`secrets/master.key`, root `0600`): the volume to protect | Tried |
| An administrator token made from a key and a mapping given at run time; tenant, OpenTelemetry channel, secret and test case created in the API; the runner declared in `runners.json` before its tenant exists, and registered by the server once it does | Tried |
| The allow list of the Python packages of the tenant is sent and read back as a requirements file with hashes, with the `curl` options of [docs/packages.md](packages.md), and comes back the same; it is read as JSON too, and a list with a wrong line is refused with the number of the line; the empty list is put back after | Tried |
| The runner enrols with its token and connects; it reports its runtime, the capability `browser`, the browser engine `browser:chromium`, and a browser that starts with its sandbox (`browser_sandbox`) | Tried |
| The runner runs as 10001 with no capability, `no-new-privileges`, a system call filter, a read-only root, no listening port; its key is in its volume, mode `0600` | Tried |
| The runner container reaches `server:7444` and not the database, neither by the name `postgres` nor at the address of its container | Tried |
| The runner container has its limits: 2048 processes, 4 GiB of memory, no swap, a `/tmp` of 2 GiB | Tried (the settings; a run that reaches a limit is not tried) |
| The wheel built on Ubuntu 24.04 loads its native module in the image | Tried |
| The browser starts with its sandbox under `runner-seccomp.json` | Tried (the result under the default filter of Docker is printed as a note) |
| A schedule runs the test case on the runner container; the page is inside the Compose network | Tried, when the license secret is given |
| The trace of the run and the gauge of its measure reach the collector | Tried, when the license secret is given |
| The NATS channel of the tenant is created in the API with a certificate for the client; the NATS server of the check (NATS 2.15) refuses a client without a certificate | Tried |
| The lines of version 2 of a run reach that NATS server, and Telegraf 1.41 reads each of them as InfluxDB line protocol: one line for each measure, with the name, the status, the duration and the thresholds that the API gives, on the subject `<subject>.v2`, with a time inside the run; nothing arrives on the subject of version 1 | Tried, when the license secret is given |
| With NATS stopped a run ends well and is stored, and the server writes one error for it; when NATS is back, the next run reaches it | Tried, when the license secret is given |
| The lines of version 1, of the test cases of the previous versions, on a NATS server | Not tried here: the check runs no such test case. A test of the workflow "Alpha" sends them through a NATS server with TLS, on Linux and on Windows |
| A NATS cluster, and NATS accounts with permissions on the subjects | **Not tried** |
| A package with compiled code that the runtime of the runner image does not have (`msgpack`) goes on the allow list as `uv pip compile --generate-hashes` writes it from the public package index, with the commands of [docs/packages.md](packages.md); a test case whose code node imports it is uploaded | Tried |
| That test case runs once on the runner container ("run now"): the runner installs the built file for CPython 3.12 on Linux from the public index by its hashes, and the code node loads the compiled module from the packages of the runner | Tried, when the license secret is given |
| The license depends on the host name and on `server_id`: a new container on the same volumes keeps the same server id, host name and license | Tried (the license part when the secret is given) |
| `--new-master-key` with `password_file`, in a one-time container on the volumes of the stopped server; the runs after it read their secrets, and the certificate and the key of the NATS channel | Tried |
| The runner connects again with its certificate after the server is replaced | Tried |
| `--import-secrets` and `--export-secrets` in a one-time container | **Not tried**: they need a terminal for the passphrase |
| `--license-request` and `--import-license` in a one-time container | **Not tried** |
| `--migrate-legacy` with `password_file` | **Not tried** |
| A read-only mount of `config.json` | **Not tried**, avoided by design: the entry point writes the file into the configuration volume |
| Docker secrets other than a file of the host (Swarm, external secrets) | **Not tried** |
| The Helm chart in a cluster of one node made with kind, with the commands of the wiki: password Secret `0400` with no `fsGroup`, the init container that copies `mapping.json` and the key, `--license-request` and `--import-license` in the server pod, the runner with the filter on the node enrols, connects and runs a test case with the browser | Tried |
| The chart makes the token Secret of the runner and `runners.json` of the server with its SHA-256, which reaches the running server pod without a new start; a second `helm upgrade` with the same list keeps the token | Tried |
| The NetworkPolicies of the chart in kind: a pod that is not a runner reaches HTTPS of the server, and not its runner endpoint (through the Service and at the address of the pod) | Tried |
| The Service of HTTPS has port 8443 only; the runner endpoint has a `ClusterIP` Service of its own, which the runners dial | Tried |
| The egress rules of the runner pods: the blocked ranges are refused | **Not tried**: a cluster of kind has no metadata service; the runner reaches its server and the page of the test case through these rules |
| The Helm chart in other distributions of Kubernetes, with other storage classes or more than one node | **Not tried** |
| The sandbox of the browser in a runner pod under the AppArmor profile of the container runtime of a node with `kernel.apparmor_restrict_unprivileged_userns = 1` | **Not tried**: the pods of kind run without AppArmor, so the check sets the kernel setting to 0 |
| The orchestrator as a Windows service with `password_file` | **Not tried** here (not a container topic) |
| Publishing the images to a registry | Not done: the workflow publishes nothing |

### The check with Studio

The job "End to end with Studio" of the same workflow checks the whole way of a user, with the
real products: it takes the two images and the wheel of the runtime from the job before, starts the
deployment with [check/end-to-end.sh](../packaging/container/check/end-to-end.sh) and runs the test
`apps/desktop/e2e/real-server.test.ts` of [Alyvix Studio](https://github.com/alyvix/alyvix-studio)
under a virtual screen. Studio trusts the certificate of the server, signs in with a token,
records the page `check/site/order/`, edits and runs the test case, saves it to the server with a
schedule; the command line uploads a run of it; Studio runs it once on the runner, replays the
scheduled runs, saves a new revision and checks the list of the runs. Then the Python packages:
`end-to-end.sh` builds a small package, serves it from the service `index` inside the Compose
network (the runner takes it as `PIP_INDEX_URL`) and puts it on the allow list of the tenant with
its hash; a test case whose code node asks for another package is refused when it is saved, and
one that imports the package of the list runs once on the runner, which installs it from that
index. No public index is used. The documentation of Studio
(`docs/desktop.md`, "The check with a real server") shows the steps. The job runs on a push to
`main` or to a branch `ci/end-to-end...`, and on demand, and needs the license secret.
When it fails, the artifact `end-to-end-evidence` holds a picture of the window and of the screen
at the failed step, the logs of the containers and the file of the collector.

By hand, on a Linux machine with Docker, the images and the license:

```bash
echo "127.0.0.1 site" | sudo tee --append /etc/hosts
ALYVIX_CHECK_LICENSE_BUNDLE=/path/to/license.tar.gz \
  bash packaging/container/check/end-to-end.sh start /tmp/end-to-end
# In the folder of Studio, built, with ALYVIX_STUDIO_PYTHON set to a Python with the runtime:
set -a; source /tmp/end-to-end/studio.env; set +a
npx vitest run --config vitest.e2e.config.ts apps/desktop/e2e/real-server.test.ts
# Then, in this folder:
bash packaging/container/check/end-to-end.sh stop /tmp/end-to-end /tmp/end-to-end-evidence
```
