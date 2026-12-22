<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Install with containers

This page installs **shape 2**: the server and its runners in containers, first with Docker
Compose, then with Kubernetes and Helm. This shape runs **only the new test cases**: a container
keeps no desktop sessions.

Read [Requirements](Requirements) first.

## The two images

Both images are built from `packaging/container/Dockerfile`, on Ubuntu 24.04, with the same
executable.

| Image | What runs in it | User |
| --- | --- | --- |
| `alyvix-server` | The orchestrator, and the web server as a second process | Orchestrator: root, with six capabilities. Web server: `alyvix-web`, with none |
| `alyvix-runner` | `alyvix-server --runner`, the Alyvix runtime in `/opt/alyvix/runtime`, its browsers in `/opt/alyvix/browsers`, a fixed set of fonts | `10001`, no capability |

No image is published yet: you build the two images on your Docker host. You need no compiler.

## The short way: one file, two commands

You need Docker with Compose on a Linux host, `curl`, and a copy of the folder
`packaging/container` of the repository (a clone of the repository is the simplest way).

1. **Get the two files the images are made from**, and put them in `packaging/container`, next to
   `images.env`:

   | File | Where it comes from, until a release is published |
   | --- | --- |
   | `alyvix-server_<version>-1_amd64.deb` | The workflow **Linux packages** of `alyvix/alyvix-server`: Actions > Linux packages > the last run > Artifacts > `alyvix-server-linux-packages` (unzip it) |
   | `alyvix_alpha-<version>-...whl` | The workflow **Wheels** of `alyvix/alyvix`: the artifact `wheel-linux-x64`. Or build it in a checkout of the branch `alpha`: `python3 -m pip wheel . --no-deps` |

