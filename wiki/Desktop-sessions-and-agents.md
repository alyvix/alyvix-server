<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Desktop sessions and agents

Alyvix 4 test cases need a real desktop. On a server of shape 1 the orchestrator keeps one desktop
session open for each **agent**, starts the agent program in it, and gives it the test cases to
run. This page explains how.

## The parts

| Part | What it is |
| --- | --- |
| Agent account | An operating system account with a password, one for each agent. You create it |
| Agent | A row of the API (`/v6/{tenant_name}/sessions`): the account, its password, the screen size, the control, the test cases that it runs. It belongs to one tenant |
| Desktop keeper | A job of the orchestrator that keeps the desktop of each licensed agent connected, with its own RDP client |
| Logon task | What starts the agent program when the account logs on: a Task Scheduler task on Windows, an XDG autostart entry on Linux |
| Agent program | `alyvix_client.py` in the installation folder, run by the Python of Alyvix 4 as the agent account |
| Worker | A job of the orchestrator, one for each licensed agent, that asks the agent to run its test cases, one after the other |

```mermaid
sequenceDiagram
    participant K as Desktop keeper (orchestrator)
    participant S as Remote Desktop / xrdp
    participant T as Logon task
    participant A as Agent (alyvix_client.py)
    participant O as Orchestrator endpoint
    participant W as Worker (orchestrator)
    K->>T: create the logon task of the account
    K->>S: RDP to 127.0.0.2:3389 as the account, with its password
    S->>T: the account logs on
    T->>A: start the Python of Alyvix 4 with alyvix_client.py
    A->>O: handshake: its port (5000 and up) and its certificate
    O->>O: check that this account listens on that port
    loop while the control is play
        W->>A: run the next enabled test case (HTTPS, with the folder of the tenant)
        A->>O: the measures
        A->>O: log lines
    end
```

_From an agent row to a running test case. The orchestrator knows the agent by the account of the
process on the other end of the connection, never by what the agent says._

## How a desktop is kept open

- Only **licensed agents** get a desktop: the first agents by id, up to the number of seats of the
  license. An invalid or expired license gives none.
- New desktops start one after the other, `agents.delay_start` seconds apart (default 3).
- Every `agents.rdp_availability_check_period` seconds (default 8) the keeper looks at the
  sessions of the system:
  - **Connected** (by the keeper or by a person): it is left alone.
  - **Not connected:** the keeper looks again `agents.rdp_disconnection_check_attempts` times
    (default 3), `agents.rdp_disconnection_check_period` seconds apart (default 2), because a
    person may be reconnecting. Then it logs off the disconnected sessions of the account and
    opens a new connection.
- When the **password, the screen size or the scaling** of the agent changes, the keeper logs the
  account off and connects again with the new values.
- With the control **`stop`** the keeper does not take the desktop over.
- When an agent is deleted, or loses its seat, its logon task is removed and its desktop is logged
  off. When the orchestrator stops, it disconnects and logs off every desktop it kept.

You can look at a desktop with a person's eyes: log on as the agent account with a Remote Desktop
client. While your connection is active the keeper leaves it alone; when you disconnect, the
keeper takes it over again. Do not log off: the running test case ends with the session.

## The logon task

**Windows:** a task of the Task Scheduler named `alyvix_client_<domain>_<user>` (lower case),
started at the logon of that user, with the interactive token of the session, so no password is
stored in it. It runs:

```text
cmd.exe /c start "" /min "<python_home>\python.exe" "<installation>\alyvix_client\alyvix_client.py" --orchestrator-port <port> --ca-cert <state>\certs\internal\ca.crt --log-level <level>
```

**Linux:** the file `~/.config/autostart/alyvix_client.desktop` of the user, marked with
`X-Alyvix-Client=true`, which the desktop starts at a graphical logon. It runs
`<python_home>/python3` (or `/usr/bin/python3`) with the same arguments. The orchestrator removes
its entries from the other local users of `/etc/passwd`. `~/.config` and `~/.config/autostart`
have to be plain folders: when one of them is a symbolic link, the orchestrator does not write
the entry and its log says which name to change into a folder.

