<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Old and new test cases

One server runs two kinds of test cases. They are made with different tools, need different
things and run in different places.

| | Alyvix 3 test cases (old) | New test cases |
| --- | --- | --- |
| File | A `.alyvix` file | A test case archive (`application/vnd.alyvix.testcase+zip`) |
| Where the file lives | In the tenant folder on the server: `<test_case_path>/tenants/<tenant folder>` | In the database, sent through the API |
| Who runs it | The **agent**, inside a desktop session of the server machine | A **runner**, with the Alyvix runtime and a browser, without a desktop |
| What the server machine needs | The Python of Alyvix 3, Remote Desktop (Windows) or xrdp (Linux), one operating system account for each agent | Nothing more. The runner needs the runtime and its browsers |
| How runs are planned | Each agent runs its enabled test cases one after the other, in a loop, while its control is `play` | A schedule of the test case (an interval, a location, a time period) |
| API | `/v4`, `/v5`, `/v6` | `/alpha/v1` |
| Switch | Always on | `alpha.enabled` in `config.json` |
| License seat | Each agent holds one seat, also when it is idle | Each run that is in progress holds one seat |
| Measures | Sent by the agent to the orchestrator | Inside the report that the runner sends back |

```mermaid
flowchart LR
    subgraph old["Alyvix 3 test case"]
        file4[".alyvix file in the tenant folder"]
        worker["Orchestrator: worker of the agent<br/>and internal endpoint"]
        agent["Agent in a desktop session"]
        oldpython["Python of Alyvix 3"]
    end
    subgraph new["New test case"]
        archive["Test case archive in the database"]
        scheduler["Orchestrator: scheduler<br/>and runner endpoint"]
        runner["Runner"]
        runtime["Alyvix runtime and browser"]
    end
    store[("PostgreSQL")]
    channels["NATS, OpenTelemetry"]

    file4 -->|"path sent with the run request"| worker
    worker -->|"HTTPS: run"| agent
    agent -->|"starts"| oldpython
    agent -->|"measures"| worker
    archive -->|"due run"| scheduler
    scheduler -->|"TLS: start, test case file"| runner
    runner -->|"starts"| runtime
    runner -->|"report file"| scheduler
    worker -->|"measures"| store
    scheduler -->|"run, spans, measures"| store
    worker -->|"publishes"| channels
    scheduler -->|"publishes"| channels
```

_The two paths side by side. Both end in the same database and the same monitoring channels of
the tenant; see [Performance data](Performance-data) for what is sent._

## What the old test cases need

- A server with desktop sessions: **shape 1**, on Windows or Linux.
- The Python of Alyvix 3 on the server, with the packages that the agent needs (see
  [Requirements](Requirements)). `system.python_home` in `config.json` names its folder.
- The agent script, `alyvix_client/alyvix_client.py`, in the installation folder of the server.
- `system.test_case_path`: the folder under which the orchestrator makes one protected folder for
  each tenant.
- For each agent, an operating system account with a password, which may log on through Remote
  Desktop (Windows) or xrdp (Linux).
- A license with at least as many seats as agents.

The steps are in [Install on Windows](Install-on-Windows) and [Install on Linux](Install-on-Linux).
How the desktops stay open is in [Desktop sessions and agents](Desktop-sessions-and-agents).

## What the new test cases need

- `alpha.enabled` set to `true`, and a runner endpoint (`alpha.runner.listen`).
- At least one runner. The server machine starts no run of a new test case on its own: every run
  goes to a runner.
- A license with free seats: the seats that the agents do not hold.

The steps are in [Add a runner](Add-a-runner) and [Install with containers](Install-with-containers).
What a runner does with a run is in [Running new test cases](Running-new-test-cases).

## Both on one server

A server with desktop sessions can run the new test cases too:

1. Set `alpha.enabled` to `true` and `alpha.runner.listen` in `config.json`, then restart the
   orchestrator and the web server. The orchestrator creates the database schema `alpha`.
2. Add one runner (shape 3). It may run on the server machine itself or on another machine.

The two kinds then share the server like this:

- **The same tenants.** A tenant has agents, runners, old and new test cases. A runner serves one
  tenant only.
- **The same license.** The agents take their seats first, by their id: the first agents up to the
  number of seats of the license hold one seat each, also when idle. The runs of the new test cases
  use the seats that are left, and never more than the slots of the runners. When the license
  limits the runs, the orchestrator writes a warning with the numbers.
- **The same database.** The old tables are in the schema `public`; the new ones in the schema
  `alpha`.
- **The same monitoring channels** of the tenant. The NATS subject of the new runs ends in `.v2`,
  so both kinds can be told apart.
- **The same retention settings** (`successful_retention_period`, `failed_retention_period`).

A server in containers (shape 2) runs only the new test cases: with `alpha.enabled` on (as the
Compose file and the chart set it), the desktop jobs do not start in a container.
