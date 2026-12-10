# Alyvix Server in containers: architecture and administrator guide

This document explains how Alyvix Server is put together when it runs in containers: which
container runs what, who executes the test cases, how the executors register, how tenants are
kept apart, and where the administrator puts the files the server needs.

It is written on the branch `alpha`, while the work is going on. Not everything in it exists
yet, so every part carries one of these marks:

| Mark         | Meaning                                                                             |
| ------------ | ----------------------------------------------------------------------------------- |
| **Checked**  | Runs today and was checked by spike S7 (see [README.md](README.md))                 |
| **Host**     | Exists today and works on a Windows or Linux host; it was not tried in a container  |
| **Designed** | Decided for the branch `alpha`, not built yet                                       |

The security rules of the server are in [SECURITY.md](../../SECURITY.md). This document repeats
only what an administrator of a container installation needs, and links to the rest.

## 1. What is ready and what is not

| Part                                                                        | Mark         |
| --------------------------------------------------------------------------- | ------------ |
| Orchestrator and web server in one container, as two users                  | **Checked**  |
| PostgreSQL in a second container, TLS only                                  | **Checked**  |
| The capability set of the server container                                  | **Checked**  |
| A runner container that enrols, connects outwards and relays one command    | **Checked** with a stand-in for the orchestrator (runtime repository, `spikes/s7-runner-containers`) |
| The role `runner` in the server executable, the runner endpoint, the scheduler of headless runs | **Designed** |
| Agents in desktop sessions (Alyvix 4 test cases)                            | **Host**; not supported in a container |
| The two images `alyvix-server` and `alyvix-runner`, Compose file, Helm chart | **Designed** |

So today a container installation starts, serves the public API and keeps its data safe, but it
cannot execute a test case yet: the part that executes them in containers is the runner.

## 2. The whole picture

```mermaid
flowchart TB
    CLIENT["Browser and API clients"]
    subgraph serverc ["Container alyvix-server"]
        WEB["alyvix-server --webserver (user alyvix-web)"]
        ORCH["alyvix-server --orchestrator (root)"]
        STORE[("Secrets store")]
    end
    subgraph dbc ["Container postgres"]
        PG[("PostgreSQL, TLS only")]
    end
    subgraph ra ["Container alyvix-runner of tenant A"]
        RUNA["Runner (not root)"]
        SESA["Run: alyvix session and headless browser"]
    end
    subgraph rb ["Container alyvix-runner of tenant B"]
        RUNB["Runner (not root)"]
        SESB["Run: alyvix session and headless browser"]
    end
    EXT["NATS and OpenTelemetry of each tenant"]
    CLIENT -->|"HTTPS and a JWT on every request"| WEB
    WEB -->|"loopback TLS, caller identified by the operating system"| ORCH
    WEB -->|"TLS, certificate verified"| PG
    ORCH -->|"TLS, certificate verified"| PG
    STORE -.->|"read by the orchestrator only"| ORCH
    RUNA -->|"connects outwards: TLS 1.3 with its client certificate"| ORCH
    RUNB -->|"connects outwards: TLS 1.3 with its client certificate"| ORCH
    RUNA -->|"starts, pipe"| SESA
    RUNB -->|"starts, pipe"| SESB
    ORCH -->|"TLS with the credentials of the tenant"| EXT
```

_The containers of an installation and every channel between them. The server container and the
database are **Checked**; the runner containers are **Designed** (their enrolment and connection
were checked with a stand-in for the orchestrator)._

Three rules explain the picture:

1. **Only the orchestrator holds secrets.** The web server is the part the network can reach, so
   it runs without rights and gets from the orchestrator only the two values it needs.
2. **A test case never executes in the server container.** A test case contains code of its
   author and drives a browser that loads pages nobody controls. It executes in a runner, which
   holds no database address, no secrets store and no key of the certificate authority.
3. **Nobody connects to a runner.** The runner connects to the orchestrator, never the other way
   round, so a runner needs no open port.

## 3. The server container

### What is inside