The orchestrator rewrites the tasks at its start, so a new `python_home` applies after a restart.

## The agent program

- It starts an HTTPS server on `127.0.0.1`, on the first free port from 5000 on, with a
  certificate of its own, and asks for a client certificate of the internal authority.
- It registers its port and the fingerprint of its certificate with the orchestrator. The
  orchestrator accepts the port only if the account of the agent really listens on it, and from
  then on talks only to that certificate.
- The orchestrator may ask it to run a test case, whether it is busy, to stop, to break and to take
  a screenshot. The web server may only ask it to stop, to break and to take a screenshot (for
  `GET /v6/{tenant_name}/sessions/{session_id}/screenshot-grab`).
- It runs each test case in a process of its own and posts the measures to the orchestrator.

It needs, in the Python of `python_home`: Alyvix 4, `gevent`, `flask`, `requests`, `cryptography`,
`opencv-python` and `numpy` (see [Requirements](Requirements#python-shape-1-only)).

## Accounts and passwords

| What | Where it is kept |
| --- | --- |
| The password of an agent account | The secrets store of the orchestrator, encrypted. Given in `POST` or `PUT /v6/{tenant_name}/sessions`, never shown again: `GET /v6/super-admin/sessions` shows `********` when one is stored |
| The account itself | The operating system. The server does not create, change or delete accounts |

Rules:

- One account for one agent. An account used by agents of **two tenants** gets no tenant folder,
  and its test cases do not run.
- The account is a user. A group, a service account of the system or, on Linux, `root` is
  refused when the agent is created (422), and the orchestrator never starts test cases for it.
- On Windows give the domain of the account (`COMPUTERNAME` for a local account, or the domain).
  On Linux leave the domain empty; a directory account may be found as `user@domain`.
- When you change the password of the account in the system, change it in the agent too
  (`PUT /v6/{tenant_name}/sessions/{session_id}` with `password`).
- The agent account runs the Python of Alyvix 4 and the test cases. Give it no more rights than the
  test cases need.

## The control of an agent

| Control | The worker | The keeper |
| --- | --- | --- |
| `play` | Runs the enabled test cases in a loop | Keeps the desktop |
| `break` | The running test case is interrupted; then it waits | Keeps the desktop |
| `manual` | The running test case ends normally; then it waits, so that a person can use the desktop | Keeps the desktop |
| `stop` | The running test case is interrupted; then it waits | Does not take the desktop over |

A new agent starts with `stop` unless you give `control`.

Between two rounds of its test cases the worker waits `session_waiting_period` minutes, less
the `testcase_waiting_period`.

## The tenant folders

The `.alyvix` files live under `system.test_case_path`:

```text
<test_case_path>/
└── tenants/
    ├── generic/        agents without a tenant
    ├── demo/           the tenant "demo"
    └── rome-7/         a tenant whose folder name was taken: <name>-<id>
```

- The folder name is the tenant name made safe for Windows and Linux (no separators, no reserved
  names, at most 100 characters). A tenant cannot be called `generic`.
- Each folder can be read and written only by the agent accounts of its tenant, by the
  Administrators and by root. The web server cannot read it: it asks the orchestrator for the list
  of files (`GET /v6/{tenant_name}/testcase-filenames`).
- The orchestrator applies the permissions again at its start, after every change of agents or
  tenants, and every 10 minutes, because a file moved in keeps the permissions it had. A folder
  whose permissions cannot be set is not used until the next successful pass.
- The folders of the previous versions, `<test_case_path>/<tenant name>-<tenant id>`, are moved
  into `tenants/` at the first pass (see [Upgrade](Upgrade)).

## Status of an agent

`GET /v6/{tenant_name}/sessions` gives `status` for each agent: `disconnected` (no desktop),
`connected` (a desktop, no test case running) or `running`. `status_details` says more.
