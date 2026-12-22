# Alyvix Server

One executable, `alyvix-server`, that runs as two services on Windows and Linux (a third role,
the runner of the new test cases, runs on the machines that execute them: see `--runner` below):

- the **Alyvix Orchestrator** (LocalSystem / root): the **desktop keeper** (one headless RDP
  connection per licensed agent, so that its desktop stays logged on, and the logon task that
  starts the agent `alyvix_client.py` inside it), the agent monitors and the test case scheduler,
  the publication of the measures to NATS and OpenTelemetry, the tenant folders, the license, the
  cleaner, and the **secrets store**. It listens on `127.0.0.1:<orchestrator.port>`, for the
  web server and the agents, and, only when `alpha.runner.listen` is set, on that address for the
  runners;
- the **Alyvix Web Server** (`NT SERVICE\AlyvixWebServer` / `alyvix-web`, without administrator
  rights): only the public API.

What used to be called a "session" (an OS account with its desktop, its tenant and its agent) is an
**agent** in the code, the database and these documents; the public API keeps every name.

The security model — who may call what, where the secrets are, how tenants are kept apart, every
permission — is in **[SECURITY.md](SECURITY.md)**. Read it before installing or changing anything
that touches credentials, folders or the channels between the processes.

Binary version: `Cargo.toml` → `src/version.rs` (`SERVER_VERSION`). The public API is served as **v4**, **v5** and **v6** (v0 to v3 are deprecated): see [docs/api.md](docs/api.md#versions).

## How the processes are put together

```mermaid
flowchart TB
    subgraph web ["Alyvix Web Server (src/webserver)"]
        Ext["Public API /v4 /v5 /v6<br/>src/api"]
        OC["OrchestratorClient<br/>src/webserver/orchestrator.rs"]
    end
    subgraph orch ["Alyvix Orchestrator (src/orchestrator)"]
        EP["Internal endpoint 127.0.0.1:7443<br/>src/orchestrator/endpoint.rs"]
        Sup["AgentSupervisor<br/>every 2 s"]
        Wat["Desktop watcher<br/>every 2 s"]
        Kee["DesktopKeeper<br/>every 5 s"]
        Fol["TenantFolders<br/>start, changes, every 10 min"]
        Pub["MeasuresPublisher"]
        Cln["Cleaner<br/>every 20 min"]
        Sec[("Secrets store<br/>src/secrets")]
    end
    Ext -->|"secret fields, notifications,<br/>file names, license"| OC
    OC -->|"TLS, caller checked by the OS"| EP
    Ext -->|"mTLS: stop, break, screenshot"| Agent["Agent on 127.0.0.1:port"]
    Sup -->|"spawns"| Mon["AgentMonitor<br/>one per registered agent"]
    Sup -->|"spawns when licensed"| Wrk["AgentWorker"]
    Wrk -->|"mTLS: POST run_api"| Agent
    Mon -->|"mTLS: GET is_busy_api"| Agent
    Agent -->|"handshake, measures, log"| EP
    EP -->|"measures of its own tenant"| Pub
    Wat -->|"WTS / xrdp query"| OS[(OS desktop sessions)]
    Wat -->|"DesktopView"| Mon
    Wat -->|"DesktopView"| Sup
    Wat -->|"DesktopView"| Kee
    Kee -->|"one thread per agent, password from the store"| RDP["Headless RDP client<br/>IronRDP"]
    RDP -->|"RDP over TLS / CredSSP"| OS
    Kee -->|"logon task / autostart entry"| Task["alyvix_client.py at logon"]
    Sec -.->|"in memory only"| Kee
    Sec -.->|"tenant key"| Wrk
    Sec -.->|"channel credentials"| Pub
    Mon -->|"agents.status"| DB[(PostgreSQL, TLS verify-full)]
    Ext -->|"CRUD"| DB
```

*Which process runs what, and every arrow between the web server, the orchestrator, the agents and
the database. Every arrow is encrypted; see [SECURITY.md](SECURITY.md#4-channels-encryption-and-authentication)
for how each caller is authenticated.*

**Orchestrator start** (`src/orchestrator/mod.rs`): paths and `config.json` → refuses without
LocalSystem / root → server id → secrets store (master key), `password` of `config.json` becomes
`encrypted_password`, self-signed web certificate when none, permissions of every file and folder →
internal CA → database (TLS), migrations up to `m0002`, secrets of the previous version moved into
the store, `m0003` (and the schema `alpha` when `alpha.enabled`) → license → runner endpoint and
scheduler of the new test cases (when `alpha.enabled`) → desktop watcher and keeper, supervisor,
folder sync, license reload, cleaner → internal endpoint.

**Web server start** (`src/webserver/mod.rs`): paths and `config.json` → refuses a clear database
password → registration with the orchestrator (its account and executable are checked) → database
password from the orchestrator → database (TLS), waits until no migration is pending → JWT key and
`mapping.json` → HTTPS on `server.port`. Every step is retried with a growing delay.

**Shutdown** (Ctrl+C, SIGTERM, the Windows console events, or a stop from the SCM): the web server
closes HTTP (10 s grace). The orchestrator closes its endpoint, stops the jobs, lets the desktop
keeper disconnect and log off its desktops, waits for queued publications (at most 15 s), closes
NATS and OTEL, and detaches the log writer.

## Agent status

`agents.status` is `connected`, `running` or `disconnected`. Every agent row has exactly one writer
at a time, always in the orchestrator. The status comes from the operating system desktop of the
account; the agent only adds `running`.

| Part | Runs | Reads | Writes to the database | Hands over in memory |
| --- | --- | --- | --- | --- |
| Desktop watcher (`src/jobs/desktop.rs`) | every 2 s | OS sessions (WTS on Windows, xrdp on Linux) | nothing | `DesktopView` (watch channel) |
| `AgentMonitor`, one per registered agent (`src/jobs/monitor.rs`) | every 2 s | `GET is_busy_api` of the agent (mTLS, pinned certificate), `DesktopView` | `status`, `status_details` (`test_case_id`, `test_case_name`) of its agent | `AgentSnapshot` (watch channel) |
| `AgentSupervisor` (`src/jobs/supervisor.rs`) | every 2 s, and at once when woken | agents table, `DesktopView` | `status` of the agents **without** a registration | starts and stops monitors and workers |
| `AgentWorker` (`src/jobs/worker.rs`) | test case cycle | `AgentSnapshot` | nothing about the status | — |
| `DesktopKeeper` (`src/jobs/desktop.rs`) | every 5 s, one task per licensed agent | licensed agents, `DesktopView`, RDP password from the store | nothing about the status | — |
| `POST /agent/v1/handshake` | when the agent starts in the desktop | the OS (owner of the socket and of the port) | `port` and `agent_certificate_sha256` of the agent | wakes the supervisor |
| Public API (sessions) | on request | `agents.status` | — | — |

```mermaid
sequenceDiagram
    participant OS as OS desktop sessions
    participant W as Desktop watcher
    participant A as Agent (alyvix_client.py)
    participant E as Internal endpoint
    participant M as AgentMonitor
    participant S as AgentSupervisor
    participant K as DesktopKeeper
    participant Wk as AgentWorker
    participant DB as agents table
    participant API as Public API
    loop every 2 s
        W->>OS: list sessions (WTS / xrdp)
        W-->>M: DesktopView (watch channel)
        W-->>S: DesktopView
        W-->>K: DesktopView
    end
    A->>E: POST /agent/v1/handshake (port, certificate hash)
    E->>DB: port and pinned certificate of the agent the OS identified
    E-->>S: the handshake wakes the supervisor
    S->>M: starts a monitor for the agent
    loop every 2 s
        M->>A: GET is_busy_api (mTLS)
        A-->>M: busy or not, current test case
        M->>DB: status + status_details, only when changed
        M-->>Wk: AgentSnapshot (watch channel)
    end
    S->>DB: connected / disconnected of the agents without a registration, only when changed
    Wk->>Wk: waits on AgentSnapshot until the agent is free, then POST run_api (mTLS)
    K->>OS: only before a takeover, a fresh list, then logoff + RDP connect
    API->>DB: reads agents.status for the clients
```

*How the status of an agent is produced: the watcher reads the OS, the monitor asks the agent, and
only those two kinds of writer touch the status column.*

The watcher is the only part that polls the OS sessions: the monitor, the supervisor and the
keeper all read its `DesktopView`, and the rule "is the desktop of `domain\username` active" is
`DesktopSnapshot::is_active` (`src/desktop/mod.rs`). The keeper queries the OS once more only right
before it takes a desktop over, because that logs the user off and must not rely on a snapshot
that may be a few seconds old.

The rule of the monitor:

| OS desktop of the account | Agent `is_busy_api` | `agents.status` |
| --- | --- | --- |
| none, or not active | any | `disconnected` |
| active | busy | `running` |
| active | not busy, no answer, no agent | `connected` |

- A row is written only when its status or details change.
- Up to 3 timeouts in a row keep the last answer of the agent.
- The connection accepts only the certificate the agent registered: another process on the port is
  simply unreachable. When the agent restarts it registers again (new port and certificate) and the
  supervisor starts a new monitor.
- The worker never reads `agents.status`: it waits on the `AgentSnapshot` in memory. The column is
  for the API and its clients.

Details: [docs/desktop.md](docs/desktop.md#status-written-to-the-database) and
[docs/scheduler.md](docs/scheduler.md).

## Command line

| Command | What it does |
| --- | --- |
| `alyvix-server` | A Windows service, started by the Service Control Manager; the service name says the role (orchestrator, web server or runner). |
| `alyvix-server --orchestrator` | The orchestrator in this terminal, until Ctrl+C. Elevated prompt / root only. On Linux the systemd unit runs it this way. |
| `alyvix-server --webserver` | The web server in this terminal, until Ctrl+C. Elevated prompt / root (or, on Linux, the `alyvix-web` user of the unit). The orchestrator must be running. |
| `alyvix-server --runner` | A runner of the new test cases in this terminal, until Ctrl+C: a place on another machine that executes the runs a server gives it. It needs no elevated prompt, no database and no `config.json`; its settings are in `runner.json`. On Windows and on Linux. See [Runners](docs/alpha.md#runners). The systemd unit of a runner runs it this way. |
| `alyvix-server --configure KEY=VALUE …` | Sets values of `config.json` (elevated / root), with the dotted names of the [table below](#setting-the-values-with-a-command); `KEY=` takes the member away, so that the server uses its default, and a key that is not given stays as it is; `--configure -` reads the pairs from the standard input, one per line. Every other member and the order of the members are kept; the file is written whole, and only when a server would start with it. Prints each changed key (never the password) and how to start the services again. |
| `alyvix-server --setup` | Asks the same keys one by one in the console (elevated / root): Enter takes the value in brackets (the current one, else one found on the machine, else the default), the password is typed without showing it. Shows the changes, asks to confirm, then writes as `--configure` does. Refused when the input is not a console. |
| `alyvix-server --install-service` / `--uninstall-service` | Windows: installs / removes the two services. The installation also removes the services of the previous versions, the older `Alyvix Service` included (stopped first, its program folder kept) with its scheduled task `alyvix_check_service`; the tasks `alyvix_client_*` stay, the orchestrator rewrites them. The removal keeps the configuration, the data and the values left for the installer in the registry. |
| `alyvix-server --install-runner-service` / `--uninstall-runner-service` | Windows, elevated: installs / removes the service `AlyvixRunner`, a runner under its own virtual account. The installation checks `runner.json` and protects the folders it names; the removal keeps them. Not part of `--install-service`. See [A runner on a host](docs/alpha.md#a-runner-on-a-host). |
| `alyvix-server --new-runner-token FILE` | Writes a new enrolment token of a runner into `FILE`, a new file or an empty one (mode `0600` on Linux; on Windows the permissions of its folder), and prints the line `"token_sha256": "…"` for its entry in `runners.json` on the server; the token itself is never printed. Run it on the runner machine, as the runner account on Linux. See [Runners](docs/alpha.md#runners). |
| `alyvix-server --fix-permissions` | Applies again the permissions of every file and folder of Alyvix. |
| `alyvix-server --db-tls-init DIR` | Certificates and configuration lines to turn TLS on in a local PostgreSQL. In the printed `pg_hba.conf` lines (`hostssl` for `<alyvix_server_db_name>`, `postgres` and, only until `--migrate-legacy` is done, `<alyvix_service_old_db_name>`, on `127.0.0.1/32` and `::1/128`), `<db_username>` is `server.database.username` of `config.json`, `<alyvix_server_db_name>` is `server.database.name` (default `alyvix_server`) and `<alyvix_service_old_db_name>` is `alyvix_service`. Details: [SECURITY.md](SECURITY.md#9-database). |
| `alyvix-server --new-master-key` | Encrypts every secret again under a new master key (orchestrator stopped). |
| `alyvix-server --export-secrets FILE` / `--import-secrets FILE` | Disaster recovery: every secret into / from a file encrypted with a passphrase. |
| `alyvix-server --client-rdp --username U [--domain D] [--password P] [--host H] [--width W] [--height H] [--scaling-factor S] [--duration SEC]` | One headless RDP connection (the same client the orchestrator uses), until Ctrl+C or `--duration`. Without `--password` the password is read from standard input, so it does not show in the process list. `--host` defaults to `127.0.0.2`. |
| `alyvix-server --client-rdp --show ... [--keyboard-hook 0\|1]` | The same connection in a window, on Windows and Linux (X11), to see what happens in the session. Keyboard and mouse work as in the Microsoft client; `--keyboard-hook 1` (default) sends Alt+Tab, the Windows key and the other system combinations to the session while the window has the focus. Closing the window disconnects. |
| `alyvix-server --rdp-sessions` | Prints the desktop sessions of this machine as the orchestrator sees them. |
| `alyvix-server --license-request` | Prints the license request (elevated / root). |
| `alyvix-server --import-license FILE` | Validates the license and stores it (elevated / root). The running orchestrator reads it within 10 minutes; the web API activates it at once. |
| `alyvix-server --migrate-legacy [--dry-run] [--force]` | Imports an earlier Alyvix database (`alyvix_service`, version 2.9.0 or later) into the service database; its secrets go to the secrets store. The source database is only read. It uses the clear `server.database.password` of `config.json` when it is there, else the password stored by the orchestrator, so it also works before the first start of the services; stop both services while it runs. Over TLS, so `pg_hba.conf` needs the `hostssl <alyvix_service_old_db_name>` lines of `--db-tls-init`. |

Every admin command is described in [SECURITY.md](SECURITY.md#16-admin-commands).

`--port N` and `--database NAME` override `server.port` and `server.database.name` of `config.json`. The underscore spellings of the options of earlier versions (`--client_rdp`, `--scaling_factor`, …) are accepted too.

`config.json` is read from `%ProgramData%\Alyvix\config.json` on Windows and `/etc/alyvix/config.json` on Linux, unless `ALYVIX_CONFIG_FILE` or `ALYVIX_CONFIG_DIR` is set. The web server certificate is `cert.crt` and `cert.key` under `certs\webserver\from_ca` (a certificate of a recognised CA); without it, the orchestrator creates a self-signed one under `certs\webserver\self_signed` at its first start.

During development Cargo builds and starts it in one step (from an elevated prompt); arguments after `--` go to the binary:

```powershell
cargo run -- --orchestrator
cargo run -- --webserver
cargo run -- --client-rdp --username bot1 --width 1280 --height 800
```

## Configuration

`config.json` with every key the services read. Only `server.database.username`, the database
password (`server.database.password` the first time, or `server.database.password_file`) and
`server.database.ssl_root_cert` are required; every other key has the default shown in the table.
Write it with `alyvix-server --setup` or `--configure` (below), or by hand.

```json
{
  "system": {
    "test_case_path": "C:\\alyvix_testcases",
    "python_home": "C:\\Python314"
  },
  "agents": {
    "rdp_availability_check_period": 8,
    "rdp_disconnection_check_attempts": 3,
    "rdp_disconnection_check_period": 2,
    "delay_start": 3
  },
  "orchestrator": {
    "port": 7443
  },
  "server": {
    "database": {
      "username": "alyvix",
      "password": "written once in clear text, encrypted by the orchestrator",
      "host": "localhost",
      "port": 5432,
      "name": "alyvix_server",
      "pool_size": 10,
      "ssl_root_cert": "C:\\ProgramData\\Alyvix\\pg\\root.crt"
    },
    "web_api": {
      "timeout_ext_to_int": 60
    },
    "log_level": "error",
    "access_log": false,
    "webapi_payload_MB": 10,
    "port": 443
  }
}
```

| Key | Default | Meaning |
| --- | --- | --- |
| `system.test_case_path` | empty | Folder of the test case files: the orchestrator keeps one sub-folder per tenant in `tenants/` (and `tenants/generic` for agents without a tenant), each usable only by that tenant's agents. Empty: no test case runs. |
| `system.python_home` | empty | Folder of the Python executable of Alyvix (`python.exe` on Windows, `python3` on Linux; for example the `bin` folder of a virtualenv). It is used by the logon task that starts the agent and, reading `site-packages/alyvix-*.dist-info/METADATA`, for the `alyvix_core_version` of the global settings (`null` when Alyvix is missing). Empty: the logon task uses `python.exe` on `PATH` (Windows) or `/usr/bin/python3` (Linux), and `alyvix_core_version` is `null`. It must be writable only by administrators / root. |
| `agents.rdp_availability_check_period` | 8 | Seconds between two checks of an agent desktop that is connected. |
| `agents.rdp_disconnection_check_attempts` | 3 | Checks that must find the desktop not active before the orchestrator connects it. |
| `agents.rdp_disconnection_check_period` | 2 | Seconds between those checks. |
| `agents.delay_start` | 3 | Seconds between the first connections of two agents. |
| `orchestrator.port` | 7443 | Port of the orchestrator's internal endpoint, always on 127.0.0.1. |
| `server.database.username` | required | PostgreSQL user. |
| `server.database.password` | required once, unless `password_file` is set | Password of that user, in clear text. At its next start the orchestrator replaces it with `encrypted_password`; write `password` again to change it. The web server refuses to start while it is in clear text. |
| `server.database.encrypted_password` | written by the orchestrator | The password encrypted with the master key of the secrets store. |
| `server.database.password_file` | none | A file that holds the password and nothing else. It takes the place of `password` and `encrypted_password`, which are then an error. The orchestrator reads it at every start, stores the password nowhere else and never rewrites `config.json`. Linux (a secret mounted by a container platform): the file is only read, and the orchestrator refuses to start unless it belongs to root and gives no right to the group and to the others (mode 0400 or 0600, for example). Windows: at its next start the orchestrator encrypts the file with DPAPI, so a copy of it is useless on another machine, and lets only administrators read it; write the clear password in the file again to change it. See [SECURITY.md](SECURITY.md#the-database-password-in-its-own-file). |
| `server.database.ssl_root_cert` | required | CA certificate of the PostgreSQL server certificate. TLS with a verified certificate is mandatory (see `--db-tls-init`). |
| `server.database.host` | `localhost` | PostgreSQL host; it must be a name of the server certificate. |
| `server.database.port` | 5432 | PostgreSQL port. |
| `server.database.name` | `alyvix_server` | Database of the services; created by the orchestrator when missing. `--database` overrides it. |
| `server.database.pool_size` | 10 | Maximum number of database connections of each service. |
| `server.web_api.timeout_ext_to_int` | 60 | Timeout, in seconds, of the requests to the agents. |
| `server.log_level` | `error` | `error`, `debug` or `off`. Any other value means `error`. |
| `server.access_log` | `false` | Print one line per HTTP request on the console (not stored in the `log` table). |
| `server.webapi_payload_MB` | 10 | Largest answer of the measure routes of the old test cases, in MB. The largest request body is fixed at 64 MiB. |
| `server.tenant_storage_quota_mb` | 51200 | Disk space that a tenant may use in the database, in MiB, when it has no quota of its own; 0 is no limit (see `wiki/Configuration.md`, "Storage quota of a tenant"). |
| `server.port` | 443 | HTTPS port of the web server. `--port` overrides it. |
| `alpha.enabled` | `false` | Turns on the new test cases, which run headless. While it is `false` the server works exactly as before. See [The new test cases](docs/alpha.md). |
| `alpha.runtime_home` | empty | Folder of the Python executable of the runtime of the new test cases, apart from `system.python_home`. Today it is only read to report the version of the runtime: the server runs no new test case on its own machine, every run goes to a runner. |
| `alpha.run_time_limit_minutes` | `30` | The longest time of one run of a new test case. After it the run is killed and stored as failed. See [The scheduler](docs/alpha.md#the-scheduler). |
| `alpha.identity_provider` | missing | An identity provider (OpenID Connect) whose tokens the routes of the new test cases take too: `issuer`, `jwks_url`, `audience`, `mapping`. See [A second issuer of signed tokens](docs/alpha.md#a-second-issuer-of-signed-tokens). |
| `alpha.runner.listen` | empty | Address and port where the orchestrator listens for runners of the new test cases. Empty: no runner can connect. Only the runners declared in `runners.json`, next to `config.json`, are accepted. The callers that the endpoint turns away are not logged one by one at the default level: the log gets one `error` line every ten minutes with their count, and each caller is a line at the level `debug`. See [Runners](docs/alpha.md#runners). |

`agents` was called `sessions` before: that name is still read. `server.jwt_bypass_address` no
longer exists (every request needs a token); when it is still in the file, it is ignored with a
warning. For the `agents` keys zero means the default.

Every key can also be set with an environment variable: `ALYVIX_` plus the path in upper case, with
`__` between the levels, for example `ALYVIX_SERVER__DATABASE__NAME` or `ALYVIX_SYSTEM__PYTHON_HOME`.
The database password is the exception: it is never read from the environment, and neither is
`server.database.password_file`. The command line options win over both.

### Setting the values with a command

`alyvix-server --configure KEY=VALUE …` and `alyvix-server --setup` (from an elevated prompt or as
root) set these keys, and no other ([src/setup.rs](src/setup.rs)). The Windows installer passes
each one with the name of its property; on Windows the orchestrator writes, at every start, the
same values but the password under `HKLM\SOFTWARE\Alyvix\Server\Setup`, so that the installer can
propose them again (see [SECURITY.md](SECURITY.md#the-values-left-for-the-installer)).

| Key | Value | Installer property |
| --- | --- | --- |
| `system.python_home` | text | `PYTHON_HOME` |
| `system.test_case_path` | text | `TEST_CASE_PATH` |
| `server.database.host` | text | `DB_HOST` |
| `server.database.port` | port, 1 to 65535 | `DB_PORT` |
| `server.database.name` | text | `DB_NAME` |
| `server.database.username` | text | `DB_USERNAME` |
| `server.database.password` | text, never printed; written in clear, encrypted by the orchestrator at its next start; it removes `encrypted_password` and `password_file` | `DB_PASSWORD` (not in the registry) |
| `server.database.ssl_root_cert` | text | `DB_SSL_ROOT_CERT` |
| `alpha.enabled` | `true` or `false` (`1` or `0` are taken too) | `ALPHA_ENABLED` (`1` or `0`) |
| `alpha.runtime_home` | text | `RUNTIME_HOME` |
| `alpha.runner.listen` | text | `RUNNER_LISTEN` |
| `server.port` | port | `SERVER_PORT` |
| `orchestrator.port` | port | `ORCHESTRATOR_PORT` |
| `server.log_level` | `error`, `debug` or `off` | `LOG_LEVEL` |

A key that is not in the table, a value of the wrong type or a text with a control character is
refused, naming the key, and nothing is written. An empty value (`KEY=`) takes the member away, so
that the server uses its default; the password cannot be taken away like this, only replaced. A
missing `config.json` is created. A password given on the command line is seen by
the other local users while the command runs: `--setup` asks it without showing it, and
`--configure -` reads the `KEY=VALUE` pairs from the standard input, one per line (the Windows
installer passes its answers this way).

```sh
sudo alyvix-server --configure server.database.username=alyvix server.database.host=127.0.0.1 \
    server.database.ssl_root_cert=/etc/alyvix/db-root.crt
```

The agent script is `<service home>/alyvix_client/alyvix_client.py`. On Windows the service home is
the parent of the folder of the executable, on Linux `/usr/lib/alyvix`; `ALYVIX_SERVICE_HOME`
overrides both. Its source is the folder `alyvix_client` of this repository, with the list of the
Python packages it needs beside Alyvix (`requirements.txt`); the Linux packages install it.

## Installing the services

Windows: the workflow [installer.yml](.github/workflows/installer.yml) builds an `.msi`
([packaging/windows](packaging/windows/README.md)) and keeps it for 7 days as an artifact of the
run. Its pages ask the settings, proposing the installed values or what they find on the
machine; it writes `config.json` with `--configure -`, registers the services with
`--install-service` and starts them. The same package upgrades, changes and removes the server.

By hand, from an elevated prompt (see [SECURITY.md](SECURITY.md#12-services) for what it sets):

```powershell
& "C:\Program Files\Alyvix\server\alyvix-server.exe" --setup
& "C:\Program Files\Alyvix\server\alyvix-server.exe" --install-service
Start-Service AlyvixOrchestrator, AlyvixWebServer
```

Linux: the workflow [packages.yml](.github/workflows/packages.yml) builds a `.deb` and an `.rpm`
([nfpm.yaml](packaging/linux/nfpm.yaml)) for Ubuntu 22.04 and 24.04, Debian 12 and 13 and
Enterprise Linux 9, and keeps them for 7 days as artifacts of the run. Install the file with the
package manager, which brings the libraries it needs:

```sh
sudo apt-get install ./alyvix-server_<version>-1_amd64.deb     # Ubuntu, Debian
sudo dnf install ./alyvix-server-<version>-1.x86_64.rpm        # Enterprise Linux
```

The package installs the executable in `/usr/lib/alyvix/server` (and `/usr/bin/alyvix-server`),
the agent, [alyvix-orchestrator.service](packaging/linux/alyvix-orchestrator.service),
[alyvix-web-server.service](packaging/linux/alyvix-web-server.service),
[alyvix-runner.service](packaging/linux/alyvix-runner.service),
[sysusers.d/alyvix.conf](packaging/linux/sysusers.d/alyvix.conf),
[tmpfiles.d/alyvix.conf](packaging/linux/tmpfiles.d/alyvix.conf) and the public keys of the
license service in `/etc/alyvix/certs/alyvix`; it creates the accounts and the folders, enables
no service and prints the next step, `alyvix-server --setup`. Then
`systemctl enable --now alyvix-orchestrator alyvix-web-server`. An upgrade restarts the services
that were running; a removal keeps `/etc/alyvix` and `/var/lib/alyvix`, and only `apt-get purge`
deletes them.

Before the first start: enable TLS on PostgreSQL and write `config.json` with `--setup`,
`--configure` or by hand (see the [installation checklist](SECURITY.md#17-installation-checklist)).

A runner of the new test cases on a host that is not a container is a service of its own:
`--install-runner-service` on Windows, [alyvix-runner.service](packaging/linux/alyvix-runner.service)
on Linux. The server accepts only the runners that `runners.json` of its configuration folder
declares, each with the SHA-256 of a token that `--new-runner-token` makes on the runner machine;
there is no step in the API. The steps are in [A runner on a host](docs/alpha.md#a-runner-on-a-host).

## Containers

Two images come from [packaging/container/Dockerfile](packaging/container/Dockerfile) with the same
executable: `alyvix-server` (the orchestrator and the web server) and `alyvix-runner` (a runner with
the runtime and its browser). [compose.yaml](packaging/container/compose.yaml) starts PostgreSQL 18
with TLS, the server and one runner; the Helm chart is in [packaging/helm/alyvix](packaging/helm/alyvix/README.md).
The short way needs no compiler: edit [packaging/container/images.env](packaging/container/images.env),
then run `build-images.sh` and `sudo start.sh` of the same folder; with `RUNNER_TENANT` set,
`start.sh` also makes the token of the runner and declares it to the server.
How to build, configure and start them, how a runner is enrolled, which volumes to protect and what
the workflow `containers.yml` checks: [docs/containers.md](docs/containers.md).

## Building

The timeperiods are evaluated in-process by the `timeperiod` crate, kept in the private Würth Phoenix repository [siwuerthphoenix/timeperiod](https://bitbucket.org/siwuerthphoenix/timeperiod) (branch `develop`).

`Cargo.toml` references the crate as a path dependency, so the repository must be cloned **next to** this one, with the folder name `siwuerthphoenix-timeperiod`:

```text
<workspace>/
├── alyvix-server/                  # this repository
└── siwuerthphoenix-timeperiod/     # git clone https://bitbucket.org/siwuerthphoenix/timeperiod.git siwuerthphoenix-timeperiod
```

```powershell
git clone --branch develop https://bitbucket.org/siwuerthphoenix/timeperiod.git ../siwuerthphoenix-timeperiod
cargo build --release
```

Do not use `--recurse-submodules`: the `continuous-integration` submodule of that repository is not needed to build the crate. It is also the reason why the crate is not a `git` dependency in `Cargo.toml`: Cargo always fetches the submodules of a git dependency, and that submodule is not readable without Würth Phoenix CI access (HTTP 403). A CI pipeline only needs read access to the `timeperiod` repository and the same clone step before `cargo build`.

To use a newer version of the crate, run `git pull` in `siwuerthphoenix-timeperiod` and rebuild. The tested version is commit `600cd86` of `develop` (January 2026, edition 2024, `chrono-tz` 0.10). It needs Rust 1.88 or newer.

The new test cases (`docs/alpha.md`) read report files and screenshot stores with two crates of the Alyvix runtime, `alyvix-format` and `alyvix-imgstore`. They are path dependencies too, so the runtime repository must be cloned next to this one with the folder name `alyvix-alpha`:

```text
<workspace>/
├── alyvix-server/                  # this repository
├── siwuerthphoenix-timeperiod/
└── alyvix-alpha/                   # the Alyvix runtime; only native/crates/ is used
```

`alyvix-imgstore` builds the WebP encoder from C sources, so a C compiler is needed. A test of the server reads a report of `alyvix-alpha/alyvix/spec/fixtures/`. The path is a temporary choice: it follows whatever is checked out in that folder, and it becomes a Git dependency pinned by revision when the runtime repository has its final address.

### Timeperiods, time zones, and the `24:00` bug

The ranges of a timeperiod are **wall-clock times of the machine that runs `alyvix-server`**. `08:00-18:00` means from 8 to 18 as shown by the server clock, whatever the time zone of the machine is (`+02:00`, `+01:00`, `UTC`, …). The time zone of the agents does not matter: the server decides, both before a run and when the measures arrive. When the agents work in another time zone, write the ranges in the server's time.

On daylight saving days the clock rules too. In spring the hour that is skipped (02:00-03:00 in Europe) never happens, so it is never inside. In autumn the hour that repeats is inside both times when the range covers it.

**The bug.** `parse_time_period` in the `timeperiod` crate (still present in commit `600cd86`) computes the end `24:00` like this: start of the day + 24 hours, then set the time to `00:00`. With a real time zone such as `Europe/Rome`, the last Sunday of October has 25 hours. Start + 24 hours is 23:00 of the **same** day, and setting the time to `00:00` goes back to the start of that day. So `00:00-24:00` covers **0 hours** on that day. The days of 23 and 24 hours are correct.

**How `alyvix-server` avoids it** (`evaluate_at` in `src/integrations/timeperiods.rs`):

1. It reads the local wall-clock time (`Local::now().naive_local()`), which already includes the offset of the machine.
2. It uses that date and time as if they were UTC, and asks the library for the current day only, from `00:00` to the next `00:00`, with the time zone `UTC`.
3. In UTC every day has exactly 24 hours, so `24:00` is always the next midnight. `now` is inside when `from <= now < to`.

Rules for future changes:

- Never pass the real time zone (`Europe/Rome`, `Local`, …) to `parse_time_period`. Only `chrono_tz::UTC`, with wall-clock times mapped to UTC.
- Do not go back to `23:59:59` as the end of the day. The next midnight with an excluded end is exact.
- When the crate is updated, run `cargo test`. `end_of_day_ranges_up_to_the_last_millisecond` checks `00:00-24:00` on every day of a year, the change days included. `ranges_follow_the_clock_of_the_machine` checks the same instant on machines at `+02:00`, `UTC`, and `-01:00`.

> **License check pending.** The package spec of `timeperiod` (`timeperiod.spec`) declares **GPL v3**. Before, the crate ran as a separate executable. Now it is statically linked into `alyvix-server`. Confirm with the owners of both projects that this is allowed for the way `alyvix-server` is distributed.

## Where to make a change

The reading rule is always the same: **routes in `src/api`**, **JSON bodies in `src/schemas`**, **rules in `src/services`**, **shared queries in `src/repositories`**, **static tables in `src/entities`**. Background jobs, the two roles and external clients sit outside that chain.

| If you need to change… | Open |
| --- | --- |
| Start order, jobs and shutdown of the orchestrator | `src/orchestrator/mod.rs` |
| Start of the web server, its HTTPS certificate | `src/webserver/mod.rs` |
| The internal endpoint: routes, who may call them, agent checks | `src/orchestrator/endpoint.rs`, messages in `src/internal_api.rs`, client in `src/webserver/orchestrator.rs` |
| Who owns a loopback connection (Windows table, Linux `/proc`) | `src/platform/peer.rs` |
| Accounts (SID / uid), web server account, admin check | `src/platform/identity.rs` |
| Permissions of files and folders | `src/platform/acl.rs`, the table in `src/orchestrator/permissions.rs` |
| The secrets store, the master key, the envelope | `src/secrets/` |
| The internal CA, certificates, pinning, TLS configurations | `src/pki.rs` |
| `encrypted_password` of `config.json` | `src/config.rs` |
| Moving the secrets of the previous version (upgrade) | `src/orchestrator/upgrade.rs` |
| Admin commands (services, permissions, master key, export/import) | `src/commands.rs` |
| Command line | `src/main.rs` |
| `--configure` and `--setup`: the keys they set, what they propose | `src/setup.rs`, what is found on the machine in `src/platform/detect.rs` |
| The Windows installer: its pages, its steps, its check | `packaging/windows/` ([README](packaging/windows/README.md)), workflow `installer.yml` |
| The Linux packages | `packaging/linux/`, workflow `packages.yml` |
| Windows services, systemd notification | `src/service/windows.rs`, `src/service/systemd.rs` |
| When an agent gets an RDP connection, retries, logoff | `src/jobs/desktop.rs` |
| Tenant folders, their names and permissions | `src/jobs/folders.rs` |
| OS sessions and logoff (WTS, xrdp) | `src/desktop/wts.rs`, `src/desktop/xrdp.rs` |
| The RDP client (resolution, scaling, keyboard layout) | `src/desktop/rdp.rs` |
| The window of `--client-rdp --show`, keyboard in the window | `src/desktop/viewer/` |
| The logon task of the agent and its arguments | `src/desktop/logon_task/` |
| Server id creation | `src/platform/mod.rs`, `src/platform/windows.rs`, `src/platform/unix.rs` |
| Which agents have a monitor and which have a worker | `src/jobs/supervisor.rs` |
| Sending test cases to the agent, pauses, waits, the timeperiod check before a run, the test case key | `src/jobs/worker.rs` |
| How a timeperiod is evaluated (inside or outside "now"), the timeperiod hash | `src/integrations/timeperiods.rs` |
| The `is_busy` poll, `connected` / `running` / `disconnected` | `src/jobs/monitor.rs` (OS state: `src/jobs/desktop.rs`) |
| HTTPS calls to the agent (`run_api`, `stop_api`, `break_api`, `is_busy_api`, screenshot) | `src/integrations/agent.rs` |
| Agents of the API (sessions): create, update, password, screenshot | `src/api/sessions.rs`, `src/services/agents.rs` |
| Which ids the license covers | `src/repositories/agents.rs` (`licensed_ids`, `first`) and `src/license/mod.rs` |
| License payload and expiration | `src/license/crypto.rs` |
| Measure ingest and queries (runs, dates, runcode) | `src/services/measures.rs` |
| DDL and SQL of the `performances_<id>` tables | `src/db/performances.rs` |
| Sending measures to NATS / OTEL after the commit | `src/services/publication.rs`, then `src/integrations/nats.rs` and `src/integrations/otel.rs` |
| Measure and log retention, vacuum; the retention of the runs of the new test cases | `src/services/cleaner.rs`, `src/alpha/retention.rs` |
| What lands in the `log` table and in the fallback file | `src/logging.rs` |
| CRUD for test cases, tags, timeperiods, tenants | `src/api/testcases.rs` or `src/api/catalog.rs`, logic in `src/services/catalog.rs` |
| Global settings, NATS/OTEL channels, reading logs from the API | `src/api/admin.rs`, `src/services/admin.rs` |
| JWT, roles, who may read or write a tenant | `src/auth/mod.rs`; the identity provider of the new test cases in `src/auth/issuer.rs` |
| CORS, dead API versions, authentication of every request | `src/api/middleware.rs` |
| Body validation and 422 messages | `src/api/extract.rs`, lenient conversions in `src/schemas/lax.rs` |
| Schema of the static tables | `src/entities/*.rs` and `migration/src/` |
| Database connection (TLS), creation, migrations | `src/db/mod.rs`, `src/db/bootstrap.rs`, `src/db/tls_init.rs` |
| Import of an earlier database (`--migrate-legacy`) | `src/db/legacy.rs` |
| Paths of config, certificates, secrets, static files, logs | `src/platform/paths.rs` |
| `config.json` values and `ALYVIX_*` variables | `src/config.rs` |
| The new test cases (`alpha.enabled`): routes of `/alpha/v1`, what the machine can do | `src/alpha/` (`api/`, `schemas.rs`, `capabilities.rs`) |
| Tables of the new test cases (schema `alpha`), their migrations, the month partitions of the runs | `migration/src/alpha/`, `src/alpha/db.rs`, `src/alpha/entities/`, `src/alpha/repositories/` |

## Chapters

- [Security](SECURITY.md) — the two services, channels, secrets, PKI, tenant isolation, permissions, upgrade, disaster recovery.
- [Desktop sessions](docs/desktop.md) — RDP keeper, retries, status from the OS, logon tasks, server id.
- [Agent scheduler](docs/scheduler.md) — supervisor, worker, monitor, controls, license, timeperiods.
- [API, JWT, and authentication](docs/api.md) — public API, roles, write-only secret fields.
- [Data, logs, and cleanup](docs/data.md) — tables, `lax.rs`, `legacy.rs`, cleaner.
- [Measures, NATS, OpenTelemetry, license, and blocking code](docs/integrations.md) — publication, timeperiod evaluation, `spawn_blocking`.
- [The new test cases](docs/alpha.md) — the switch `alpha.enabled`, `src/alpha`, the capabilities of the machine, `/alpha/v1`, the schema `alpha` of the database and its tests.
- [The package allow list](docs/packages.md) — for administrators: why a tenant has a list of the Python packages its test cases may use, how to make it with pip-compile or uv, send it, change it, and what each refusal means.
- [The Windows installer](packaging/windows/README.md) — the one-writer rule, what a run does, the answers, what happens when a step fails, how it is built.
- [Containers](docs/containers.md) — the two images, Compose, the Helm chart, enrolment of a runner container, volumes, capabilities, the filter of the browser sandbox, what the workflow checks.

OpenAPI and Swagger UI (no authentication): `/v6/openapi.json` and `/v6/apidocs`.

## License

Alyvix allows you to automate and monitor all types of applications.
Copyright (C) 2026 Alan Pipitone

This program is free software: you can redistribute it and/or modify it under the terms of the GNU Affero General Public License as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version.

This program is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU Affero General Public License for more details.

You should have received a copy of the GNU Affero General Public License along with this program. If not, see <https://www.gnu.org/licenses/>. The full text is in [LICENSE](LICENSE).

Each source file carries only a short [SPDX](https://spdx.dev/learn/handling-license-info/) header (copyright holder and license identifier); this section and `LICENSE` hold the full notice.

- Developer: Alan Pipitone (Violet Atom) - <http://www.violetatom.com/>
- Supporter: Würth IT Italy - <https://www.wuerth-it.it/>
- Official website: <http://www.alyvix.com/>