**Checked.** One image with the executable `alyvix-server` and nothing else to run: no Python, no
browser. The same executable runs twice, in two roles:

| Process                       | User         | What it does                                                                             | Listens on                                |
| ----------------------------- | ------------ | ---------------------------------------------------------------------------------------- | ----------------------------------------- |
| `alyvix-server --orchestrator` | `root`       | Secrets store, internal certificate authority, permissions, jobs, publication, license   | `127.0.0.1:7443` only (`orchestrator.port`) |
| `alyvix-server --webserver`    | `alyvix-web` | The public API                                                                           | `server.port` (8443 in the spike)         |

Both services must be in the **same** container. The orchestrator never trusts what a caller says
about itself: for every request on its loopback port it asks the operating system which process
owns the other end of the connection, and checks the user and the executable of that process.
This works only when both processes share the network and the process name space.

### How it starts

```mermaid
sequenceDiagram
    autonumber
    participant E as entrypoint.sh (root)
    participant O as Orchestrator (root)
    participant W as Web server (alyvix-web)
    participant DB as PostgreSQL
    E->>E: creates the folders of tmpfiles.d
    E->>O: starts alyvix-server --orchestrator
    O->>O: master key
    O->>O: self-signed web certificate when none is given
    O->>O: owner and mode of every file and folder
    O->>O: checks that the database password file is for root only, then reads it
    O->>O: internal certificate authority
    O->>DB: TLS with a verified certificate, creates the database, migrations
    O->>O: listens on 127.0.0.1 port 7443
    E->>E: waits for port 7443
    E->>W: starts alyvix-server --webserver as alyvix-web, with no new privileges
    W->>O: POST /web/v1/register
    O->>O: reads from /proc who owns the socket, checks user and executable
    O-->>W: client certificate, then the database password, in memory only
    W->>DB: TLS with a verified certificate
    W->>W: reads the JWT public key and mapping.json, listens on server.port
```

_The start of the server container. The entry point does what the two systemd units do on a
host. The web server reads no secret file: it gets what it needs from the orchestrator, which
checks it first._

The container ends when one of the two services ends, so the platform restarts both together.

### Capabilities

**Checked.** The container drops every capability and takes back six. It may not gain new
privileges (`no-new-privileges`).

| Capability                       | Why the orchestrator needs it                                                                                           |
| -------------------------------- | ----------------------------------------------------------------------------------------------------------------------- |
| `SYS_PTRACE`                     | To read `/proc/<pid>/fd` and `/proc/<pid>/exe` of the web server, a process of another user. Without it the web server is refused for ever |
| `CHOWN`, `FOWNER`, `DAC_OVERRIDE` | To set the owner and the mode of the files of both services at every start, and to reach the files of the web server user |
| `SETUID`, `SETGID`               | For the entry point, to start the web server as `alyvix-web`                                                            |

- The web server changes user before it starts, so it holds **no** capability. The spike checks
  this in every run.
- `SYS_PTRACE` reaches only the processes of the same container. **Never start the server
  container with `--pid=host`**: the capability would then reach every process of the host.

### Network

| Port                | Who may reach it                    | Mark         |
| ------------------- | ----------------------------------- | ------------ |
| `server.port`       | The clients of the API. The only port to publish for them | **Checked** (8443) |
| `orchestrator.port` | Nobody outside the container: it is bound to `127.0.0.1` | **Checked** |
| Runner endpoint     | The runner containers only. Off until it is configured  | **Designed** |

The server verifies the certificate of PostgreSQL and its host name, always. In the spike the
server container shares the network of the database container, so the database is `localhost`,
the name that the certificate of `alyvix-server --db-tls-init` carries. With the database on
another host, `server.database.host` must be a name of the database certificate.

Port 443 for the web server inside a container was not tried; the spike uses 8443.

## 4. The files of the administrator

### Where each file goes