2. **Write the two files of the sign-in**, next to `images.env`: `mapping.json` and
   `jwt-public.pem`, the public key that checks the signed tokens. How:
   [APIs and sign-in](APIs-and-sign-in#make-your-own-administrator-token). Without them every
   request gets 401.
3. **Read `images.env`** and change what you need: the checksum of the server package
   (`SERVER_PACKAGE_SHA256`, needed when `SERVER_PACKAGE` is an `https://` address; the value is
   in the file `SHA256SUMS` next to the package), the names of the images, the browsers of the
   runner (`chromium`, `firefox`, `webkit`), more Python packages, the memory of the runner
   (`RUNNER_MEMORY`, default `4g`: about 1 GiB for each slot), the folder of the host files
   (default `/srv/alyvix`), and the runner: `RUNNER_TENANT`, the name of the tenant that it
   serves, with `RUNNER_NAME` (default `runner-1`), `RUNNER_LOCATION` (default `default`) and
   `RUNNER_SLOTS` (default `1`). Every value has a comment. The defaults work as they are; with
   `RUNNER_TENANT` empty no runner is started.
4. **Build the images.**

   ```bash
   cd packaging/container
   ./build-images.sh
   ```

   On Windows with Docker Desktop: `.\build-images.ps1` in PowerShell. The script takes the server
   out of the `.deb` in a container, so you need neither `dpkg` nor a compiler.
5. **Start them**, on the Linux host, as root:

   ```bash
   sudo ./start.sh
   ```

   The first time it makes the database password (readable by root only, never printed), creates
   the files of the host with the right owners and modes, puts `mapping.json` and the key into the
   configuration volume, starts PostgreSQL and the server, and prints the next steps. With
   `RUNNER_TENANT` set it also makes the enrolment token of the runner in
   `/srv/alyvix/runner-token` (never printed), declares the runner in `runners.json` of the server
   with the SHA-256 of that token, and starts the runner.
6. **Follow the next steps** that it prints. They are steps 5 and 6 of
   [the first start by hand](#first-start-step-by-step): the license, then the tenant. Once a
   tenant with the name of `RUNNER_TENANT` exists, the runner enrols and connects by itself:
   there is no step for it in the API. Without `RUNNER_TENANT`, set it in `images.env` and run
   `start.sh` again.

   You can run `start.sh` again at any time: it keeps the password, the token and the data, and
   it reads `mapping.json`, the key and the runner of `images.env` again.

```mermaid
flowchart LR
    files["images.env with RUNNER_TENANT<br/>.deb, .whl<br/>mapping.json, jwt-public.pem"]
    build["./build-images.sh"]
    images["images<br/>alyvix-server, alyvix-runner"]
    start["sudo ./start.sh"]
    token["/srv/alyvix/runner-token"]
    declared["runners.json<br/>in the configuration volume"]
    running["PostgreSQL, the server<br/>and the waiting runner run"]
    api["license and tenant<br/>(API and one-time containers)"]
    runner["the runner enrols and connects"]

    files -->|"read"| build
    build -->|"docker build"| images
    images -->|"docker compose up"| start
    start -->|"new token, once"| token
    start -->|"name, tenant, SHA-256 of the token"| declared
    start -->|"first start"| running
    running -->|"next steps it prints"| api
    api -->|"the tenant exists"| runner
```

_The short way, from the files to a connected runner. `start.sh` makes the token and declares the
runner; the runner waits until its tenant exists, then enrols by itself._

`start.sh` also writes `.env` next to `compose.yaml`: every `docker compose` command that you run
in `packaging/container` then finds the same files and images, as in the steps below. What each
script does, in detail: `docs/containers.md` in the repository.

## Build the images by hand

This is what `build-images.sh` does, with an executable that you build yourself. You need the
executable built on Ubuntu 24.04 and the wheel of the Alyvix runtime (`alyvix_alpha-*.whl`); see
[Requirements](Requirements#the-program). From the folder that holds the repository
`alyvix-server` and the runtime repository `alyvix-alpha`:

```bash
(cd alyvix-server && cargo build --release --locked)
python3 -m pip wheel ./alyvix-alpha --no-deps --wheel-dir context/wheels

install -D --mode 0755 alyvix-server/target/release/alyvix-server context/alyvix-server
cp alyvix-server/packaging/container/entrypoint.sh alyvix-server/packaging/container/runner.json context/
cp --recursive alyvix-server/packaging/certs context/certs

docker build --file alyvix-server/packaging/container/Dockerfile --target server --tag alyvix-server:latest context
docker build --file alyvix-server/packaging/container/Dockerfile --target runner --tag alyvix-runner:latest context
```

The folder `context/certs` holds the two public keys of the license; the server image needs them.
The runner target also takes the build arguments `BROWSERS` (default `chromium`) and
`EXTRA_PYTHON_PACKAGES` (default none), the values of the same names in `images.env`.

A runner tells the server which browsers its image has. With the default image, a test case whose
settings ask for Firefox or WebKit is not sent to the runner: the user is warned when they save
it with a schedule, and a run does not start. To run such test cases, build the runner image with
`BROWSERS="chromium firefox"` (or `webkit`) and start the runner from the new image.

## Compose

`packaging/container/compose.yaml` starts PostgreSQL 18 with TLS, the server and one runner.

```mermaid
flowchart LR
    admin["Administrator<br/>(curl, browser)"]
    subgraph host["Docker host"]
        files["Files of the host:<br/>DB_PASSWORD_FILE, AUTHORITY_FILE, RUNNER_TOKEN_FILE"]
        init["pg-tls-init<br/>runs once, no network"]
        subgraph database["Network database (internal)"]
            postgres["postgres<br/>PostgreSQL 18, TLS only"]
        end
        subgraph network["Network default"]
            subgraph server["server (alyvix-server image), on both networks"]
                orch["orchestrator<br/>root, six capabilities"]
                web["web server<br/>alyvix-web"]
            end
            runner["runner (alyvix-runner image)<br/>user 10001"]
        end
    end
    collector["Your OpenTelemetry collector<br/>or NATS server"]

    init -->|"writes certificates and pg_hba.conf to the volume pgtls"| postgres
    admin -->|"HTTPS 127.0.0.1:8443"| web
    web -->|"HTTPS loopback 7443"| orch
    orch -->|"TLS verify-full"| postgres
    web -->|"TLS verify-full"| postgres
    runner -->|"TLS 1.3 to server:7444"| orch
    orch -->|"OTLP over HTTPS, NATS over TLS"| collector
    files -.->|"mounted in /run/secrets"| server
    files -.->|"mounted in /run/secrets"| runner
    orch -.->|"reads runners.json of its configuration volume"| orch
```

_The services of `compose.yaml`. Only port 8443 of the web server is published, and only on the
loopback address of the host. The runner endpoint (7444) stays inside the default network.
PostgreSQL is on the internal network `database`, which only the server joins besides it: the
runner cannot reach the database. Dotted lines are files: the orchestrator accepts only the
runners that `runners.json` of its configuration volume declares._

### The files of the host

Compose mounts three files of the host as secrets. You name them with variables:

| Variable | Content | Owner and mode on the host |
| --- | --- | --- |
| `DB_PASSWORD_FILE` | The password of the database role `alyvix`, which is no superuser. PostgreSQL takes it when it makes its cluster, the orchestrator at every start | root, no right for the group and the others (`0600` or `0400`): the orchestrator refuses any other |
| `AUTHORITY_FILE` | The certificate of the internal authority of the server, for the runner | readable by user 10001; nobody else may change it |
| `RUNNER_TOKEN_FILE` | The enrolment token of the runner; the server knows only its SHA-256, from `runners.json` | user 10001, `0400` |

Compose refuses to start any service while one of the three is not set. Create the authority file
empty at first, and fill it once the server has made its authority.

Optional variables: `ALYVIX_SERVER_IMAGE`, `ALYVIX_RUNNER_IMAGE` (default `alyvix-server:latest`
and `alyvix-runner:latest`), `ALYVIX_LOG_LEVEL` (default `error`) and `ALYVIX_RUNNER_MEMORY`
(the memory of the runner, default `4g`).

### First start, step by step

`start.sh` does steps 1 to 4, 7 and 8 for you (see
[the short way](#the-short-way-one-file-two-commands)). Run the commands in `packaging/container`
of the repository.

1. **The files.** The token of the runner is 32 random bytes in hexadecimal, as
   `alyvix-server --new-runner-token` makes them, for the user 10001 of the runner only.

   ```bash
   export DB_PASSWORD_FILE=/srv/alyvix/db-password AUTHORITY_FILE=/srv/alyvix/authority.crt RUNNER_TOKEN_FILE=/srv/alyvix/runner-token
   sudo install -d -m 0755 /srv/alyvix
   openssl rand -hex 24 | sudo install -m 0600 -o root -g root /dev/stdin "$DB_PASSWORD_FILE"
   openssl rand -hex 32 | tr --delete '\n' | sudo install -m 0400 -o 10001 -g 10001 /dev/stdin "$RUNNER_TOKEN_FILE"
   sudo touch "$AUTHORITY_FILE"
   ```

2. **The database.** `docker compose up --detach --wait postgres`. The service `pg-tls-init` runs
   once before it and makes the certificates of PostgreSQL for the host name `postgres`, with an
   access file that accepts only the role `alyvix`, only over TLS. At its first start PostgreSQL
   makes the role `alyvix` with the password of `DB_PASSWORD_FILE` (no superuser, see
   [Database](Database#the-role)) and its database `alyvix_server`; its own superuser `postgres`
   has no password and logs in only inside the container.
3. **The token key, the role mapping and the runner.** Make `certs/jwt/public.pem` and
   `mapping.json` as in
   [APIs and sign-in](APIs-and-sign-in#make-your-own-administrator-token), in a folder
   `seed/etc/alyvix/`. Declare the runner there in `runners.json`, with the name of the tenant
   that it serves (it may be created later) and the SHA-256 of its token (see
   [Add a runner](Add-a-runner#step-2-declare-the-runner-in-runnersjson)). Copy the three files
   into the configuration volume before the first start of the server:

   ```bash
   sha256=$(sudo cat "$RUNNER_TOKEN_FILE" | sha256sum | cut --delimiter ' ' --fields 1)
   printf '{"runners": [{"name": "runner-1", "tenant": "demo", "slots": 2, "token_sha256": "%s"}]}\n' "$sha256" > seed/etc/alyvix/runners.json
   tar --create --file - --directory seed etc |
       docker compose run --rm --no-deps -T --entrypoint tar server \
           --extract --file - --no-same-owner --no-overwrite-dir --directory /
   ```

   Without them every request gets 401.
4. **The server.** `docker compose up --detach server`. At its first start the orchestrator
   creates the master key, the internal authority and the server id, and writes a small
   `config.json` with `password_file` (the password is never read from the environment).
5. **The license.** Stop the server, ask for the license, and import it, with one-time
   containers on the same volumes:

   ```bash
   docker compose stop server
   docker compose run --rm --no-deps -T server --license-request > license-request.txt
   # send license-request.txt to Alyvix, receive license.txt
   docker compose run --rm --no-deps --volume "$PWD/license.txt:/tmp/license.txt:ro" server --import-license /tmp/license.txt
   docker compose up --detach server
   ```

   The license is bound to the host name `alyvix-server` of the container and to the volumes
   (see [License](License)). These two commands in a one-time container are not yet tried by the
   automatic checks of the repository: check with `--import-license` that it says `valid: true`.
6. **Call the API.** Take the self-signed certificate of the web server and your token:

   ```bash
   docker compose exec -T server cat /etc/alyvix/certs/webserver/self_signed/cert.crt > web.crt
   export TOKEN=$(cat /path/to/admin.token)
   api() { curl --silent --show-error --cacert web.crt --header "Authorization: Bearer $TOKEN" --header "Content-Type: application/json" "$@"; }
   api https://localhost:8443/v6/super-admin/license_status
   ```

7. **The authority, for the runner.**

   ```bash
   docker compose exec -T server cat /var/lib/alyvix/certs/internal/ca.crt | sudo tee "$AUTHORITY_FILE" > /dev/null
   ```

8. **The runner.** `docker compose up --detach runner`. While the tenant `demo` does not exist it
   waits, and says so in its log (`docker compose logs runner`).
9. **The tenant.** The server registers the runner of `runners.json` by itself once the tenant
   exists; the runner then enrols with its token, keeps its key and certificate in its volume, and
   connects once for each slot. Within a minute the list of the runners shows it:

   ```bash
   api --data '{"name": "demo"}' https://localhost:8443/v6/super-admin/tenants
   api https://localhost:8443/alpha/v1/super-admin/runners | jq
   ```

   The runner is `enrolled`, with its open connections and `browser_sandbox: true`.

Then send a test case and a schedule: see [Running new test cases](Running-new-test-cases). To send
the measures to your monitoring, add a channel:
[Performance data](Performance-data#where-the-channels-are-configured).

### What Compose sets up for security

- **Server:** every capability dropped, then only `CHOWN`, `DAC_OVERRIDE`, `FOWNER`, `SETGID`,
  `SETUID` and `SYS_PTRACE` added, with `no-new-privileges`. `SYS_PTRACE` lets the orchestrator
  find which process holds a loopback connection in `/proc`; without it every request of the web
  server is refused. Never start the server with `pid: host`.
- **Runner:** user 10001, no capability, `no-new-privileges`, a read-only root file system, `/tmp`
  in memory, and the system call filter `runner-seccomp.json`. The filter is the default filter of
  Docker plus one rule that lets the browser build its sandbox. Without it the browser starts
  without its sandbox, and the runner says `browser_sandbox: false`. The rule lets all the code of
  the container, test cases too, create user and network namespaces: they give no right on the
  host, but they open parts of the kernel that the default filter hides, so keep the kernel of the
  host up to date (`docs/containers.md`, "The browser sandbox and the system call filter").
- **Limits of the runner:** 4 GiB of memory (`RUNNER_MEMORY`) and no swap, 2048 processes and
  threads, a `/tmp` of 2 GiB, for all its slots together. A run that goes over the memory fails
  and the other runs go on. Count about 1 GiB for each slot; `docs/containers.md`, section
  "Limits of a runner", says how the defaults were chosen, how to raise them and what a user
  sees at a limit.
- **Network:** the database is on a network of its own, which only the server joins. The runner
  still reaches everything the host reaches, the metadata service of a cloud machine
  (`169.254.169.254`) included: on a cloud machine, block that address for the containers in
  the firewall of the host (chain `DOCKER-USER`), as `docs/containers.md` explains, section "The
  network of the runners".
- **Do not mount `config.json` read-only:** the orchestrator sets its owner and mode at every
  start.

### A database made by an earlier compose.yaml

Earlier versions of `compose.yaml` made the role `alyvix` of the server the superuser of
PostgreSQL. `start.sh` stops with a message when it finds such a database. Move the data into a
database made by the current files, in `packaging/container`:

```bash
docker compose stop runner server
docker compose exec -T postgres pg_dump --username alyvix --format custom --no-owner --no-acl alyvix_server > alyvix_server.dump
docker compose down
docker volume rm alyvix_pgdata alyvix_pgtls
docker compose up --detach --wait postgres
docker compose exec -T postgres pg_restore --username alyvix --dbname alyvix_server --no-owner --no-acl < alyvix_server.dump
sudo ./start.sh
```

The runs and the settings are kept; the volumes of the server and of the runner are not touched.
If `pg_restore` names a statement that it could not apply, do not run `start.sh`: keep
`alyvix_server.dump` and send the message to the support of Alyvix. Delete the dump once the
server runs: it holds the data of the server in clear.

### Volumes

| Volume | Path | Content |
| --- | --- | --- |
| `alyvix-state` | `/var/lib/alyvix` | The raw master key, the secrets store, the license and its local key, the internal authority. **The most sensitive volume** |
| `alyvix-config` | `/etc/alyvix` | `config.json` (no password), `mapping.json`, the token key, `server_id` |
| `runner-state` | `/var/lib/alyvix-runner` | The key and certificate of the runner, the Python packages of the test cases |
| `pgdata` | `/var/lib/postgresql` | The database |
| `pgtls` | `/pgtls` | The certificates and key of PostgreSQL, `pg_hba.conf` |

How to back them up: [Backup and restore](Backup-and-restore).

### One-time commands

The commands that need the volumes of the server (`--new-master-key`, `--export-secrets`,
`--import-secrets`, `--license-request`, `--import-license`, `--migrate-legacy`) run in a one-time
container. **Stop the server first:** inside its own container a command cannot see that the server
container is running.

```bash
docker compose stop server
docker compose run --rm --no-deps server --new-master-key
docker compose up --detach server
```

`--export-secrets` and `--import-secrets` ask for a passphrase: leave out `-T`, and mount the
file into the container.

## Kubernetes with Helm

The chart `packaging/helm/alyvix` applies the same rules as Compose, but the `/tmp` of a runner is
an `emptyDir` volume on disk, not in memory (`runner.tmpSize`, 2 GiB). The limits of a runner pod
are `runner.resources` (by default 4 GiB of memory and 4 CPUs); its number of processes is the
`podPidsLimit` of the kubelet, a setting of your nodes.

> The workflow `Containers` installs the chart with the commands below in a cluster of one node
> made with kind (`packaging/container/check/kubernetes.sh`): PostgreSQL with TLS, the server, the
> license, one runner that enrols and runs a test case with the browser in its sandbox (with the
> AppArmor setting of the machine lifted, see
> [below](#the-sandbox-of-the-browser-and-apparmor)). Other distributions of Kubernetes, other
> storage classes, AppArmor profiles on the nodes and more than one node are not tried: try them
> in a test cluster first.

It makes one server Deployment with one replica (strategy `Recreate`), its two volumes, a Service
`<release>-server` (`<release>-alyvix-server` when the name of the release does not contain
`alyvix`) with port 8443 (HTTPS) of the type `server.service.type`, a Service
`<release>-server-runners` with port 7444 (runners) that is always `ClusterIP`, so it never
leaves the cluster, and one Deployment with one
replica and one volume for **each runner** of the list `runners`. PostgreSQL is not part of the
chart: bring your own, with TLS and a certificate that names `server.database.host`.

It also makes two NetworkPolicies (`networkPolicy.enabled`, on by default; they need a network
plugin that enforces NetworkPolicies). Only the runner pods of the release reach the runner
endpoint of the server. A runner pod reaches DNS, the runner endpoint and every address except
`networkPolicy.runnerBlockedRanges`: by default the link-local ranges, where the metadata
service of a cloud node answers. **Add to that list the ranges of the pods and of the Services
of your cluster and the address of your database**, unless a test case must reach them; the
README of the chart (`packaging/helm/alyvix/README.md`, "The network") shows how.

No value of the chart holds a secret. You create these first; the chart makes the token of each
runner by itself:

| Value | Kind | Key | Content |
| --- | --- | --- | --- |
| `server.database.passwordSecret` | Secret | `password` | The password of the database user |
| `server.database.rootCertSecret` | Secret | `root.crt` | The CA certificate of PostgreSQL |
| `server.jwtConfigMap` | ConfigMap | `mapping.json`, `jwt-public.pem` | The role mapping and the public key that checks the signed tokens |
| `runner.authorityConfigMap` | ConfigMap | `ca.crt` | `/var/lib/alyvix/certs/internal/ca.crt` of the server pod |

Steps, with the release name `alyvix` in the namespace `alyvix`:

1. **Database Secrets, the sign-in files, and the chart without runners.** `mapping.json` and
   `jwt-public.pem` are the two files of [APIs and sign-in](APIs-and-sign-in#make-your-own-administrator-token).

   ```bash
   kubectl create namespace alyvix
   kubectl --namespace alyvix create secret generic alyvix-db --from-file=password=./db-password
   kubectl --namespace alyvix create secret generic alyvix-db-ca --from-file=root.crt=./root.crt
   kubectl --namespace alyvix create configmap alyvix-sign-in \
       --from-file=mapping.json=./mapping.json --from-file=jwt-public.pem=./jwt-public.pem
   helm install alyvix packaging/helm/alyvix --namespace alyvix \
       --set server.database.host=postgres.example.com \
       --set server.database.passwordSecret=alyvix-db \
       --set server.database.rootCertSecret=alyvix-db-ca \
       --set server.jwtConfigMap=alyvix-sign-in
   ```

   The images must be in a registry that the cluster can pull from: set `image.server.repository`,
   `image.runner.repository` and their `tag`.
2. **The sign-in files after a change.** An init container copies `mapping.json` and the key into
   the configuration volume at every start of the server pod. After you change the ConfigMap,
   restart the server: `kubectl --namespace alyvix rollout restart deployment/alyvix-server`.
3. **License.** The license is bound to `server.hostname` (default `alyvix-server`), to the server
   id in the configuration volume and to the local key in the state volume. Ask for it and import
   it with `kubectl exec` into the server pod:

   ```bash
   pod=$(kubectl --namespace alyvix get pod -l app.kubernetes.io/instance=alyvix,app.kubernetes.io/component=server -o name)
   kubectl --namespace alyvix exec "$pod" -- /usr/lib/alyvix/server/alyvix-server --license-request > license-request.txt
   kubectl --namespace alyvix cp license.txt "${pod#pod/}:/tmp/license.txt"
   kubectl --namespace alyvix exec "$pod" -- /usr/lib/alyvix/server/alyvix-server --import-license /tmp/license.txt
   ```

   The running orchestrator reads the new license within 10 minutes; to use it at once, restart
   the server: `kubectl --namespace alyvix rollout restart deployment/alyvix-server`.
4. **The authority for the runners.**

   ```bash
   kubectl --namespace alyvix exec "$pod" -- cat /var/lib/alyvix/certs/internal/ca.crt > ca.crt
   kubectl --namespace alyvix create configmap alyvix-authority --from-file=ca.crt=./ca.crt
   ```

5. **Each runner.** Add it to the list, with the name of its tenant (the tenant may be created
   later, through the Service on port 8443: the runner waits for it):

   ```yaml
   # runners.yaml
   runner:
     authorityConfigMap: alyvix-authority
   runners:
     - name: runner-1
       tenant: demo
       location: default   # optional, default: default
       slots: 2            # optional, default: 1
   ```

   ```bash
   helm upgrade alyvix packaging/helm/alyvix --namespace alyvix --reuse-values --values runners.yaml
   ```

   For each runner the chart makes a Secret `<release>-runner-<name>-token` with a random token
   (an upgrade reads it back and keeps it) and writes `runners.json` of the server with the
   SHA-256 of every token: the server accepts exactly the runners of the list, and registers each
   one by itself once its tenant exists. A change of the list starts the server pod again, because
   its init container copies `runners.json` at the start. To give a token yourself, create the
   Secret (key `token`) and give `tokenSecret` with `tokenSha256`, the value that
   `alyvix-server --new-runner-token` printed for it. A runner taken out of the list is revoked,
   and Helm deletes its workload, its volume and the token Secret of the chart; put back with the
   same name and tenant, it gets a new token and a new volume, and enrols again.

6. **The system call filter of the runners.** Copy `packaging/container/runner-seccomp.json` to
   `/var/lib/kubelet/seccomp/alyvix/runner-seccomp.json` on every node that may run a runner. A
   runner pod whose filter file is missing on its node does not start.

A runner can never have more than one replica: each runner has one token and one key. To add
capacity, add one more entry to `runners`.

### The sandbox of the browser and AppArmor

Besides its system call filter, the sandbox of the browser needs user namespaces. On a host or a
node with the kernel setting `kernel.apparmor_restrict_unprivileged_userns = 1` (Ubuntu 23.10 and
later) AppArmor gives them only to programs that run under a profile which allows them:

- **Compose and `docker run`**: the runner runs under the default profile of Docker, and the
  browser starts with its sandbox there (tried by the workflow).
- **Kubernetes**: when AppArmor is enabled on the node, Kubernetes runs the containers under the
  default profile of the container runtime (containerd and CRI-O make it like the one of Docker;
  not tried). A pod that runs **unconfined** cannot make user namespaces: a container runtime
  without AppArmor support, a cluster whose nodes are themselves containers (kind), or a pod with
  `appArmorProfile: Unconfined`.

A runner without user namespaces reports `browser_sandbox: false` (see
[Add a runner](Add-a-runner#step-5-check-the-runner)) and its log names the kernel setting. On
those nodes either run the runner pods under a profile of the container runtime, or set the kernel
setting to `0` (`sysctl -w kernel.apparmor_restrict_unprivileged_userns=0`, and a file in
`/etc/sysctl.d` to keep it), which gives user namespaces to every program of the node. The check
of the workflow uses kind, where pods run unconfined: it sets `0` on its machine before it makes
the cluster.
