<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Glossary

| Word | Meaning |
| --- | --- |
| **Agent** | The program `alyvix_client.py` that runs in a desktop session as an agent account and runs the Alyvix 4 test cases. Also the row of the API that describes it (`/v6/{tenant_name}/sessions`) |
| **Agent account** | The operating system account, with a password, in whose desktop an agent runs. One account for one agent |
| **Alyvix 4 test case** | A test case made with Alyvix 4, a `.alyvix` file in the tenant folder. Run by an agent in a desktop. Also called an old test case |
| **Alyvix runtime** | The Python package `alyvix_alpha` with its browsers, which executes a new test case on a runner |
| **Allow list** | The Python packages, with their hashes, that the new test cases of a tenant may use |
| **Channel** | Where the measures of a tenant are sent: a NATS server (line protocol) or an OpenTelemetry collector (OTLP). A tenant may have several |
| **Control** | What an agent should do: `play`, `break`, `manual` or `stop` |
| **Desktop keeper** | The job of the orchestrator that keeps the desktop of each licensed agent connected |
| **Enrolment token** | A secret in a file of a new runner that lets it get its certificate, made by `alyvix-server --new-runner-token`. It works once, and only while `runners.json` on the server has its SHA-256 |
| **Identity provider** | An OpenID Connect service where users sign in; its tokens are accepted by `/alpha/v1` |
| **Internal authority** | The certificate authority that the orchestrator makes for itself. It signs the certificates of the web server, the orchestrator and the runners |
| **Location** | A label of a runner. A schedule may ask for a location, so that its runs happen in a given place |
| **Logon task** | What starts the agent when the agent account logs on: a Task Scheduler task on Windows, an XDG autostart entry on Linux |
| **mapping.json** | The rules that turn the claims of a signed token into roles and tenants |
| **Master key** | The key that encrypts the secrets store |
| **Measure** | A timed step of a test case: a transaction of an Alyvix 4 test case, or a span with an item of a new one |
| **New test case** | A test case made with the new Alyvix tools, stored in the server, run by a runner without a desktop. Its routes are under `/alpha/v1` |
| **Orchestrator** | The role of `alyvix-server` that holds the secrets and does all the work that needs them. Runs as LocalSystem or root |
| **Personal access token** | A token that starts with `axp_`, made by a user for scripts, valid for `/alpha/v1` only |
| **Report** | The file (`.report.alyvix`) that a runner sends back at the end of a run |
| **Revision** | A saved version of a new test case. A schedule runs the head revision or a fixed one |
| **Run** | One execution of a test case |
| **Runner** | The role of `alyvix-server` that executes new test cases. A service on a host or a container. It serves one tenant, and is declared in `runners.json` of the server |
| **Runner endpoint** | The TLS port of the orchestrator where the runners connect (`alpha.runner.listen`) |
| **Schedule** | When and where a new test case runs: an interval, a time period, a location |
| **Seat** | A unit of the license. Each agent holds one; each run of a new test case in progress holds one |
| **Secrets store** | The encrypted folder of the orchestrator where every password, key and credential is kept |
| **Server id** | The id of the installation, made once. The license is bound to it |
| **Session** | In `/v4` to `/v6`, the old name of an agent (`/sessions` routes). Also a desktop session of the system |
| **Shape** | One of the three ways to install: a server with desktop sessions, a server in containers, a runner on one more machine |
| **Slot** | A place for one run at a time on a runner |
| **Tenant** | A customer or a group whose agents, runners, test cases, measures and channels are kept apart from the others |
| **Tenant folder** | `<test_case_path>/tenants/<tenant>`: the `.alyvix` files of a tenant, readable only by its agent accounts |
| **Time period** | Ranges of time, in the clock of the server, when a test case may run and when its measures are kept |
| **Web server** | The role of `alyvix-server` that serves the HTTPS API without administrator rights |
