# Alyvix Server security

This document explains how Alyvix Server protects credentials, tenants and its own processes, on
Windows and on Linux. It describes what the code does today; the last section lists what is not
done yet and the limits of the design.

Contents:

1. [What is protected](#1-what-is-protected)
2. [Architecture and trust boundaries](#2-architecture-and-trust-boundaries)
3. [Identities and privileges](#3-identities-and-privileges)
4. [Channels: encryption and authentication](#4-channels-encryption-and-authentication)
5. [The orchestrator's internal endpoint](#5-the-orchestrators-internal-endpoint)
6. [The agents](#6-the-agents)
7. [Secrets](#7-secrets)
8. [The internal PKI](#8-the-internal-pki)
9. [Database](#9-database)
10. [Tenant isolation](#10-tenant-isolation)
11. [File and folder permissions](#11-file-and-folder-permissions)
12. [Services](#12-services)
13. [Logging](#13-logging)
14. [Upgrade from the previous version](#14-upgrade-from-the-previous-version)
15. [Disaster recovery](#15-disaster-recovery)
16. [Admin commands](#16-admin-commands)
17. [Installation checklist](#17-installation-checklist)
18. [Limits and open items](#18-limits-and-open-items)

## 1. What is protected

| Goal | How |
| --- | --- |
| No secret in clear text in the database, in configuration files, in logs or in dumps | Secrets live only in the orchestrator's encrypted secrets store; the database has no secret column; logs print `********`. One exception, chosen by the admin, on Linux: a database password file that a container platform mounts (see [section 7](#the-database-password-in-its-own-file)). |
| Agent accounts cannot read secrets, other agents' data or other tenants' data | The secrets store is readable only by SYSTEM/root and Administrators; each tenant folder only by that tenant's agent accounts; the orchestrator binds every agent request to the agent's own tenant. |
| Nobody bypasses authentication | JWT on every public API request, from every address; the internal endpoint identifies callers through the OS; agents accept only callers with a client certificate of the internal CA. |
| Every message is encrypted, also on localhost | TLS on the public API, on the internal endpoint, towards the agents, towards PostgreSQL (certificate verified), towards NATS and OpenTelemetry. RDP is TLS/CredSSP. |
| Taking over the web server does not give the critical data | The web server is a separate, non-admin process. It never receives RDP passwords, test case keys, NATS keys or OpenTelemetry credentials. |
| Everything is automatic | The orchestrator creates the folders, the permissions, the internal CA, the certificates and encrypts the database password at its start. |
| Same design on Windows and Linux | Every mechanism has a Windows and a Linux implementation (see each section). |

## 2. Architecture and trust boundaries

One executable (`alyvix-server` / `alyvix-server.exe`) runs as two services:

- the **Alyvix Orchestrator**, with full rights: it holds every secret and does every job that needs
  them (desktops, agents, scheduling, publication, tenant folders, license);
- the **Alyvix Web Server**, without rights: it serves only the public API.

```mermaid
flowchart LR
    subgraph OUT[Network]
        UI[UI and API clients]
    end
    subgraph HOST[Alyvix host]
        subgraph WEB["Alyvix Web Server<br/>NT SERVICE\AlyvixWebServer / alyvix-web"]
            API[Public API v4, v5, v6<br/>JWT on every request]
        end
        subgraph ORC["Alyvix Orchestrator<br/>LocalSystem / root"]
            EP[Internal endpoint<br/>127.0.0.1:7443]
            JOBS[Desktop keeper, monitors, workers,<br/>publication, cleaner, folders]
            STORE[(Secrets store)]
        end
        A1["Agent of tenant A<br/>runs as its OS account"]
        A2["Agent of tenant B<br/>runs as its OS account"]
        TF[("test_case_path/tenants/*")]
    end
    PG[(PostgreSQL<br/>no secrets)]
    EXT[NATS / OpenTelemetry<br/>of each tenant]
    UI -- "HTTPS + JWT" --> API
    API -- "TLS (internal CA), caller identified by the OS" --> EP
    API -- "mTLS, role web server:<br/>stop, break, screenshot" --> A1
    JOBS -- "mTLS, role orchestrator:<br/>run, is busy, stop, break, screenshot" --> A1
    A1 -- "TLS (internal CA), caller identified by the OS:<br/>handshake, measures, log" --> EP
    A2 -- "same" --> EP
    JOBS -- "RDP over TLS / CredSSP" --> A2
    API -- "TLS verify-full" --> PG
    JOBS -- "TLS verify-full" --> PG
    JOBS -- "TLS with the tenant's credentials" --> EXT
    STORE -. "decrypted in memory only" .-> JOBS
    A1 -- "read / write" --> TF
```

*The two services, the agents and every channel between them. Each arrow names how the caller is
authenticated. Only the orchestrator reads the secrets store.*

Trust boundaries, from the most to the least exposed:

1. **The network** reaches the web server's HTTPS port and, when runners are on
   (`alpha.runner.listen`), the runner endpoint of the orchestrator, which takes only the runners
   that `runners.json` declares: an enrolment with a token whose SHA-256 is in that file, which
   works once, and otherwise only the certificate of an enrolled runner. Compose does
   not publish the runner endpoint on the host, and in the Helm chart only the runner pods of the
   release reach it (see [Containers](#containers)).
2. **The web server** is assumed to be the first target. It runs without administrator rights and
   holds no secret except, in memory, the database password and its own client certificate.
3. **The agents** run arbitrary test cases inside desktops of ordinary accounts, one or more
   tenants per machine. An agent account is not trusted with anything outside its tenant.
4. **The orchestrator** is trusted with everything. It listens only on the loopback interface.
5. **Administrators / root** of the machine can read everything (see [section 18](#18-limits-and-open-items)).

## 3. Identities and privileges

| Party | Windows | Linux | Rights |
| --- | --- | --- | --- |
| Orchestrator (service) | `LocalSystem`, service `AlyvixOrchestrator` | `root`, unit `alyvix-orchestrator.service`, with seven capabilities and `NoNewPrivileges` (section 12) | Everything; it must read the secrets store, log off desktops, read other users' processes, set ACLs. |
| Orchestrator (by hand) | Elevated prompt: `alyvix-server --orchestrator` | `sudo alyvix-server --orchestrator` | It refuses to start without Administrators / root. |
| Web server (service) | Virtual account `NT SERVICE\AlyvixWebServer`, not in Administrators, only `SeChangeNotifyPrivilege` | User `alyvix-web`, only `CAP_NET_BIND_SERVICE` | Read its configuration, write its log folder, listen on its port. |
| Web server (by hand) | Elevated prompt: `alyvix-server --webserver` | `sudo` (or as `alyvix-web`) | The orchestrator accepts it only from an administrator or the service account. |
| Runner (service, on its own host) | Virtual account `NT SERVICE\AlyvixRunner`, not in Administrators, only `SeChangeNotifyPrivilege` | User `alyvix-runner`, no capability, `NoNewPrivileges` | Read its settings and the runtime, write its state, work and log folders, start the runtime. |
| Agent | The OS account of the agent (local or domain) | The OS account of the agent (local or SSSD) | Its desktop, its private folder, its tenant folder. |
| Admin commands | Elevated prompt | root | See [section 16](#16-admin-commands). |

**Why the runner has an account of its own.** A runner starts the programs of the folder that
`runtime_home` of its `runner.json` names, and the code of the test cases runs with its account.
As LocalSystem or root, whoever could change that file or that folder, or take a run over, would
own the machine. So the runner never runs with those rights: on Linux `--runner` refuses to start
as root, its service has an account that is
not an administrator and has no privilege, and `--install-runner-service` refuses a `runner.json`
that an account other than the Administrators and SYSTEM can change (see
[A runner on a host](docs/alpha.md#a-runner-on-a-host)). The orchestrator, which is LocalSystem or
root, still never starts a program from a path that a configuration value chooses.

An account is compared by its **SID** on Windows and its **uid** on Linux, never by its name:
`.\bot` and `HOST\bot` are the same account, a domain account and a local account with the same
name are not.

## 4. Channels: encryption and authentication

| From | To | Transport | How the server is verified | How the caller is verified |
| --- | --- | --- | --- | --- |
| Browser / API client | Web server | HTTPS (`server.port`, default 443) | Web server certificate (`certs/webserver`) | JWT (RS512, `exp` required) on every request; roles from `mapping.json` |
| Web server | Orchestrator | HTTPS on `127.0.0.1:<orchestrator.port>` | Certificate of the internal CA (`ca.crt`) | The OS: socket owner = web server account or an elevated administrator, same executable, same SHA-256; on Windows also the proof of the account |
| Agent | Orchestrator | HTTPS on `127.0.0.1:<orchestrator.port>` | Certificate of the internal CA (`ca.crt`) | The OS: socket owner = the OS account of exactly one agent; on Windows also the proof of the account |
| Orchestrator | Agent | HTTPS on `127.0.0.1:<agent port>` | The SHA-256 of the agent certificate registered at the handshake (pinning) | Client certificate of the internal CA, CN `alyvix-orchestrator` |
| Web server | Agent | HTTPS on `127.0.0.1:<agent port>` | Pinning, as above | Client certificate of the internal CA, CN `alyvix-web-server` |
| Orchestrator, web server | PostgreSQL | TLS, always, also on localhost | `server.database.ssl_root_cert` and the host name (`verify-full`) | Database user and password |
| Orchestrator | NATS | TLS | The channel's CA certificate | The channel's client certificate and key |
| Orchestrator | OpenTelemetry | HTTPS, when the endpoint of the channel starts with `https://` | The channel's CA certificate | The channel's `Authorization` header |
| Orchestrator | Desktop (RDP) | Windows: CredSSP (NLA) only. Linux: TLS | Windows: the listener of the port is a service of Windows, and the server proves that it knows the password before it gets it. Linux: the listener of the port belongs to the system | The agent account's password |

The RDP client (IronRDP) refuses "Standard RDP Security" (RC4) and fails when the server picks a
protocol it did not offer. The certificate of the RDP server is not checked (it is one that the
machine made for itself), so what protects the password of the agent account is this:

- **Windows**: to the Remote Desktop of the machine the client offers only Network Level
  Authentication (CredSSP). The password is sent only after the server has proved that it knows
  it, so a program that only listens on the port (while Remote Desktop is stopped, for example)
  never gets it. Such a program would still get a proof made from the password (an NTLM
  response), which can be attacked off line; next to the Remote Desktop Services nobody else
  can listen on the port, but every user can while they are stopped. So before each connection
  the orchestrator reads who listens on the port, and connects only when somebody does and
  every listener runs as a service account of Windows (the system, the local service or the
  network service). Otherwise the session is not opened and the log says who holds the port. A
  Remote Desktop that an administrator has set to refuse NLA (`SecurityLayer` 0) cannot be used.
- **Linux**: xrdp has no such proof and gets the password over TLS (`xrdp.ini` must allow it:
  `security_layer=tls`, or `negotiate` with a certificate). Port 3389 can be opened by every user
  while xrdp does not run, so before each connection the orchestrator reads who listens on it:
  it connects only when somebody does and every listener belongs to root or to the account
  `xrdp`. As long as that one listens, the kernel lets nobody else take the port.
  Otherwise the session is not opened and the log says who holds the port.

### Start of the web server

```mermaid
sequenceDiagram
    autonumber
    participant W as Web server
    participant O as Orchestrator
    participant OS as Operating system
    participant DB as PostgreSQL
    W->>W: config.json has "password" in clear text? then refuse to start
    W->>O: TLS (verify ca.crt) POST /web/v1/register
    O->>OS: who owns the client socket?
    OS-->>O: PID, account, executable, start time
    O->>O: account allowed? same executable path? same SHA-256?
    O-->>W: client certificate and key for the agents (memory only)
    W->>O: GET /web/v1/database-password
    O-->>W: password (memory only)
    W->>DB: TLS verify-full, then wait until no migration is pending
    W->>W: listen on server.port
```

*The web server reads no secret file: it gets the two values it needs from the orchestrator, which
checks it first. It retries every step with a growing delay (1 to 30 seconds), so the start order
does not matter.*

### Clients that hold the web server busy

What the web server does so that a few clients cannot stop it for the others
(`src/webserver/mod.rs`, `src/api/middleware.rs`, `src/alpha/api/mod.rs`):

| What a client does | What the web server does |
| --- | --- |
| Opens a connection and does not finish the TLS handshake | Closes it after 10 seconds |
| Sends nothing, or headers that never end, also between two requests of one connection | Closes it after 30 seconds. For this it speaks HTTP/1.1 only, as the servers before it did |
| Opens many connections | On Linux the service may hold 65536 open files (`LimitNOFILE`), not the 1024 of the default |
| Sends a body without a valid token | Answers 401 and does not read the body |
| Sends many large bodies at once (over 1 MiB, or of a size not stated) | Reads 8 at a time; a body is at most 64 MiB. The others wait up to 30 seconds, then get 503 with `Retry-After` (`server_busy` in `/alpha/v1`) |
| Uploads many test case files or report files at once | Unpacks 4 at a time, because an unpacked file takes memory however small it is: a test case up to 256 MiB, a report up to 512 MiB and its screenshots as pixels on top. The others wait in the same way. A turn ends with the work, not when the caller leaves |
| Uploads a report with pictures made to cost time: very many, or very large ones of one colour, which are a few bytes each | Refuses it before any picture is decoded: at most 10 000 screenshots, 50 megapixels each, 8 000 megapixels together |
| Downloads many screenshots or report files at once, each built again in memory | Builds 8 at a time. The others wait in the same way |

A caller with a valid token can still take every turn of the large uploads with slow ones, and
the others then wait or get 503; the requests with a small body are not touched. The log shows
whose token it is.

## 5. The orchestrator's internal endpoint

The orchestrator listens only on `127.0.0.1:<orchestrator.port>` (default `7443`), with a
certificate of the internal CA. It never asks a caller who it is: for **every request** it asks the
OS which process owns the client end of the TCP connection.

- **Windows**: `GetExtendedTcpTable` gives the PID of the connection; the orchestrator, as
  LocalSystem, opens the process and reads its token (account SID, Administrators group enabled or
  not), its executable (`QueryFullProcessImageNameW`) and its start time (`GetProcessTimes`).
- **Linux**: `/proc/net/tcp` and `/proc/net/tcp6` give the uid and the socket inode; the PID is the
  process that holds that inode in `/proc/<pid>/fd`; the executable is `/proc/<pid>/exe` (the file
  the process really runs, even if its path was replaced); the start time comes from
  `/proc/<pid>/stat`. Reading these files of a process of another user needs the capability
  `CAP_SYS_PTRACE`. Root has it on a host. A container must be started with it
  (`--cap-add SYS_PTRACE`), or the orchestrator refuses the web server and every agent. The capability
  reaches only the processes of the same container, as long as the container does not share the
  PID name space of the host (never `--pid=host`).

A connection from any address other than `127.0.0.1` is refused, the other addresses of the
loopback network (`127.0.0.2`, ...) too: the owner of a socket is looked up by `127.0.0.1` and the
two port numbers, so a caller at another loopback address with the port of somebody else's
connection would be taken for that one.

**Windows: a proof of the account on top.** Windows names as the owner of a connection the
process that *created* the socket, also after that process has ended and the socket lives on in
another one; and the number of a process that has ended can be given to a new process of another
account. So on Windows the answer of the operating system alone is not enough. For every account
that passes the checks below, the orchestrator keeps a file `proofs\<SID of the account>` in its
data folder: 32 random bytes that only the system, the Administrators and that account can read,
the same from one start of the orchestrator to the next. A request without the content of the
file is answered `401` with the header `alyvix-proof-file: <SID>`; the caller reads the file and
sends the request again with HTTP Basic credentials (user `alyvix`, the content as the password).
A process of another account cannot read the file, whatever the table of the connections says. A
wrong proof is a warning in the log, and the permissions of the file are set again. Linux needs
none of this: its kernel names the user of the socket, not the number of a process.

A body is read whole into memory, so only the measures of an agent (they carry screenshots) may be
large (1 GiB); every other body of an agent or of the web server is at most 1 MiB. An agent sends
its measures one body at a time: the next one waits, unread, until the first is stored.

### Web server routes (`/web/v1/...`)

Accepted only when all of these hold:

1. The account is the web server account (`NT SERVICE\AlyvixWebServer`, whose SID is computed from
   the service name; Linux `alyvix-web`) **or** an administrator: on Windows the token has the
   Administrators group *enabled* (an elevated prompt; a filtered UAC token is refused), on Linux
   uid 0. Any other account, an agent included, is refused: otherwise it could start
   `alyvix-server --webserver` itself and ask for the database password.
2. The executable path is the orchestrator's own path.
3. The SHA-256 of that executable equals the orchestrator's own SHA-256, computed at its start. The
   result is remembered per (PID, start time), so a restarted or recycled process is checked again.

| Route | What it does | Returns a secret |
| --- | --- | --- |
| `POST /web/v1/register` | Issues the web server's client certificate for the agents | Its own key only |
| `GET /web/v1/database-password` | The database password | Yes, only this one |
| `PUT`/`DELETE /web/v1/agents/{id}/password` | Store / delete an RDP password | No |
| `PUT`/`DELETE /web/v1/tenants/generic/private-key` | The generic test case key | No |
| `PUT`/`DELETE /web/v1/tenants/{id}/private-key` | A tenant's own key (for the future v7 API) | No |
| `PUT`/`DELETE /web/v1/otel/{id}/credentials` | `authorization_header`, `tenant_secret`, `ca_certificate`, and the `endpoint` that they are for | No |
| `PUT`/`DELETE /web/v1/nats/{id}/certificates` | `ca`, `certificate`, `key` | No |
| `GET /web/v1/secrets/presence?kind=...` | Which ids have a stored value (to show the mask or `null`) | No |
| `POST /web/v1/agents-changed` | Agents or tenants changed: re-read the database, sync folders | No |
| `POST /web/v1/retention-changed` | Run the cleaner now | No |
| `DELETE /web/v1/tenants/{id}/folder` | Delete a tenant folder before the tenant is deleted | No |
| `GET /web/v1/tenants/{id}/testcase-filenames` | List a tenant folder | No |
| `GET /web/v1/license/request`, `GET /web/v1/license/status`, `PUT /web/v1/license` | License | No |
| `GET /web/v1/version` | Installed Alyvix version | No |
| `GET`/`PUT`/`DELETE /web/v1/alpha/tenants/{id}/secrets` | The secrets of the new test cases of a tenant, only with `alpha.enabled`: names, set one, delete one | No (names only) |

There is **no** route that returns an RDP password, a test case key, OpenTelemetry credentials,
NATS certificates and keys, or a secret of the new test cases. Bodies are typed, unknown fields are refused, and a body is at most
1 MiB.

The credentials of an OpenTelemetry channel belong to one endpoint. The endpoint of a channel is
a column of the database, which the web server writes, so the orchestrator keeps its own copy of
it next to the credentials. It accepts a new endpoint or a new CA certificate only together with
the authorization header and the tenant secret (when the channel has them), and it sends nothing
to a channel whose row names another endpoint than that copy. So who is inside the web server
cannot point a channel to a collector of its own and be sent the stored credentials. A channel
that an earlier version stored is tied to the endpoint of its row at the first start of this
version.

### Agent routes (`/agent/v1/...`)

Accepted only when the socket owner is the OS account of **exactly one** agent of the database
(agent accounts are resolved with `LookupAccountNameW` / `getpwnam` and cached 10 minutes). The
agent never states its domain or user name; whatever it writes in a body is replaced by what the OS
said.

| Route | Checks | Effect |
| --- | --- | --- |
| `POST /agent/v1/handshake` (`port`, `certificate_sha256`) | The port must be a listening socket owned by the **same** account; the hash must be 64 hex digits | Stores the port and the pinned certificate of the agent |
| `POST /agent/v1/performances/{testcase_id}` | The test case must belong to the agent's tenant **and** be enabled on the agent | Stores the measures with the agent's domain, user, id and tenant; publishes them to **that tenant's** channels |
| `POST /agent/v1/log` | — | Stores one log row with the agent's domain and user; levels other than `ERROR` and `DEBUG` become `ERROR` |
| `GET /agent/v1/ready` | — | Nothing. The agent calls it before it hands the address of the orchestrator to the library that sends the measures, so that on Windows it holds the proof of its account by then |

Every refusal answers `403` with a stable code (a proof that is missing on Windows answers `401`,
as said above) and is logged as an `ERROR` row with
`class_name = AgentAuthorization` or `WebServerAuthorization`, the real account, PID and executable,
and what was tried. Measures bodies may be up to 1 GiB (screenshots).

## 6. The agents

The agent (`alyvix_client.py`) runs in the desktop of its account, started at logon by the
orchestrator's logon task (Windows Task Scheduler, interactive token, no stored password) or XDG
autostart entry (Linux). On Linux the orchestrator is root and the home belongs to the agent
account, so the entry is written with the file system identity of that account (`setfsuid`,
`setfsgid`) and through folders opened one name at a time without following a link: a link that
the account puts in the place of `.config`, of `autostart` or of the entry cannot send the write
to another file. Its command line carries no secret:

```
alyvix_client.py --orchestrator-port 7443 --ca-cert <data>/certs/internal/ca.crt --log-level error
```

```mermaid
sequenceDiagram
    autonumber
    participant AG as Agent
    participant OS as Operating system
    participant O as Orchestrator
    AG->>AG: take the single-instance lock, or exit
    AG->>AG: new EC key and self-signed certificate in its private folder
    AG->>AG: HTTPS server on the first free port from 5000, client certificate required
    AG->>O: TLS (verify ca.crt) POST /agent/v1/handshake {port, certificate_sha256}
    O->>OS: who owns this socket? who listens on that port?
    OS-->>O: the same agent account
    O->>O: store port and certificate hash
    O->>AG: mTLS (role orchestrator, pinned certificate) GET /is_busy_api, POST /run_api
    AG->>O: POST /agent/v1/performances/{id}, measures of its own test case
```

*The agent proves nothing by itself: the OS identifies it, and from then on both sides know each
other's certificate.*

- **Private folder**: `%LOCALAPPDATA%\Alyvix\agent` on Windows, `$XDG_STATE_HOME/alyvix` (default
  `~/.local/state/alyvix`, mode `0700`) on Linux. The certificate and key (mode `0600`) and the
  fallback log file are there; nothing goes to `%ProgramData%` or `/tmp`.
- **Single instance**: an exclusive lock on `alyvix-client.lock` (Linux `$XDG_RUNTIME_DIR`, or the
  private folder; `flock` on Linux, `msvcrt.locking` on Windows). The OS releases it when the
  process ends, crash included; a second logon of the same account exits at once.
- **Its HTTPS server** requires a client certificate signed by the internal CA (TLS 1.2 or later)
  and allows each route by the certificate's common name:

| Route | `alyvix-orchestrator` | `alyvix-web-server` |
| --- | --- | --- |
| `run_api`, `is_busy_api`, `/` | yes | no |
| `stop_api`, `break_api`, `take_screen_api` | yes | yes |

  An attacker inside the web server can therefore stop a test case or take a screenshot (what the
  API already lets an operator do) but cannot start test cases or receive a test case key.
- **Pinning**: the orchestrator and the web server accept only the certificate whose SHA-256 the
  agent registered. A process that takes the port after the agent died has another certificate
  and gets nothing.
- **Test case key**: `run_api` carries only the key of the agent's tenant (or the generic key).
  The port and the certificate of an agent are read from the database, which the web server
  writes, so they are not enough: before each `run_api` the orchestrator asks the operating
  system who listens on the port, and sends nothing unless it is the account that the row of
  the agent names, and only that account.
- **The account of an agent is a user.** A row that names a group, a service of the system
  (the web server is one) or, on Linux, an account with a user id below 1000 (root, the
  database, `xrdp`), is not the row of an agent. Neither is a row with a slash in its domain
  or in its user name, on Windows one whose user name is a SID, and on Linux one whose domain
  starts with `_` (xrdp would read it as the address of another machine and send the password
  there). Such a row gets no tenant folder, no key, no logon entry, no desktop and no request
  on the internal endpoint, and the API refuses to create it.
- **On Windows the account of an agent is not an administrator.** A test case runs as the
  account of its agent, and a member of the Administrators or of the Backup Operators of the
  machine can read the secrets store, so it could read the secrets of every tenant. Such an
  account, by itself or through a group of its domain, is refused like the rows above. An
  administrator of the machine who accepts this can allow it with
  `agents.allow_administrators` in `config.json`, which only the administrators can write.
  The groups of a domain account are asked to its domain controller: while it does not
  answer, an account that was accepted before stays accepted, and a new one waits.
- **What an agent answers** is read up to 1 MiB (64 MiB for a screenshot): an agent runs the
  test cases of a tenant and is treated as a process that can be taken over.
- **Proof of the account (Windows)**: the agent reads the file that the orchestrator names in its
  first answer and sends its content with every request ([section 5](#5-the-orchestrators-internal-endpoint)).
  The library of the old test cases sends the measures itself, so the agent gives it the address
  of the orchestrator with the proof in it; the address stays inside the process of the agent.
  The agent file and the server must be of the same version: an older agent does not know the
  answer `401` and stays unregistered.

## 7. Secrets

### What is a secret and where it lives

| Secret | Set through | Stored as |
| --- | --- | --- |
| RDP password of an agent | API `password` of a session | `agents/<agent id>/password.enc` |
| Generic test case key | API `private_key` of `/super-admin/settings` | `tenants/generic/private_key.enc` |
| Test case key of one tenant | (future v7 API) | `tenants/<tenant id>/private_key.enc` |
| OpenTelemetry credentials and CA | API `/super-admin/otel` | `otel/<channel id>/{authorization_header,tenant_secret,ca_certificate,endpoint}.enc` |
| NATS CA, certificate and key | API `/super-admin/nats-influxdb` | `nats/<channel id>/{ca,certificate,key}.enc` |
| Internal CA private key | created by the orchestrator | `pki/internal_ca.key.enc` |
| Database password | `config.json` | `encrypted_password` in `config.json`, copy in `database/password.enc` |
| Database password, with `server.database.password_file` | that file | only in that file: as it is on Linux, encrypted with DPAPI on Windows |

The store is `%ProgramData%\Alyvix\secrets\` on Windows and `/var/lib/alyvix/secrets/` on Linux,
one file per value, so a damaged file loses one value, not all.

### Protection

1. **Access**: on Windows the folder has a protected DACL (no inheritance) with only SYSTEM and
   Administrators, owner Administrators; on Linux it is `root:root 0700`, files `0600`. Every other
   account, the web server and the agents included, gets "access denied" from the OS before any
   cryptography is involved.
2. **Encryption**: each value is encrypted with AES-256-GCM under the master key, with a random
   96-bit nonce, and with the value's relative path as associated data. A file copied over another
   one (agent 12's password over agent 13's) does not decrypt. File content:
   `alyvix-secret:v1:<key id>:<base64(nonce || ciphertext || tag)>`.
3. **Master key**: 32 random bytes in `master.key`. On Windows it is wrapped with DPAPI in machine
   scope (with a fixed entropy string). Any process of the machine could unwrap the blob, but only
   one that can read the file, and the ACL allows only SYSTEM and Administrators. What DPAPI adds is
   that a copied file (backup, disk image) cannot be unwrapped on another machine. User-scope DPAPI
   of SYSTEM was rejected because an administrator who starts the orchestrator by hand could not
   unwrap it. On Linux there is no DPAPI: the file holds the raw key, `root:root 0600`.
4. **Key id**: the first 8 hex digits of the SHA-256 of the key. Every value carries it, so the
   orchestrator can tell "wrong key" from "damaged file".
5. **Writes** are atomic: `<name>.tmp`, flushed to disk, then moved over the old file
   (`MoveFileExW` with write-through on Windows, `rename` plus `fsync` of the folder on Linux).
6. **Reads** happen only in the orchestrator, only when needed (RDP connection, `run_api`,
   publication), into memory. A value that cannot be decrypted is treated as missing: the agent is
   not connected (logged once) or the channel is skipped (logged).
7. **Orphans**: at start and after every change the orchestrator deletes the values whose database
   row no longer exists.
8. **In the program** a secret is a `SecretString`, whose `Debug` and `Display` print `********`;
   the rest of the code names a value only through a typed key, never through a free path.

### Secrets in the public API

The API contracts of v4, v5 and v6 are unchanged, but secret fields are **write-only**:

- `POST`/`PUT` accept them. The web server forwards them to the orchestrator inside the database
  transaction: a new row is committed only if the orchestrator stored the value.
- A `GET` shows `"********"` (always the same, whatever the length of the value) when a value is
  stored, and `null` when none is. Fields: `password` of `/super-admin/sessions`, `private_key` of
  `/super-admin/settings`, `authorization_header` of `/super-admin/otel`.
- Deleting a row deletes its secrets; a failure there leaves an orphan, removed later.

### The database password in `config.json`

```mermaid
sequenceDiagram
    autonumber
    actor ADM as Admin
    participant CFG as config.json
    participant ORC as Orchestrator
    participant WEB as Web server
    ADM->>CFG: server.database.password = "clear text"
    ORC->>CFG: at its start, read "password"
    ORC->>ORC: encrypt with the master key, copy into the store
    ORC->>CFG: replace "password" with "encrypted_password", nothing else changes
    WEB->>CFG: at its start, read
    alt "password" still present
        WEB->>WEB: refuse to start, reason in its log file
    else "encrypted_password"
        WEB->>ORC: GET /web/v1/database-password
        ORC-->>WEB: the password, in memory only
    end
```

*The admin writes the password once in clear text; the orchestrator turns it into
`encrypted_password` at every start, so the password can always be changed the same way.*

- Only that member of the file changes: every other byte, order and formatting included, stays.
- The associated data is `config.json:server.database.password`.
- The `ALYVIX_...` environment overrides are **not** read for the password, whatever the case of
  the variable name (on Windows the environment of a service is in the registry, readable by every
  user); every other override still works.
- `server.jwt_bypass_address` is ignored with a warning.

### The database password in its own file

`server.database.password_file` names a file that holds the password and nothing else, and
`config.json` holds no password. On Linux this is for platforms that give secrets as files
(Docker, Kubernetes). On Windows it gives the same configuration, with the file encrypted.

- The orchestrator reads the file at every start and gives the password to the web server in
  memory, as above. It stores the password nowhere else: `config.json` is never rewritten and
  the secrets store gets no copy. To change the password, change the file and restart the
  services.
- `password` or `encrypted_password` next to `password_file` is an error: the password has one
  source.
- The web server account must not be able to read the file; a flaw that lets an attacker read
  files through the web server would otherwise give away the password. On Linux the orchestrator
  refuses to start unless the file belongs to root with mode `0400` or `0600`. It only checks,
  because a mounted secret is read-only. On Windows it gives the file the permissions of the
  secrets store, and refuses to start when it cannot.
- **Windows: the file is encrypted.** At its start the orchestrator replaces a clear password
  with one line, `alyvix-password-file:v1:dpapi:<base64>`: the password wrapped with DPAPI in
  machine scope, as `master.key` is, with its own entropy string. A copy or a backup of the
  file cannot be decrypted on another machine, but every program of this machine can unwrap the
  line, so the file is as secret as the password: the new line is written in a new folder that
  only the system and the Administrators can open, and moved over the file from there; no
  other account can open the file while it is written. To change the password, write the clear one in
  the file again. The file does not depend on the master key, so `--new-master-key` leaves it
  as it is. On a new machine the admin writes the password again.
- **Linux: the file stays as it is.** A mounted secret is read-only, and Linux has no
  protection bound to the machine (`master.key` holds the raw key there too).
- The key is read from `config.json` only, not from the environment, like the password.
- On Linux, outside the server, the file is protected by the platform that mounts it.

Why not `encrypted_password` in a container too: on Linux the master key is a raw file in the
volume next to `config.json`, so whoever reads both volumes decrypts the password, and the rewrite
needs a `config.json` that the server may change.

## 8. The internal PKI

The orchestrator creates and uses an internal certificate authority; nobody handles these files.

| Item | Validity | Stored | Used by |
| --- | --- | --- | --- |
| Internal CA, EC P-256 | 10 years; replaced when it expires within 90 days or does not match its key | key: secrets store; certificate: `<data>/certs/internal/ca.crt`, readable by every user | everybody, to verify the others |
| Orchestrator server certificate (SAN `127.0.0.1`, `localhost`) | 1 year, new at every start | memory only | internal endpoint |
| Orchestrator client certificate (CN `alyvix-orchestrator`) | 1 year, new at every start | memory only | calls to the agents |
| Web server client certificate (CN `alyvix-web-server`) | 1 year, new at each registration | memory of the web server only | calls to the agents |
| Agent certificate (self-signed) | 1 year, new at every agent start | the agent's private folder | agent HTTPS server, pinned by SHA-256 |

A stopped process takes its keys with it: there is nothing to renew or revoke. When the CA is
replaced, the agents follow after their desktop is restarted (the orchestrator logs off every
desktop when it stops).

The public HTTPS certificate of the web server is separate: put a certificate of a recognised CA in
`certs/webserver/from_ca/` (`cert.crt`, `cert.key`); without one, the orchestrator creates a
self-signed one in `certs/webserver/self_signed/` at its first start.

Every TLS configuration of the program uses an explicitly chosen crypto provider (aws-lc-rs).

## 9. Database

- **TLS always, certificate always verified**, also on localhost, for both services: the
  equivalent of libpq `sslmode=verify-full` (chain checked against `server.database.ssl_root_cert`,
  host name checked against `host`). Without a valid `ssl_root_cert`, or with a certificate that
  does not match, the service does not start and logs why. There is no weaker mode.
- The connection is built field by field, never as a URL, so no error message can contain the
  password.
- **No secret in the database**: the columns `agents.password`, `settings.private_key`,
  `open_telemetry.authorization_header` and `open_telemetry.tenant_secret` are dropped by migration
  `m0003` after the upgrade moved their values ([section 14](#14-upgrade-from-the-previous-version)).
  A database dump or backup therefore contains no credential.
- **The files of the new test cases** (`alpha.tenant_files`, uploaded through
  `/alpha/v1/{tenant_name}/files`) are stored in the database in clear, and so are in its dumps
  and backups. They are test data that a run gives to a page; no route gives their content back.
  A password or a key belongs in a secret of the tenant, which lives in the secrets store.
- **A storage quota for each tenant**, so that one tenant cannot fill the disk of the database and
  stop the server for every tenant: by default 50 GiB (`server.tenant_storage_quota_mb`), or the
  quota that an administrator gives the tenant. It counts the test case files of the revisions,
  the files of the tenant, the screenshots and artifacts of the runs and the screenshots of the
  measures of Alyvix 4. A tenant at its quota stores nothing more that counts (its uploads are
  refused, its runs are stored as failed without their report, the measures of its agents are
  stored without their screenshots), and the
  cleaner removes its oldest runs above 90 % (`docs/alpha.md`, "Storage quota of a tenant"). It
  does not cover the tenant folders on disk, which the accounts of the agents write (the quota of
  the file system is the tool there), nor the table `log`, which has no tenant and keeps its own
  retention.
- Only the orchestrator changes the schema; the web server waits until no migration is pending.
- **Enabling TLS on PostgreSQL** is done by the installer or the admin. `alyvix-server --db-tls-init
  DIR` creates a private CA (`root.crt`) and a server certificate for `localhost`, `127.0.0.1` and
  the host name (`server.crt`, `server.key`), and prints the lines to use:
  - `postgresql.conf`: `ssl = on`, `ssl_cert_file`, `ssl_key_file`;
  - `pg_hba.conf`: only `hostssl ... scram-sha-256` lines for the Alyvix role, and
    `hostnossl all all 0.0.0.0/0 reject` / `::/0 reject`:

    ```
    hostssl   <alyvix_server_db_name>       <db_username>  127.0.0.1/32  scram-sha-256
    hostssl   <alyvix_server_db_name>       <db_username>  ::1/128       scram-sha-256
    hostssl   postgres                      <db_username>  127.0.0.1/32  scram-sha-256
    hostssl   postgres                      <db_username>  ::1/128       scram-sha-256
    hostssl   <alyvix_service_old_db_name>  <db_username>  127.0.0.1/32  scram-sha-256
    hostssl   <alyvix_service_old_db_name>  <db_username>  ::1/128       scram-sha-256
    hostnossl all                           all            0.0.0.0/0     reject
    hostnossl all                           all            ::/0          reject
    ```

    - `<db_username>`: the PostgreSQL role of Alyvix, `server.database.username` in `config.json`.
    - `<alyvix_server_db_name>`: `server.database.name` in `config.json` (default `alyvix_server`).
    - `<alyvix_service_old_db_name>`: the database of the previous version, `alyvix_service`. Its
      lines are needed only by `--migrate-legacy` and can be removed after the import.
    - The `postgres` lines let the orchestrator create `<alyvix_server_db_name>` when it is missing.

  - `config.json`: `"ssl_root_cert": "<path of root.crt>"`.
- One database role for both services, owner of the `alyvix_server` database, without `SUPERUSER`
  and `CREATEDB` (the database is created by the orchestrator only if missing; create it beforehand
  when the role must not have `CREATEDB`).

## 10. Tenant isolation

Agents of different customers may run on the same host. Each agent account reads and writes only
the test cases of its own tenant.

```mermaid
flowchart TB
    subgraph ROOT["test_case_path and test_case_path/tenants<br/>admins only, other users may only pass through"]
        TA["TenantA<br/>+ read/write: accounts of tenant A's agents"]
        TB["TenantB<br/>+ read/write: accounts of tenant B's agents"]
        TG["generic<br/>+ read/write: accounts of agents without a tenant"]
    end
    AGA[Agent of tenant A] -- read/write --> TA
    AGA -. denied .-> TB
    AGB[Agent of tenant B] -- read/write --> TB
    AGB -. denied .-> TA
```

*Each tenant folder can be used only by its own agents' accounts; nobody but administrators / root
can list `test_case_path` or `tenants`.*

- **Folders**: `<test_case_path>/tenants/<tenant folder>/`, and `<test_case_path>/tenants/generic/`
  for agents without a tenant. The folder name is the tenant name made safe: no path separators,
  no characters Windows refuses, no reserved device names (`CON`, `NUL`, `COM1`, ...), no trailing
  dot or space, at most 100 characters; a name that collides with another tenant's gets
  `-<tenant id>`. It is stored in `tenants.folder_name`, written only by the orchestrator. A renamed
  tenant gets its folder renamed. The tenant name `generic` is refused by the API (422). The
  database account of the web server can write that column too, and the orchestrator deletes,
  moves and gives away what the name points to: a stored name is used only when it names one
  folder (no separator, no `..`, no root, no drive), and so is the name of the folder of the
  previous versions, which holds the tenant name as it is. Any other name is logged and not used.
- **Permissions**, re-applied to the **whole** folder at every sync (a file moved in keeps the
  permissions it had, so inheritance alone is not trusted):
  - Windows: `test_case_path` and `tenants` have a protected DACL with only SYSTEM and
    Administrators (every user can still pass through, thanks to "Bypass traverse checking"); each
    tenant folder has a protected DACL with SYSTEM, Administrators and one **Modify** entry per
    agent account (by SID), inherited by every file and subfolder, owner Administrators, children
    reset to inherit.
  - Linux: `test_case_path` and `tenants` are `root:root 0711`; each tenant folder is `root 0700`
    with a POSIX ACL entry `user:<uid>:rwx` per agent account on the folder and its content, the same
    entries as **default** ACL on every folder (new files get them), and an explicit mask `rwx`
    (`cp` would otherwise overwrite it).
  - Linux, links: the agents can write in a tenant folder while the orchestrator sets its
    permissions as root. So the orchestrator never changes an item by its name: it opens the item
    without following a link (`O_PATH | O_NOFOLLOW`), reads its kind from that descriptor and
    changes it through `/proc/self/fd/<n>`, which leads to the opened item whatever is under its
    name by then. Symbolic links and special files are left as they are. So is a file with more
    than one name: a hard link may lead to a file outside the folder. Folders are followed for 64
    levels; what is deeper keeps its permissions and a warning is logged. `/proc` must be mounted.
- **When the sync runs**: at the orchestrator's start, after every change of agents or tenants
  notified by the web server, and every 10 minutes.
- **Fail closed**: when the permissions of a folder cannot be set (for example a file system without
  ACL support), its test cases do not run until the next successful sync.
- **One account, one tenant**: an account used by agents of two tenants gets no tenant folder at
  all (the OS could not tell them apart), and an account matching more than one agent is refused by
  the internal endpoint.
- **Test case keys**: `run_api` sends an agent only the key of its tenant, or the generic key.
- **Measures**: an agent can store measures only for the test cases of its tenant enabled on it, and
  they are published only to its tenant's NATS and OpenTelemetry channels.
- **Runs of the new test cases**: a stored run is published only to the NATS and OpenTelemetry
  channels of the tenant of the run. Names, numbers, statuses and ids leave the server, and the
  error message of a failed run or measure, which the runtime writes with the secrets masked; the
  arguments, the values, the attributes of a span that are text, the screenshots and the artifacts
  never do (`docs/alpha.md`, "Publication of a stored run").
- **Scheduling**: an agent runs only the test cases of its own tenant, from its tenant folder; test
  cases left at the root of `test_case_path` are no longer used. The file of a test case is a
  name without a path: the API refuses another one, and the orchestrator does not start it.
- **The web server cannot read the tenant folders**: it asks the orchestrator for the file names.

## 11. File and folder permissions

The orchestrator applies this table at every start, and `alyvix-server --fix-permissions` applies it
on demand. `<data>` is `%ProgramData%\Alyvix` on Windows; on Linux the configuration is in
`/etc/alyvix`, the state in `/var/lib/alyvix`, the logs in `/var/log/alyvix`.

| Item | Windows | Linux |
| --- | --- | --- |
| Data folders themselves | SYSTEM, Administrators full; Users read; owner Administrators | `root 0755` |
| `config.json`, `mapping.json`, `runners.json`, `certs/jwt/`, `certs/webserver/` | SYSTEM, Administrators full; web server account read | `root:alyvix-web 0640` (folders `0750`) |
| `server_id` (a file on Linux only) | a registry value that every user reads | `root:alyvix-web 0640` |
| [Values left for the installer](#the-values-left-for-the-installer) (Windows only) | `HKLM\SOFTWARE\Alyvix\Server\Setup`, readable by every user, no secret | none |
| `certs/` (configuration and state), the folder itself | as the data folders | `root 0755` |
| `certs/internal/ca.crt` | SYSTEM, Administrators full; Users and web server account read | `root 0644` |
| `secrets/` | SYSTEM, Administrators only | `root 0700`, files `0600` |
| `license/`, `certs/local/` | SYSTEM, Administrators only | `root 0700` / `0600` |
| `proofs/` (Windows only, [section 5](#5-the-orchestrators-internal-endpoint)) | the folder: SYSTEM, Administrators only; each file also read by the account it is named after | none |
| `logs/orchestrator/` | SYSTEM, Administrators only | `root 0700` |
| `logs/webserver/` | SYSTEM, Administrators full; web server account modify | `alyvix-web 0750` |
| The file of `server.database.password_file` (orchestrator only, not `--fix-permissions`) | SYSTEM, Administrators only, also while the orchestrator rewrites it; content encrypted with DPAPI | checked, not set: `root`, mode `0400` or `0600` |
| Tenant folders | see [section 10](#10-tenant-isolation) | see [section 10](#10-tenant-isolation) |

Every DACL is protected (no inheritance from the parent) and replaces what was there: a folder
somebody opened up is closed again at the next start. `config.json`, `mapping.json` and
`runners.json` are only **read** by the web server, so an attacker inside it cannot change
`test_case_path`, `python_home`, the role mapping or the runners that the runner endpoint
accepts.

Code that every service and every agent runs must be writable only by administrators / root: the
install folder (executable, `static`, `alyvix_client`) and `python_home` with its `site-packages`.
The orchestrator logs an error at its start when either can be changed by somebody else. Linux:
the folder does not belong to root, or its group or the others can write it. Windows: its owner,
or an entry of its permission list that lets write, delete or change the permissions, is an
account other than the system, the Windows installer and the Administrators. Only the folder
itself is read, not every file under it.

**Windows, before the first start.** Every user can create a folder in `%ProgramData%`, so the
data folder of Alyvix can be there before Alyvix is installed, with a configuration, a master key,
a certificate authority or a link that somebody else chose; and who created an item owns it, and
an owner can always change its permissions back. So `--configure`, `--setup`, `--fix-permissions`,
`--license-request`, `--import-license` and the start of the orchestrator refuse a data folder
that is a link or that belongs to an account other than the system, the Windows installer and the
Administrators, and close it before they read what it holds. Until the orchestrator has closed
the data folder once, they also read everything it holds, without following a link: an item that
is a link, or that belongs to another account, is refused too. Only the files in `logs\webserver`
and `logs\runner` may belong to the account of their service. The message names the item, its
owner and the command that gives the folder to the Administrators. The first start that protects
every item of the table above gives everything to the Administrators and writes the registry
value `DataFolderClosed` under `HKLM\SOFTWARE\Alyvix\Server`, which only the administrators can
change; from then on only the data folders themselves are checked. The value is the identifier
of this installation of Windows (`MachineGuid`): a backup of the registry that is restored on
another machine does not carry the mark, and the first start there reads the folders whole. A server that ran an older
version has no such value: its first start with this version reads the folders whole once, and
finds there only what the system and the Administrators wrote and the log files of its services.
A command that creates the data folder (`--configure`, `--setup`, `--db-tls-init`, the license
commands) gives it these permissions before it puts anything in it.

**Who counts as the Administrators.** In these checks (the owner of the data folder, who can
change a code folder, the checks of `--install-service` and of `--install-runner-service`) the
group counts, and what an elevated program creates belongs to the group. An account that is a
member of the group counts only when none of its programs runs without the rights of an
administrator: when User Account Control is off (`EnableLUA` 0), or for the built-in
Administrator (unless `FilterAdministratorToken` is 1). There what an administrator creates
belongs to the account. With User Account Control on, a file of the account of an administrator
is open to every program of that account, the ones that run without elevation too, so it is
not trusted.

Other hardening:

- Both services call `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)` at start, so DLLs
  loaded later (delay-loaded ones included) come only from System32.
- The installed Alyvix version is read from `site-packages/alyvix-*.dist-info/METADATA`; the
  orchestrator never starts a program from a path that a configuration value chooses.

## 12. Services

### Windows

`alyvix-server --install-service` (elevated) does all of this:

- removes the services of the previous versions: the single service of the first versions of this
  server (`AlyvixServer` / `Alyvix Server`) and `Alyvix Service` of the older product, after its
  scheduled task `alyvix_check_service` (which starts it again every minute). Each one is stopped
  first; one that does not stop within 30 seconds, or cannot be removed, is an error that names it.
  Their program folders are kept; the tasks `alyvix_client_*` are left for the orchestrator to
  rewrite;
- registers **`AlyvixOrchestrator`** ("Alyvix Orchestrator"), LocalSystem, automatic start;
- registers **`AlyvixWebServer`** ("Alyvix Web Server"), virtual account
  `NT SERVICE\AlyvixWebServer`, unrestricted service SID, required privileges limited to
  `SeChangeNotifyPrivilege`, dependent on the orchestrator;
- sets both to restart after 60 seconds on failure;
- applies the permissions of [section 11](#11-file-and-folder-permissions).

Both services run the same executable; the name the Service Control Manager passes says the role.
The default service DACL already lets only SYSTEM and Administrators change, start and stop them.

A runner on its own host is a third service of the same executable, installed apart with
`alyvix-server --install-runner-service` (elevated), never by `--install-service`:

- it checks `%ProgramData%\Alyvix\runner.json`: refused when missing or not valid, when its
  `state_dir` or `work_dir` is relative or holds the file, and when an account other than the
  Administrators and SYSTEM can change it (owner included), or can change what it names: the
  certificate of `authority_file` and the folders `runtime_home` and `browsers` (adding a file
  to a folder counts; only the folder itself is read, not every file under it);
- it gives `state_dir`, `work_dir` and `logs\runner` a protected DACL: `NT SERVICE\AlyvixRunner`
  modify, SYSTEM and Administrators full, owner Administrators;
- it registers **`AlyvixRunner`** ("Alyvix Runner"), virtual account `NT SERVICE\AlyvixRunner`,
  unrestricted service SID, required privileges limited to `SeChangeNotifyPrivilege`, automatic
  start, restart after 60 seconds on failure.

`--uninstall-runner-service` removes it and keeps its folders.

### The Windows installer

The `.msi` ([packaging/windows](packaging/windows/README.md)) is not a second way to set the
server up: it copies the files and runs the installed `alyvix-server.exe` with `--configure -`,
`--install-service` and `--uninstall-service`, so everything on this page holds for a server
installed with it.

- **The pages run as the user who opened the package**, without administrator rights. They read
  the registry values below and never `config.json`. The work runs in the elevated part of
  Windows Installer, as the system account.
- **The password of the database** is a hidden property: Windows Installer does not write it in
  its log. It reaches `--configure` on the standard input, never on a command line, and it is
  written only in `config.json`, which no other account can open while it is written; then the
  web server account may read it, until the orchestrator replaces the password with
  `encrypted_password` at its next start. A first installation that is undone after
  `--configure` deletes the `config.json` it wrote; a `config.json` that was there before stays,
  and the orchestrator that the undone installation starts again encrypts a new password in it.
  Given to `msiexec` on its own command line (an installation without pages), the password is
  visible to the other administrators of the machine while `msiexec` runs.
- **Only the answers that changed are written**, so the installer never puts back a value that
  an administrator changed by hand in `config.json`.
- The steps that Windows Installer cannot do with its tables are in one library of this
  repository (`packaging/windows/actions`), packed inside the `.msi`. It starts no program but
  the `alyvix-server.exe` that the same package installed, in a folder that it checked and
  closed first (below).
- **The program folder is checked and closed before any file is copied.** The services run as
  the system account from it, and Windows loads a DLL from the folder of a program before the
  program starts. So before anything is stopped or copied the installer reads the folder whole
  and refuses it when it holds a link, or an item that belongs to an account other than the
  system, the Windows installer and the Administrators (see "Who counts as the Administrators" in
  [section 11](#11-file-and-folder-permissions)): a folder made beforehand by another user, or a
  file that such a user put in it. The message names the item and what to do, and nothing is
  changed. Then Windows Installer gives the folder, `server` and `alyvix_client` the owner
  Administrators and their own permissions (system and Administrators: all; Users: read and
  run), because a folder chosen outside Program Files would take the permissions of its parent,
  which often lets every user write; the files take them. The folder is read again before the
  files are copied, so that nothing that came in meanwhile stays. This holds for the role of a
  runner and for a removal too; a change, a repair and a removal take the folder from the
  registry, never from the command line. `--install-service`
  checks the folder of the executable and everything in it, and refuses to install the services
  when an account other than the system and the Administrators can change any of it: it names
  the item and the accounts. Not checked: the folders above it. A parent folder in which other
  users have full control lets them rename the program folder.
- **Only an administrator changes or repairs an installed server.** Windows Installer repairs a
  product installed for the machine with full rights also when a standard user asks for it, and
  the answers are properties that such a user can give on the command line. So before anything
  is stopped or written, the installer looks at the account that started it: the change or the
  repair goes on only when its token names the Administrators group (enabled, or held "for
  refusals only" as before the consent of User Account Control). A standard user who typed the
  password of an administrator in the consent window is refused too: start the installer from
  an account of the Administrators or from an elevated prompt. A first installation and a
  removal are not asked this: Windows itself lets only an administrator do them, and a removal
  takes no answer.
- The installer keeps its folder and its role under `HKLM\SOFTWARE\Alyvix\Server\Installer`
  (no secret); a removal deletes them.
- **The package is not signed yet.** Check where it comes from before you run it.

### The values left for the installer

At every start the orchestrator writes under `HKLM\SOFTWARE\Alyvix\Server\Setup` the values of
`config.json` that `--configure` sets, but the password: the paths of the Python folders, of the
test cases, of the runtime and of the certificate of the database authority, the ports, the host,
name and role of the database, the log level, whether the new test cases are on and where the
runners connect. The Windows installer runs its windows without administrator rights and cannot
read `config.json`, so it reads them there to propose the same answers again. This is a choice:
**every local account can read where the server is installed and which database it uses**, as it
could already read the service configuration; **no secret is ever written there** (the installer
keeps the password there is when its field is empty). A failure to write the key is a warning in
the log, never a failed start. The key stays when the services are removed, as `config.json`
does, so that a later installation proposes the same values; who wipes a machine deletes
`HKLM\SOFTWARE\Alyvix\Server` with the data folder.

### Linux

The package installs:

- `alyvix-orchestrator.service`: `User=root` with a `CapabilityBoundingSet` of seven capabilities
  (`CHOWN`, `DAC_OVERRIDE` and `FOWNER` for the owners, modes and ACLs of the files of other
  accounts; `SETUID` and `SETGID` to write in the home of an agent as that account; `SYS_PTRACE`
  to identify the process of a loopback connection; `NET_BIND_SERVICE` for an endpoint on a port
  below 1024) and `NoNewPrivileges`, `ProtectSystem=full` with `ReadWritePaths=/etc/alyvix`
  (the orchestrator rewrites `config.json`; the test case folders and the homes stay writable
  because their paths come from `config.json`), `PrivateTmp`, `ProtectKernelTunables`,
  `ProtectKernelModules`, `ProtectKernelLogs`, `ProtectControlGroups`, `ProtectClock`,
  `RestrictSUIDSGID`, `LockPersonality`, `RestrictRealtime`, `UMask=0077`;
- `alyvix-web-server.service`: `User=alyvix-web`, `AmbientCapabilities` and
  `CapabilityBoundingSet` limited to `CAP_NET_BIND_SERVICE`, `NoNewPrivileges`,
  `ProtectSystem=strict`, `ProtectHome`, `PrivateTmp`, `PrivateDevices`, writable only
  `/var/log/alyvix/webserver`, `Requires=` and `After=alyvix-orchestrator.service`;
- `alyvix-runner.service`, for a runner on its own host: `User=alyvix-runner`, an empty
  `CapabilityBoundingSet`, `NoNewPrivileges`, `ProtectSystem=strict` with only these places writable:
  `/var/lib/alyvix-runner` (`StateDirectory`, `0700`), its own `/tmp` and `/var/tmp`
  (`PrivateTmp`), and
  `/dev/shm`, which every account of the machine shares (the shared memory of the browsers);
  `ProtectHome`, `PrivateDevices`, `ProtectProc=invisible`, `ProtectKernelTunables`,
  `ProtectKernelModules`, `ProtectKernelLogs`, `ProtectControlGroups`, `ProtectClock`,
  `RestrictSUIDSGID`, `LockPersonality`, `RestrictRealtime`, `SystemCallArchitectures=native`,
  `UMask=0077`, and limits for the
  whole runner: `TasksMax=2048`, `MemoryMax=4G`, `MemorySwapMax=0`, `OOMPolicy=continue` (a
  process that the kernel ends for memory fails its run, not the runner). `RestrictNamespaces`
  and a system call filter are left out: the browser builds its sandbox with user namespaces;
- `sysusers.d/alyvix.conf`: the system users `alyvix-web` and `alyvix-runner` (no login, no home);
- `tmpfiles.d/alyvix.conf`: the folders and their owners;
- `apparmor.d/alyvix-browsers` (in `/usr/share/alyvix/apparmor` with the packages, not active until
  the administrator installs it): lets the browsers of the runtime create user namespaces when
  `kernel.apparmor_restrict_unprivileged_userns` is 1, so their sandbox starts; nothing else, the
  browsers stay unconfined.

Recommended: mount `/proc` with `hidepid=invisible`, so agents cannot see each other's processes
(the orchestrator is root and still sees everything), and keep the agents' homes at mode `0700`.

### Containers

The images, `compose.yaml` and the Helm chart are described in
[docs/containers.md](docs/containers.md). Their rules:

- **Server container.** The orchestrator runs as root and starts the web server as `alyvix-web`
  with no capability. The container drops every capability and adds back only `CHOWN`,
  `DAC_OVERRIDE`, `FOWNER`, `SETGID`, `SETUID` and `SYS_PTRACE` (see
  [section 5](#5-the-orchestrators-internal-endpoint)), with `no-new-privileges`. It never shares
  the process namespace of the host.
- **Secrets as files only.** The database password (`server.database.password_file`, root, `0400`
  or `0600`) and the enrolment token of a runner come from mounted secret files, never from the
  environment. In Kubernetes the password Secret uses `defaultMode: 0400` and the server pod has
  no `fsGroup`, which would open the file to a group. No value of the Helm chart holds a secret:
  the chart makes the token Secret of each runner (with `lookup`, so an upgrade keeps it) and
  gives the server only the SHA-256 of each token, in `runners.json`. `start.sh` of Compose makes
  the token file of its runner the same way, never printed.
- **The state volume** (`/var/lib/alyvix`) holds the raw master key: whoever reads it, or a backup
  of it, can decrypt every secret. The configuration volume holds the server id, to which the
  license is bound together with the host name of the container.
- **Runner containers.** User 10001, no capability, `no-new-privileges`, a read-only root file
  system, no listening port and no database address. In Compose the database is on a network of
  its own that only the server joins; in the Helm chart a NetworkPolicy lets a runner pod reach
  DNS, the runner endpoint and every address but the blocked ranges (by default the link-local
  ones, where the metadata service of a cloud node answers), and lets only the runner pods of
  the release reach the runner endpoint. Each runner is one entry of `runners.json` with
  its own token and its own volume, and serves one tenant; a runner is never scaled with
  copies. Its filter of system calls is the default one of Docker plus `chroot`, `clone`, `setns`
  and `unshare`, so that the browser keeps its sandbox without `CAP_SYS_ADMIN`.
- **One-time admin commands** (`--new-master-key`, `--import-secrets`, …) run in a container on
  the volumes of the server, after the server container is stopped: such a container cannot see
  whether the orchestrator of another container runs.

## 13. Logging

- Each service writes its errors to the `log` table and, while the database cannot be reached, to
  its own files: `logs/orchestrator/` and `logs/webserver/` (Linux `/var/log/alyvix/...`). A
  runner has no database: its Windows service writes to `logs/runner/`, its Linux unit to the
  journal.
- No secret appears in a log line: secrets are `SecretString`s that print `********`, and the
  database connection has no URL.
- Users of the API see only stable error codes and safe messages; details stay in the logs.
- Security events to look for: `class_name` `AgentAuthorization` (an agent asked for something of
  another agent or tenant, or a non-agent account called an agent route), `WebServerAuthorization`
  (a process that is not the web server called a web route), `TenantFolders` (folders that could not
  be protected), `Permissions` (files that could not be protected, shared code writable by others).
- **The runner endpoint** (`docs/alpha.md`) writes what its callers cause as warnings: a TLS
  handshake that failed, an enrolment with a token that is not declared or used, a
  certificate of a revoked runner or of a runner that `runners.json` does not declare for its
  tenant, a runner of another protocol version. With the default
  `log_level` (`error`) a warning is written nowhere, on purpose here: a caller can cause these
  at will, also one without a certificate, and they would fill the `log` table. Set `log_level`
  to `debug` to see them; the registry of the runners shows when each runner was last seen.
  What the orchestrator does when it reads `runners.json` (a runner registered, revoked because
  it is no longer declared, a file that is not valid, a name of another tenant) is written once
  for each change, at the level that says how much it matters.
- **What a runner sends is not trusted** also in the log and in the database: the code of a
  failed run is stored only when it is a short word, and its message is cut at 2000 characters.
  The same holds for the codes and the messages inside a report file, of the run and of each
  of its steps, whether a runner sent it or a client uploaded it.
  The session of a run comes from the process of the run, which a runner passes on as it is:
  one message is read up to 16 MiB and what it carries stays text until the few fields that
  the server needs are read from it, and the events that arrive in place of the answer to a
  command may take 1 MiB in one session; then the run ends as failed, so the code of a test
  case cannot fill the memory of the orchestrator. A report that a runner stops sending, or
  that is not waited for any more, leaves no file in the spool. A zero character in a text of a report is replaced before the database, which
  does not store it, refuses the whole run.
- **A process that the server starts at the same moment as a run** (on Windows) can inherit, for
  the few milliseconds of the start, the ends of the pipes of that run: Windows gives the handles
  that can be inherited to every process that is started with inheritance, and the standard way
  of starting a process does so. The process of a run itself gets only its three pipes. On a
  runner the only other programs that are started are the installer of the Python packages and
  the check of the browser when the runner starts (`alyvix browsers check`), both with the
  runtime of the runner.

## 14. Upgrade from the previous version

At its first start after the upgrade the orchestrator, in this order (every step can run again
after a crash):

1. creates the master key and the internal CA; applies the permissions;
2. encrypts the database password of `config.json`;
3. migrates the schema up to `m0002_agents` ("session" becomes "agent" in the database; the API keeps
   its names);
4. moves every secret of the old columns and of the old files `certs/nats/channel_<id>/*` and
   `certs/otel/channel_<id>/*` into the store, **reading each value back** before going on;
5. applies `m0003_drop_secret_columns`, then deletes the old certificate files;
6. at its first folder sync, moves each `<test_case_path>/<tenant name>-<tenant id>` folder to
   `<test_case_path>/tenants/<folder name>` and protects it; when both exist, nothing is overwritten:
   an error is logged and that tenant waits for an admin.

A failure stops the orchestrator with the step and the reason in the log; the next start resumes.

`alyvix-server --migrate-legacy` (copy of the database of the Python version) writes the secrets of
the legacy columns into the store, never into the new database.

On Windows `alyvix-server --install-service` removes the services of the previous versions, the
older `Alyvix Service` included, with its task `alyvix_check_service`; their program folders stay
until an administrator deletes them ([section 12](#12-services)).

## 15. Disaster recovery

```mermaid
flowchart TD
    L[Machine lost or replaced] --> Q{Export file<br/>and passphrase?}
    Q -- yes --> I["new machine: install,<br/>--import-secrets FILE"] --> OK[Orchestrator starts,<br/>every secret valid]
    Q -- no --> N["new machine: install,<br/>admin writes the database password in config.json"] --> M[Agents are not connected:<br/>credentials missing] --> R[Admins set passwords, keys and<br/>channel credentials again through the API] --> OK2[Orchestrator connects the agents]
```

*With an export file the secrets come back in one command; without it they must be entered again
through the API.*

- On Windows the master key is bound to the machine (DPAPI), so a copy of `secrets\` alone is
  useless elsewhere: that is the point.
- `alyvix-server --export-secrets FILE` asks a passphrase twice (at least 12 characters) and writes
  every secret, decrypted, into one file encrypted with a key derived from the passphrase (Argon2id,
  64 MiB, 3 passes) and AES-256-GCM. The file is readable only by administrators.
- `alyvix-server --import-secrets FILE` asks the passphrase and stores every value with the master
  key of the new machine. The orchestrator must be stopped.
- The internal CA is not exported: the new machine creates its own.
- Keep the export file and its passphrase apart from each other and from the database backup.

## 16. Admin commands

Every command but the diagnostics `--client-rdp` and `--rdp-sessions` needs an elevated prompt
(Windows) or root (Linux), and every command prints plain messages. The diagnostics change
nothing and work with what the account that runs them may see and the credentials given to them.
On Windows `--client-rdp` without `--show` to this machine (`127.0.0.2`) connects only when it
can see that a service of Windows listens on the port of the Remote Desktop, and only an
administrator can see that; `--show` opens the window without this check, and still sends the
password only with Network Level Authentication. On Linux both forms check who listens on the
port first.
Passphrases are read with a hidden prompt, never from the command line. The database password of
`--configure` may be an argument, but a password on a command line is seen by the other local
users while the command runs: by hand prefer `--setup`, which asks it hidden; scripts and the
Windows installer give it on the standard input with `--configure -`.

| Command | What it does |
| --- | --- |
| `--orchestrator` | Runs the orchestrator in this terminal (Ctrl+C stops it). |
| `--webserver` | Runs the web server in this terminal. |
| `--configure KEY=VALUE …` | Sets values of `config.json` (the keys are listed in the README), checks that a server starts with the result, writes it whole and applies its permissions ([section 11](#11-file-and-folder-permissions)). Never prints the password. |
| `--setup` | The same keys, asked one by one in a console; the password without showing it. |
| `--install-service` | Windows: installs the two services and removes the old ones (see [section 12](#12-services)). |
| `--uninstall-service` | Windows: removes the two services and the logon tasks of the agents (`alyvix_client_*`). The configuration, the data and the [values left for the installer](#the-values-left-for-the-installer) stay. |
| `--install-runner-service` / `--uninstall-runner-service` | Windows: installs / removes the service of a runner (see [section 12](#12-services)). |
| `--new-runner-token FILE` | Writes a new enrolment token of a runner into a new or empty `FILE` (mode `0600` on Linux; on Windows the permissions of its folder) and prints only its SHA-256, for `runners.json`. It refuses a file that is not empty. It needs no administrator: on Linux it runs as the runner account, so the file is that account's. |
| `--fix-permissions` | Applies the permissions of [section 11](#11-file-and-folder-permissions) now. |
| `--db-tls-init DIR` | Certificates and configuration lines for PostgreSQL TLS. The key is born closed: mode `0600` on Linux; on Windows (elevated prompt only) the system and the Administrators, whatever the permissions of `DIR`, and the administrator gives the account of PostgreSQL the right to read it after the move. On Windows the highest folder it creates gets the permissions of a data folder, so a `DIR` in the data folder does not leave that folder open. |
| `--new-master-key` | Encrypts every secret and `encrypted_password` again under a new master key. It writes the new key as `master.key.next` first, so an interrupted run can simply be repeated. The orchestrator must be stopped. |
| `--export-secrets FILE` / `--import-secrets FILE` | Disaster recovery ([section 15](#15-disaster-recovery)). |
| `--migrate-legacy` | Copies the database of the Python version; secrets go to the store. |
| `--license-request`, `--import-license FILE` | License. |
| `--client-rdp`, `--rdp-sessions` | Diagnostics. |

## 17. Installation checklist

1. Install the executable, `static` and `alyvix_client` in a folder writable only by
   administrators / root, and Python with Alyvix in a `python_home` writable only by them too.
2. Enable TLS on PostgreSQL (`--db-tls-init`), restrict `pg_hba.conf` to `hostssl`, set
   `ssl_root_cert` and `host` in `config.json`.
3. Write `config.json` with `server.database.password` in clear text (`--setup`, `--configure` or
   by hand), and `mapping.json`.
4. Windows: `alyvix-server --install-service`, then start `AlyvixOrchestrator` and
   `AlyvixWebServer`. Linux: `systemctl enable --now alyvix-orchestrator alyvix-web-server`.
5. Check that `config.json` now has `encrypted_password` and no `password`.
   Upgrade from the Python version: stop both services, run `alyvix-server --migrate-legacy
   --dry-run`, then `alyvix-server --migrate-legacy`, start the services again and remove the
   `alyvix_service` lines from `pg_hba.conf`.
6. Linux: set `security_layer=tls` (or `negotiate` with a certificate) in `xrdp.ini`, mount `/proc`
   with `hidepid=invisible`, keep the agents' homes `0700`.
7. Export the secrets (`--export-secrets`) and keep the file and its passphrase in two safe places.

In containers the steps are in [docs/containers.md](docs/containers.md#first-start-step-by-step):
the password comes from `server.database.password_file` instead of steps 3 and 5, and the state
volume is protected and backed up like the master key it holds.

## 18. Limits and open items

- **Administrators and root can read everything.** They can stop the orchestrator, read the master
  key and decrypt the store. This is inherent: whoever controls the machine controls Alyvix. With
  user-scope DPAPI it would be the same, because an administrator can run code as SYSTEM.
- **An agent account sees its own tenant's data.** A test case that is compromised can read and
  change the other test cases of the same tenant and stop or screenshot its own desktop; it cannot
  reach other tenants, the secrets store or the database.
- **An attacker inside the web server** can do what the API lets an admin do while the attacker is
  there (it holds the database password in memory), and can stop or screenshot agents. It cannot
  read RDP passwords, test case keys, NATS keys or OpenTelemetry credentials, start test cases, or
  read tenant folders. It can write the table of the agents, and that alone gives it none of
  these: a key goes only to a port that the account of the row listens on, and the account of
  the web server is never taken as the account of an agent (section 6).
  The runners are declared in `runners.json`, a file of the configuration folder that the web
  server can read and not change: each entry has the name of the runner, the name of its tenant
  and the SHA-256 of its token, and the orchestrator reads the file every 15 seconds. The runner
  endpoint keeps the declared list in memory and decides by it alone: an enrolment needs a token
  whose SHA-256 is declared, for a tenant that exists, and a connection with a certificate needs
  a row with a declared name and the tenant of the declaration. The API no longer creates or
  changes runners. So who is inside the web server **cannot enrol a runner of its own** and be
  given the runs of a tenant. What stays possible for it, by writing the database or through the
  API: to revoke a runner or break its row (the runs of its tenant wait; nothing is disclosed); to
  rename tenants so that a declared name points to another tenant (the runs of that tenant then go
  to a runner that the administrator of the server installed, not to one of the attacker); to
  bind the certificate of a runner whose key it holds to the row of another declared runner,
  which needs that key first (the code of a test case can read the key of its own runner, see
  below); and, as before, **to save a test case of a tenant that sends the secrets of its runs
  elsewhere, because the API lets an editor save test cases**. The declared runners close the
  enrolment of a foreign runner, not this last way. Every runner is in the table of the runners
  with its tenant, and every enrolment is in the log with the address it came from.
- **Audit of the accesses to the secrets store** (SACL and Security log events on Windows, an audit
  rule and the netlink audit socket on Linux, `AUDIT` rows and a webhook): planned, not implemented
  yet.
- **An attacker inside the web server who also controls an agent account.** The web server
  writes the table of the agents, because the API lets an administrator move an agent to
  another tenant, and the orchestrator sends an agent the test case key of the tenant that its
  row names. So who controls the web server *and* the desktop account of an agent (a test case
  of one tenant that was compromised) can move that agent to another tenant and be given the
  key and the folder of that tenant. A database role with fewer rights would not close this: it
  is what the API does.
- **An OpenTelemetry endpoint written with `http://`** is used as it is written, as the previous
  versions did, and the authorization header and the tenant secret of the channel then travel
  in clear. The orchestrator writes a warning in its log each time it prepares such a channel.
  Write `https://` unless the collector is on the same machine or on a network of its own.
- **Links inside a folder whose permissions are reset (Windows).** The reset of a folder and of
  what it holds does not follow a junction, also when the folder itself was emptied and turned
  into one: the junction gets the permissions, the folder that it names keeps its own (measured
  on Windows Server 2019, and checked by a test at every build). It does change a
  file that has a second name inside the folder (a hard link), but Windows lets an account make
  such a name only for a file that it can already write, so the reset reaches nothing that the
  account could not change itself.
- **The code folders are only reported.** A program folder or a `python_home` that others can
  change is an error in the log of the orchestrator, not a refused start; only
  `--install-service` refuses. What the folders hold is not read at the start.
- **Domain controller unreachable**: resolving a domain agent account needs the domain controller or
  a cached logon; while it fails the agent is refused.
- **Memory**: secrets are not wiped from memory after use.
- **Disk space of a tenant**: the storage quota of a tenant (section 9) is checked before a write,
  so writes of one tenant at the same moment can go over it by their own size; the tenant folders
  on disk and the table `log` are outside it.
- **Runs of the new test cases** (`docs/alpha.md`): a run has the account of the process that
  starts it and an environment of its own. On Windows it is inside a job object with limits,
  which nothing it starts can leave. On Linux it leads a session and a process group of its
  own, so it never has the terminal of a runner that was started by hand; a process that leaves the
  group on purpose is not killed with the run, and the processes and the memory of one run are
  not limited one by one. The files that ship limit the whole runner instead (the unit
  `alyvix-runner.service`: `TasksMax`, `MemoryMax`, no swap; `compose.yaml`: `pids_limit`,
  `mem_limit`, the size of `/tmp`; the Helm chart: `runner.resources`, the size of `/tmp`), so
  one run can take what the other runs of the same runner need, but not the machine. The server
  runs no test case on its own machine. **On a runner the code of a test case can read what the account of the
  runner can read, and this includes the key and the certificate of the runner**
  (`identity.json` in its state folder). A program that holds them can connect to the
  orchestrator as that runner and be given the runs of the tenant that the runner serves, with
  their secrets and their files; and the code of a run can change the folder of the Python
  packages for the runs after it. **For this reason a runner serves one tenant only**: the
  tenant is the one of its entry in `runners.json`, no request changes it, a name that the
  registry has for another tenant is not accepted, and no runner serves every
  tenant, so the runs, secrets and files that the code of a run can reach through its runner
  belong to its own tenant. What else it reaches is of no tenant and is not closed by this: the
  network of the runner (the address of the metadata service of a cloud machine too, unless it
  is blocked: [docs/containers.md](docs/containers.md#the-network-of-the-runners)), the files of
  the machine that every account may read, and the settings of the account of the runner, such
  as the address and the credentials of its package index. A runner is
  revoked, which closes its connections and refuses its certificate, when a test case that ran
  on it is in doubt; a machine that passes to another tenant is declared again under a new name,
  with a new token and an empty state folder.
- **Verification on real machines**: the assumptions this design relies on were checked on Windows
  Server 2019 (LocalSystem reading other users' processes, socket owner lookup, a non-admin virtual
  account on port 443, DPAPI machine scope, RDP with NLA only). The Linux checks (`tools/verify/
  verify_linux.sh`: POSIX ACLs, `/proc` peer lookup, the web server unit, `hidepid`, `xrdp.ini`)
  must be run on the target Linux machines before production use.
- **Containers**: the Compose deployment is checked end to end by the workflow `containers.yml`;
  the Helm chart is installed by the same workflow in a cluster of one node made with kind, where
  a runner enrols and runs a test case with the browser. What else is not
  tried is listed in [docs/containers.md](docs/containers.md#what-the-workflow-checks).
