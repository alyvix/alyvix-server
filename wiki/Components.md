<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Components

Alyvix Server is one executable, `alyvix-server` (`alyvix-server.exe` on Windows). It runs in
three roles, each as a service with its own account. Two more programs take part: the agent in
each desktop session, and PostgreSQL.

| Component | What it does | Account | Listens on |
| --- | --- | --- | --- |
| **Orchestrator** | Creates and upgrades the database. Holds the secrets store and the internal certificate authority. Reads the license. Keeps the desktop sessions open and starts the agents. Protects the tenant folders. Schedules the test cases. Receives the measures and sends them to the monitoring channels. Accepts the runners. Deletes old data. | Windows: `LocalSystem`. Linux: `root` | `127.0.0.1:7443` (internal, TLS). The runner endpoint, for example `0.0.0.0:7444`, only when runners are configured |
| **Web server** | The public HTTPS API (`/v4`, `/v5`, `/v6`, `/alpha/v1`) and its documentation page. Checks the token of every request. Asks the orchestrator for everything that needs a secret or a privilege. | Windows: `NT SERVICE\AlyvixWebServer`, a virtual account with no privilege but `SeChangeNotifyPrivilege`. Linux: `alyvix-web`, with only `CAP_NET_BIND_SERVICE` | `0.0.0.0:443` (`server.port`) |
| **Runner** | Executes the new test cases with the Alyvix runtime and its browser, and sends the report back. Serves exactly one tenant. | Windows: `NT SERVICE\AlyvixRunner`. Linux: `alyvix-runner`. Container: user `10001` | Nothing. It only connects out to the runner endpoint |
| **Agent** (`alyvix_client.py`) | Runs inside each desktop session of the server as the account of that session. Runs an Alyvix 4 test case when the orchestrator asks, and sends its measures to the orchestrator. | The operating system account of the agent | `127.0.0.1`, the first free port from 5000 on (HTTPS, client certificate required) |
| **PostgreSQL** | Stores the configuration, the measures of the old test cases and the runs of the new ones. | A database role that you create, not a superuser | `5432` (your choice), TLS only |

The service names:

| Role | Windows service | Linux systemd unit | Container |
| --- | --- | --- | --- |
| Orchestrator | `AlyvixOrchestrator` | `alyvix-orchestrator.service` | `server` image, first process |
| Web server | `AlyvixWebServer` (depends on `AlyvixOrchestrator`) | `alyvix-web-server.service` (`Requires=` the orchestrator) | `server` image, second process |
| Runner | `AlyvixRunner` | `alyvix-runner.service` | `runner` image |

On Windows the name of the service tells the executable which role to take: the command line of
each service is the executable alone. On Linux the unit passes `--orchestrator`, `--webserver` or
`--runner`.

## Who speaks to whom

```mermaid
flowchart LR
    client["API client<br/>(browser, NetEye, scripts)"]
    subgraph server["Server machine"]
        web["Web server<br/>AlyvixWebServer / alyvix-web"]
        orch["Orchestrator<br/>LocalSystem / root"]
        subgraph desktop["Desktop session of one agent account"]
            agent["Agent<br/>alyvix_client.py"]
            a4["Alyvix 4 test case"]
        end
        rdp["Remote Desktop / xrdp<br/>127.0.0.2:3389"]
    end
    db[("PostgreSQL<br/>TLS, verify-full")]
    runner["Runner<br/>AlyvixRunner / alyvix-runner / 10001"]
    nats["NATS server"]
    otel["OpenTelemetry collector"]
    idp["Identity provider<br/>(optional)"]

    client -->|"HTTPS :443, Bearer token"| web
    web -->|"HTTPS 127.0.0.1:7443, internal CA, caller checked by the OS"| orch
    web -->|"SQL over TLS"| db
    orch -->|"SQL over TLS, migrations"| db
    orch -->|"RDP, one connection per agent"| rdp
    rdp -->|"opens the desktop"| desktop
    orch -->|"HTTPS to the agent port: run, stop, screenshot"| agent
    web -->|"HTTPS to the agent port: stop, break, screenshot"| agent
    agent -->|"HTTPS 127.0.0.1:7443: handshake, measures, log"| orch
    agent -->|"starts"| a4
    runner -->|"TLS 1.3 to the runner endpoint, client certificate"| orch
    orch -->|"NATS over TLS: line protocol"| nats
    orch -->|"OTLP over HTTPS: traces, metrics"| otel
    web -->|"HTTPS: public keys (JWKS)"| idp
```

_Every connection, with its direction and protocol. Only three things come from outside the
machine: the API clients, the runners and, for a remote database, the answers of PostgreSQL. The
orchestrator and the agents listen on the loopback address only._

Rules that hold for every connection:

- **The orchestrator knows its caller by the operating system, not by a password.** For each
  loopback connection it asks the system which process holds the other end (Windows:
  `GetExtendedTcpTable`; Linux: `/proc`). The web server must be the `alyvix-server` executable
  running as the web server account. An agent must be a process of an agent account. A connection
  that is not loopback is refused. On Windows the caller also sends the content of a file that
  only its account can read (`proofs\<SID of the account>` in the data folder): Windows names
  the process that created a socket also after that process has ended, so its answer alone is
  not enough there.
- **The internal certificate authority** is made by the orchestrator at its first start. Its
  certificate is `certs/internal/ca.crt` in the state folder (see [Configuration](Configuration)).
  It signs the certificate of the orchestrator, the client certificate of the web server, the
  certificates of the agents and of the runners.
- **The agent accepts only the orchestrator and the web server.** Its HTTPS server asks for a
  client certificate of the internal authority. The orchestrator may ask it to run, stop, break, and
  to take a screenshot. The web server may only ask it to stop, break and take a screenshot.
- **A runner opens every connection itself.** It has no listening port and no database address.
  It trusts the orchestrator by the internal authority and the fixed name `alyvix-orchestrator`.
- **PostgreSQL is always reached with TLS and full verification** of its certificate and host name.

## Start order

```mermaid
sequenceDiagram
    participant S as Service manager
    participant O as Orchestrator
    participant D as PostgreSQL
    participant W as Web server
    participant R as Runner
    S->>O: start (Windows: AlyvixOrchestrator, Linux: alyvix-orchestrator)
    O->>O: master key, internal authority, server id, permissions of files and folders
    O->>D: create the database if missing, run the migrations
    O->>O: listen on 127.0.0.1:7443, start the jobs (desktops, scheduler, publication, cleaner)
    S->>W: start (after the orchestrator)
    W->>O: register: the orchestrator checks the account, gives a client certificate
    W->>O: ask for the database password
    W->>D: wait until no migration is pending
    W->>W: load the token key and mapping.json, listen on :443
    R->>O: connect to the runner endpoint (at any time, it tries again by itself)
```

_The orchestrator prepares everything first. The web server and the runners wait for it and try
again by themselves, so the order of a restart does not matter._

Read more:

- [Desktop sessions and agents](Desktop-sessions-and-agents) for the agent and the desktops.
- [Running new test cases](Running-new-test-cases) for the runners.
- [Security](Security) for the accounts and the channels.