```mermaid
flowchart LR
    ADMIN["Administrator"]
    subgraph etc ["/etc/alyvix: configuration"]
        CFG["config.json"]
        MAP["mapping.json"]
        JWT["certs/jwt/public.pem"]
        WCERT["certs/webserver/from_ca: cert.crt, cert.key"]
        AKEYS["certs/alyvix: public keys of the license"]
        SID["server_id"]
    end
    subgraph var ["/var/lib/alyvix: state"]
        SEC["secrets: master.key and the encrypted values"]
        CA["certs/internal/ca.crt"]
        LIC["license/license.txt"]
    end
    PGCA["root.crt of PostgreSQL"]
    PWD["database password: a secret file"]
    ORCH["Orchestrator"]
    WEB["Web server"]
    ADMIN -->|"writes, with no password inside"| CFG
    ADMIN -->|"mounts as a secret, for root only"| PWD
    ADMIN -->|"writes"| MAP
    ADMIN -->|"writes"| JWT
    ADMIN -->|"optional"| WCERT
    ADMIN -->|"writes"| AKEYS
    ADMIN -->|"mounts, read-only"| PGCA
    PWD -->|"read at every start"| ORCH
    ORCH -->|"creates once"| SID
    ORCH -->|"creates, reads, writes"| SEC
    ORCH -->|"creates"| CA
    ORCH -->|"writes on import"| LIC
    CFG -->|"read"| WEB
    MAP -->|"read"| WEB
    JWT -->|"read"| WEB
    WCERT -->|"read"| WEB
    PGCA -->|"read"| ORCH
    PGCA -->|"read"| WEB
```

_Who writes and who reads each file. The administrator fills `/etc/alyvix`; the orchestrator owns
`/var/lib/alyvix`; the web server only reads. The orchestrator changes the content of no file of
the administrator._

### Files the administrator gives

All paths are inside the server container. The roots can be moved with `ALYVIX_CONFIG_DIR`,
`ALYVIX_STATE_DIR` and `ALYVIX_LOG_DIR`.

