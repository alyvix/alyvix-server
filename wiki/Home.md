<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Alyvix Server

Alyvix Server runs Alyvix test cases on a schedule and keeps their measures.

- It is one program, `alyvix-server`, that runs as two or three services.
- It runs the **Alyvix 3 test cases** inside desktop sessions of the server machine. A small
  program in each session, the agent, starts them.
- It runs the **new test cases** on **runners**: services or containers that execute a test
  case with the Alyvix runtime and a browser, without a desktop.
- It stores the measures in PostgreSQL and sends them to your monitoring: NATS with InfluxDB line
  protocol, or OpenTelemetry.
- It offers an HTTPS API. Every request needs a signed token.
- It keeps every password and key in an encrypted secrets store.
- Tenants keep the test cases, the agents, the runners and the measures of different customers
  apart.

This wiki is for the administrator who installs and runs the server. You do not need to read the
code.

## Which installation do I need?

There are three shapes of installation. Choose the one that matches your test cases.

| Shape | What you get | Test cases | Page |
| --- | --- | --- | --- |
| 1. Server with desktop sessions | Orchestrator, web server, PostgreSQL, the Python of Alyvix 3, the agent, Remote Desktop (Windows) or xrdp (Linux) | Alyvix 3 test cases. The new ones too, when you add a runner | [Install on Windows](Install-on-Windows) or [Install on Linux](Install-on-Linux) |
| 2. Server in containers | PostgreSQL, the server, one or more runners, with Compose or Kubernetes | Only the new test cases | [Install with containers](Install-with-containers) |
| 3. Runner on one more machine | The service `AlyvixRunner` (Windows), the unit `alyvix-runner.service` (Linux), or the runner image | Only the new test cases. Added to shape 1 or 2 | [Add a runner](Add-a-runner) |

```mermaid
flowchart TD
    start["Which test cases do you run?"]
    old["Alyvix 3 test cases<br/>(desktop applications, the agent)"]
    new["Only new test cases<br/>(runtime and browser, no desktop)"]
    shape1["Shape 1: server with desktop sessions<br/>Install-on-Windows or Install-on-Linux"]
    shape2["Shape 2: server in containers<br/>Install-with-containers"]
    shape3["Shape 3: runner on one more machine<br/>Add-a-runner"]
    start -->|"some or all"| old
    start -->|"none"| new
    old -->|"install"| shape1
    new -->|"install"| shape2
    shape1 -->|"new test cases too: add"| shape3
    shape2 -->|"more capacity or another place: add"| shape3
```

_How to choose. Shape 1 is needed as soon as one Alyvix 3 test case must run. A runner (shape 3)
can be added to either of the other two._

If you are not sure what the old and the new test cases are, read
[Old and new test cases](Old-and-new-test-cases) first.

## Map of the pages

**Understand**

- [Components](Components): the parts of the server, their accounts and ports, who speaks to whom.
- [Old and new test cases](Old-and-new-test-cases): what each kind needs, and how both live on one
  server.
- [Performance data](Performance-data): who sends the measures, where, and what is in them.
- [Glossary](Glossary): the words of this wiki.

**Install**

- [Requirements](Requirements): systems, PostgreSQL, Python, Remote Desktop or xrdp, ports, license.
- [Install on Windows](Install-on-Windows), [Install on Linux](Install-on-Linux),
  [Install with containers](Install-with-containers), [Add a runner](Add-a-runner).

**Run**

- [Configuration](Configuration): every file and key.
- [Database](Database): the role, TLS, what the server creates, the move from the old database.
- [Desktop sessions and agents](Desktop-sessions-and-agents): how the desktops stay open.
- [Running new test cases](Running-new-test-cases): runners, locations, packages, limits, reports.
- [APIs and sign-in](APIs-and-sign-in): the API versions, tokens, an identity provider.
- [Security](Security): accounts, channels, secrets, what you must protect, known limits.
- [License](License): request, import, what it binds to.

**Maintain**

- [Upgrade](Upgrade), [Backup and restore](Backup-and-restore), [Command line](Command-line),
  [Troubleshooting](Troubleshooting).