| File | Path | Needed | What it is | Without it |
| --- | --- | --- | --- | --- |
| Configuration | `/etc/alyvix/config.json` | yes | Every setting, and no password. At least `server.database.username`, `server.database.password_file` and `server.database.ssl_root_cert`. Every key is in the [README](../../README.md#configuration) | The services do not start |
| Database password | the path in `server.database.password_file`, for example `/run/secrets/alyvix_db_password` | yes | The password and nothing else, in a file of root with mode 0400 or 0600 (see below) | The services do not start |
| Role mapping | `/etc/alyvix/mapping.json` | yes | How roles and tenants are read from the claims of a token (see below) | The web server starts and logs an error; no request that needs a role gets through |
| JWT public key | `/etc/alyvix/certs/jwt/public.pem` | yes | The RSA public key of whoever issues the tokens (RS512). The server only verifies tokens | The web server starts and logs an error; no token can be verified |
| Web certificate | `/etc/alyvix/certs/webserver/from_ca/cert.crt` and `cert.key` | no | A certificate of a recognised authority for the public HTTPS port | The orchestrator creates a self-signed one in `certs/webserver/self_signed` |
| Alyvix public keys | `/etc/alyvix/certs/alyvix/public.pem` and `signature/public.pem` | for the license | They encrypt the license request and verify the license | No license request, no license |
| Database authority | the path in `server.database.ssl_root_cert` | yes | The certificate that signed the PostgreSQL certificate (`root.crt` of `--db-tls-init`) | The services do not start |

The spike starts with neither `mapping.json` nor the JWT key: the web server answers a request
without a token with 401, and could not verify a token if one came.

**The orchestrator does not write into `config.json`.** The file holds no password, so there is
nothing to replace, and the administrator finds what was written. The orchestrator still sets the
owner and the mode of the file at every start (see "Permissions" below), so a file mounted
read-only gives an `Unable to protect` line in the log; whether the web server can then read it
depends on the owner and mode it was mounted with. Not tried.

**`mapping.json`** uses JSONPath on the claims of the token. A role is a list of groups; inside a
group every path must match, and one matching group is enough. `tenants` is the path of the
tenant names. This example is the one of the tests in `src/auth/mod.rs`:

```json
{
  "role": {
    "admin": [
      ["$.permissions[?(@ == '*')]"],
      ["$.permissions[?(@ == 'module/alyvix/*')]", "$.restrictions.neteye_tenants[?(@ == 'master')]"]
    ],
    "editor": [["$.permissions[?(@ == 'module/alyvix/edit')]", "$.restrictions.neteye_tenants[?(@ == 'master')]"]],
    "viewer": [["$.permissions[?(@ == 'module/alyvix')]", "$.restrictions.neteye_tenants[?(@ == 'master')]"]]
  },
  "tenants": "$.restrictions.neteye_tenants"
}
```

Details: [docs/api.md](../../docs/api.md#jwt).

**Permissions.** The administrator only puts the files in place. At every start the orchestrator
sets the owner and the mode of each one (`config.json`, `mapping.json`, `certs/jwt` and
`certs/webserver` become `root:alyvix-web`, mode 0640 and 0750), so the volume must accept a
change of owner. The whole table is in [SECURITY.md](../../SECURITY.md#11-file-and-folder-permissions).

### What the server writes, and what must survive a new container

| Folder | Content | Lose it and |
| --- | --- | --- |
| `/etc/alyvix` | The files above, plus `server_id` (created once) | The server id changes, and the license no longer matches this installation |
| `/var/lib/alyvix/secrets` | `master.key` and every secret, encrypted with it: passwords, keys, credentials of the channels, the key of the internal authority | Every secret must be entered again through the API; the server makes a new internal authority, so every runner must be enrolled again |
| `/var/lib/alyvix/license`, `/var/lib/alyvix/certs` | The license, the local key pair of the license, the certificate of the internal authority | The license must be requested again |
| `/var/log/alyvix` | Log files, used only while the database cannot be reached | Nothing but those lines |

- `/etc/alyvix` and `/var/lib/alyvix` must be **volumes**. The spike keeps nothing: it removes its
  volumes at the end of each run.
- **Protect the volume of `/var/lib/alyvix`.** On Linux `master.key` holds the key as it is
  (there is no machine-bound protection as on Windows), readable by root only. Whoever can read
  that volume can decrypt every secret.
- **Give the container a fixed host name.** The license is bound to the host name and the server
  id. A container that gets a new name at every start would have a license that never matches.
  This follows from how the license code is computed; it was not tried in a container.
- Keep an export of the secrets (`alyvix-server --export-secrets FILE`) and its passphrase in two
  safe places, as on a host. The import (`--import-secrets FILE`) needs the orchestrator stopped,
  and in this container a stopped orchestrator ends the container: run the import in a one-time
  container with the same volumes, before the server container starts. Not tried.

### The database password

**Checked.** The password comes from a file that the platform mounts as a secret.
`server.database.password_file` names it. The orchestrator reads it at every start and gives the
password to the web server in memory. The server stores it nowhere: not in `config.json`, not in
the secrets store.

```json
{
  "server": {
    "database": {
      "username": "alyvix",
      "password_file": "/run/secrets/alyvix_db_password",
      "ssl_root_cert": "/pgtls/root.crt"
    }
  }
}
```

- **The file must belong to root and have mode 0400 or 0600**, or the orchestrator stops with a
  message that says so. The web server account must not be able to read it. With a file secret
  of Docker Compose the container sees the file of the host as it is, so the owner and the mode
  are set on the host ([check.sh](check.sh) does it). On Kubernetes this means `defaultMode: 0400`
  for the secret volume and no `fsGroup`, which would open the file to a group. Not tried.
- **To change the password,** change the secret and start the container again.
- `password` or `encrypted_password` next to `password_file` is an error: the password has one
  source. `password_file` is read from `config.json` only, not from the environment.
- The server never reads the password from the environment. Every other setting can come from
  the `ALYVIX_*` environment variables, as today.
- The spike writes `config.json` in the entry point, which is a shortcut of the spike.

**Why not `encrypted_password`, as on a host.** On a host the orchestrator replaces a clear
`password` with `encrypted_password`. That protects the password where users of the tenants log
in to the machine. In a container it gives little: the master key is a raw file in the volume
next to it, and only administrators reach the container. It also costs: `config.json` must be
writable, and the administrator no longer finds what was written. The server still works that
way when `password_file` is not set.

**Designed:** the enrolment tokens of the runners come from mounted secret files too.

## 5. Who executes the test cases

There are two kinds of test case, and they execute in different places.

| Kind | Executed by | Where | Mark |
| --- | --- | --- | --- |
| Alyvix 4 test cases (they drive a real desktop) | An **agent** inside the desktop session of an operating system account | Windows and Linux hosts | **Host** |
| New test cases (browser automation, vision and text on pages) | A **run** started by a **runner** | Runner containers; on hosts also as local runs | **Designed** |

### 5.1 Agents in desktop sessions (hosts only)

**Host.** An agent is the program `alyvix_client.py` running inside the desktop of an operating
system account. Nobody starts it by hand:

```mermaid
sequenceDiagram
    autonumber
    participant K as DesktopKeeper (orchestrator)
    participant OS as Desktop of the account
    participant A as Agent (alyvix_client.py)
    participant E as Internal endpoint (orchestrator)
    participant W as AgentWorker (orchestrator)
    K->>K: reads the licensed agents and the password of the account from the secrets store
    K->>OS: writes the logon task (Windows) or the autostart entry (Linux)
    K->>OS: headless RDP connection to the local machine, the account logs on
    OS->>A: the logon starts the agent, no secret on its command line
    A->>A: new key and self-signed certificate, HTTPS server on a free port
    A->>E: POST /agent/v1/handshake with its port and certificate hash
    E->>OS: who owns this socket and who listens on that port
    OS-->>E: the same account, which is the account of exactly one agent
    E->>E: stores the port and the certificate hash
    W->>A: mutual TLS, POST run_api with one test case and the key of the tenant
    A->>OS: executes the test case in its desktop
    A->>E: POST /agent/v1/performances with the measures
    E->>E: stores them for the tenant of the agent and publishes them
```

_How an agent is started, how it registers and how it gets its test cases. The agent proves
nothing by itself: the operating system says which account it is._

- **Started by:** the logon of its account. The orchestrator keeps the desktop logged on with a
  headless RDP connection and writes the logon task; the task starts the agent.
- **Registered by:** the handshake. The orchestrator identifies the account through the operating
  system and remembers the port and the certificate of the agent. From then on it accepts only
  that certificate on that port.
- **Given work by:** the `AgentWorker` of the orchestrator, one test case after another, only for
  the agents inside the license.

Details: [docs/desktop.md](../../docs/desktop.md), [docs/scheduler.md](../../docs/scheduler.md),
[SECURITY.md](../../SECURITY.md#6-the-agents).

**Why this does not run in a container.** It needs Remote Desktop Services or xrdp, operating
system accounts with a home, Python with Alyvix, and every agent in the same network and process
name space as the orchestrator. That is a whole machine, not a container. **Designed:** in a
container the desktop jobs do not start at all, and the server says so at its start. Today they
still start; with no agent defined they have nothing to do.

### 5.2 Runners (containers)

**Designed**, except where marked. A runner is the same executable `alyvix-server` in a third
role, `runner`, in its own image together with the Alyvix runtime, a browser and a fixed font
set. It executes runs and nothing else.

**Who starts a runner.** The administrator, Compose or Kubernetes. The orchestrator never starts
a container.

**How a runner registers (enrolment). Checked** with a stand-in for the orchestrator:

```mermaid
sequenceDiagram
    autonumber
    participant ADM as Administrator
    participant O as Orchestrator
    participant R as Runner container
    ADM->>O: creates the runner in the API: name, tenant, slots
    O-->>ADM: one-time enrolment token, shown once, valid one hour
    ADM->>R: starts it with the orchestrator address, the authority certificate and the token as mounted files
    R->>R: creates its own key pair
    R->>O: TLS, verified with the authority certificate: token and certificate request
    O->>O: the token is used up, signs the public key, stores the fingerprint
    O-->>R: client certificate, valid 30 days
    R->>O: runner endpoint, TLS 1.3 with the client certificate
    O->>O: certificate of the authority and fingerprint in the registry, or the connection is closed
    R->>O: first message: its id, versions, protocol and capabilities
```

_From the token to a connected runner. The orchestrator signs only the public key of the request:
the name, the life time and the allowed use of the certificate are its own decision._

- The token is kept as a hash and works once.
- The runner keeps its key and certificate in its own volume and renews the certificate over its
  connection before it ends. When the volume is lost, the runner is enrolled again.
- Revoking a runner in the API closes its connections at once. Its certificate is refused from
  then on, because the fingerprint is checked at every connection.

**How one run executes:**

```mermaid
sequenceDiagram
    autonumber
    participant S as HeadlessScheduler (orchestrator)
    participant P as RunnerPool (orchestrator)
    participant R as Runner
    participant C as Run (alyvix session)
    participant B as Headless browser
    participant I as Run ingest (orchestrator)
    S->>P: a schedule is due
    P->>P: keeps the places of the tenant that have the capabilities and the location asked for
    P->>R: session protocol on the connection of a free slot: archive, parameters, secrets of this run
    R->>C: new empty work folder, clean environment, starts the child, copies the bytes
    C->>B: drives the browser
    C-->>R: events and report
    R-->>I: the same bytes
    I->>I: checks run, test case and tenant against what was assigned, then stores in one transaction
    R->>R: kills the whole process tree, deletes the work folder
    I->>I: after the commit, publishes to the channels of the tenant
```

_One run on a runner. The runner is a relay with duties: limits, cleanup and a hard time limit.
The relay of a command to a child process is **Checked**; the scheduler, the pool and the ingest
are **Designed**._

- The test case is stored in the database as an archive and is sent to the runner for that run.
  There is no test case folder to mount in a runner.
- A run installs nothing. The packages a tenant may use in code nodes are a list set by the
  administrator; the runner prepares them before it reports a slot as ready.
- When no runner of the tenant is connected, the run is stored as failed with the reason
  `no_runner_available`. It is not repeated; the next schedule comes anyway.

**The runner container. Checked** in the runtime repository:

| Property | Value |
| --- | --- |
| User | Not root (10001) |
| Root file system | Read-only; only the work folder is writable |
| Capabilities | All dropped, no new privileges |
| Listening ports | None |
| Holds | The runtime, the browser, the address of the orchestrator, the authority certificate, its own key and certificate |
| Does not hold | A database address, the secrets store, the key of the authority, an API token |

The sandbox of the browser does not start under the default system call filter of Docker.
**Designed:** the runner tries to start the browser with its sandbox; when that fails it starts
it without and says so in its log and in its state. The image comes with a system call filter
that lets the sandbox start, and the documentation says to use it.

## 6. How tenants are kept apart

```mermaid
flowchart TB
    subgraph serverc ["Server container"]
        API["Web server: tenant names from the token"]
        POOL["RunnerPool: a run goes only to a runner of its tenant"]
        ING["Run ingest: checks run, test case and tenant"]
        SEC[("Secrets store, one entry per tenant")]
        PUB["MeasuresPublisher"]
    end
    subgraph ra ["Runner of tenant A"]
        RUNA["Runs of tenant A"]
    end
    subgraph rb ["Runner of tenant B"]
        RUNB["Runs of tenant B"]
    end
    CHA["Channels of tenant A"]
    CHB["Channels of tenant B"]
    API -->|"definitions and schedules of the tenant in the token"| POOL
    SEC -.->|"secrets of one run of tenant A"| POOL
    POOL -->|"archives and secrets of tenant A only"| RUNA
    POOL -->|"archives and secrets of tenant B only"| RUNB
    RUNA -->|"results, treated as untrusted input"| ING
    RUNB -->|"results, treated as untrusted input"| ING
    ING -->|"after the commit"| PUB
    PUB -->|"credentials of tenant A"| CHA
    PUB -->|"credentials of tenant B"| CHB
```

_The way of the data of two tenants. A runner sees only what was sent to it, and what it sends
back is checked against what it was given._

| Layer | How tenants are separated | Mark |
| --- | --- | --- |
| Public API | The tenant names are read from the token with `mapping.json`. Outside its tenants only an administrator passes | **Host**; the same code in a container |
| Secrets | Only the orchestrator reads the store. A run gets the secrets of that run, nothing more | **Host** for agents, **Designed** for runs |
| Runner | A runner belongs to one tenant: it gets only the runs of that tenant. A runner of the shared pool serves all tenants, one run after another, and the API says `shared` for it | **Designed** |
| Container | Each runner has its own file system and listens on no port, so one runner cannot call another | **Checked** |
| Ingest | Run id, test case and tenant are checked against what was assigned; sizes and counts are limited | **Designed** |
| Publication | Measures go only to the NATS and OpenTelemetry channels of the tenant of the run | **Host** |
| Agents in desktops | One account, one agent, one tenant. The tenant folder under `system.test_case_path/tenants/` can be used only by the accounts of that tenant; an agent gets only the key of its tenant and can store measures only for its own test cases | **Host** |
| Local runs on a host | One system user per tenant, a control group (Linux) or a job object (Windows) per run. Not used in containers | **Designed**, mechanism checked by spike S8 |

**If a runner is taken over:**

| It can | It cannot |
| --- | --- |
| See the archives and the secrets of the runs sent to it, those of its tenant | Read the database, the secrets store, the data of other tenants |
| Send false results for the runs assigned to it | Send results for any other run or test case |
| Use the network its container is allowed to use | Call the public API, reach another runner, sign certificates |

What the runner may reach on the network is the job of the platform: a runner needs the runner
endpoint of the orchestrator and the sites it monitors.

For the rules that exist today, see [SECURITY.md](../../SECURITY.md#10-tenant-isolation).

## 7. First start, step by step

The spike does steps 1, 3 and 4 and the first half of step 5; of step 2 it writes only
`config.json`, and it uses no volumes for the two folders. Steps 6 and 7 are as on a host and
were not tried in a container. Step 8 is **Designed**.

1. **Certificates of the database.** Run `alyvix-server --db-tls-init DIR` once, start PostgreSQL
   with `ssl=on` and the files it wrote, and allow only `hostssl` lines in `pg_hba.conf`
   ([pg-tls-init.sh](pg-tls-init.sh) does this for the spike).
2. **Fill the volume of `/etc/alyvix`:** `config.json` with `server.database.password_file` and
   no password, `mapping.json`, `certs/jwt/public.pem`, the Alyvix public keys, and a web
   certificate when there is one. **Create the secret** with the database password: a file of
   root with mode 0400 or 0600.
3. **Start the server container** with the six capabilities, no new privileges, a fixed host
   name, the secret, and the volumes of `/etc/alyvix` and `/var/lib/alyvix`
   ([compose.yaml](compose.yaml) shows the capabilities and the secret; it has no volumes for
   these folders).
4. **Check** that both services run (the orchestrator stops with a message when the password
   file is open to other users), and that the log of the orchestrator shows no line with
   `Unable to protect`.
5. **Check the API:** a request without a token gets 401; a request with a token of an
   administrator gets an answer.
6. **License:** get the request from the API (or `alyvix-server --license-request` inside the
   container), then import the license from the API (or `--import-license FILE`).
7. **Export the secrets** and keep the file and its passphrase apart.
8. **Runners (Designed):** create each runner in the API, give its token to the runner container
   as a mounted file, start it, and see it connected in the API.

## 8. Not checked

- A read-only root file system for the server container.
- The capabilities the orchestrator needs once runners are connected.
- `/etc/alyvix` on a volume that refuses a change of owner (for example a read-only mounted
  configuration object of Kubernetes).
- A license in a container, and what happens to it when the host name changes.
- Port 443 for the web server inside the container.
- The two services in two containers. It cannot work with the identification of today, which
  needs one process name space.
- Podman and Kubernetes.
- The files of the administrator in the server container: the spike starts without
  `mapping.json`, the JWT key and the Alyvix public keys.
