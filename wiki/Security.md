<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Security

This page says how the server protects itself, and what you must protect. The detailed design is
in `SECURITY.md` of the repository.

## Accounts

| Party | Windows | Linux | Container | Rights |
| --- | --- | --- | --- | --- |
| Orchestrator | `LocalSystem` | `root`, seven capabilities, `NoNewPrivileges` | root, six capabilities | Everything: it holds the secrets, opens the desktops, sets permissions |
| Web server | `NT SERVICE\AlyvixWebServer`, only `SeChangeNotifyPrivilege` | `alyvix-web`, only `CAP_NET_BIND_SERVICE` | `alyvix-web`, no capability | Read its configuration, write its log folder, listen on its port |
| Runner | `NT SERVICE\AlyvixRunner`, only `SeChangeNotifyPrivilege` | `alyvix-runner`, no capability | `10001`, no capability | Read its settings and the runtime, write its own folders, start the runtime |
| Agent | The account of the agent | The account of the agent | | Its desktop and the folder of its tenant |
| Admin commands | Elevated prompt | root | One-time container | Every command marked **admin** in [Command line](Command-line) checks this and stops otherwise |

The web server is assumed to be the first target of an attacker: it never keeps the passwords of
the agents, the keys of the test cases or the credentials of the channels. When a request brings
one, it passes it on to the orchestrator and keeps nothing. It holds only, in memory, the database
password, its own client certificate and its HTTPS key.

## Channels

| From | To | Protection |
| --- | --- | --- |
| API clients | Web server | HTTPS, and a valid token on every request (see [APIs and sign-in](APIs-and-sign-in)) |
| Web server, agents | Orchestrator `127.0.0.1:7443` | TLS with the internal authority; the caller is identified by the operating system, and on Windows it also shows a secret that only its account can read; loopback only |
| Orchestrator, web server | Agent | TLS; the agent asks for a client certificate of the internal authority; the caller accepts only the certificate that the agent registered |
| Runner | Runner endpoint | TLS 1.3; only the runners declared in `runners.json`. Enrolment with a token that works once and whose SHA-256 is in `runners.json`, then a client certificate of 30 days, renewed by itself |
| Orchestrator | Desktops | RDP to `127.0.0.2`. Windows: Network Level Authentication only, so the password goes only to a server that already knows it, and only when every program that listens on port 3389 runs as a service account of Windows. Linux: TLS, and only when the program that listens on port 3389 belongs to the system |
| Orchestrator, web server | PostgreSQL | TLS with `verify-full` |
| Orchestrator | NATS | TLS required, client certificate of the channel |
| Orchestrator | OpenTelemetry | HTTPS with the CA and the authorization header of the channel. An endpoint written with `http://` is used as written, with a warning in the log: the header and the tenant secret then travel in clear |

On Linux, set `security_layer=tls` in `/etc/xrdp/xrdp.ini` so that RDP is encrypted with TLS.

The web server speaks HTTP/1.1. It closes a connection that sends nothing, or does not finish
the headers of a request, within 30 seconds. It reads at most 8 large bodies (over 1 MiB) and
unpacks at most 4 uploaded test case or report files at the same time; the other uploads wait
up to 30 seconds and then get the answer 503, which says to try again.

## Secrets store

- Every secret is in the store of the orchestrator: `secrets/` of the state folder, one file for
  each value (one file for all the secrets of a tenant of the new test cases), encrypted with AES-256-GCM under the **master key** `secrets/master.key`.
- **Windows:** the master key is wrapped with DPAPI in the scope of the machine. A copy of
  `secrets\` is useless on another machine.
- **Linux:** the master key is a raw file, `root:root 0600`. Whoever reads it decrypts every
  secret.
- In the store: the database password (when it came from `config.json`), the agent passwords, the
  keys of encrypted Alyvix 4 test cases, the certificates, keys and headers of the channels, the
  secrets of the tenants of the new test cases.
- The database holds no secret. The API never shows a secret again: it shows `********`.
- Logs print `********` in place of a secret.
- `--new-master-key` encrypts everything again under a new key (orchestrator stopped).

## The internal authority

The orchestrator makes its own certificate authority at its first start
(`certs/internal/ca.crt` of the state folder; its key is in the store). It signs the certificate
of the orchestrator, the client certificate of the web server, and the certificates of the runners.
The agents and the runners trust it. It is not exported with the secrets: a new machine makes a
new one, and the runners must then get the new `ca.crt` and enrol again.

## Tenant isolation

- Each tenant folder can be read and written only by the agent accounts of its tenant, the
  Administrators and root.
- The orchestrator binds every request of an agent to its own agent and tenant: it uses the
  account of the process, not what the agent says. It refuses and logs everything else.
- One account in two tenants gets no tenant folder.
- A runner serves exactly one tenant, the one of its entry in `runners.json`. The code of a run
  can read what the runner account reads, including the key of the runner; so a runner never
  serves two tenants. Revoke a runner when a test case that ran on it is in doubt.
- The runner endpoint accepts only the runners that `runners.json` declares, a file that only the
  Administrators or root can change. The web server can read it, not change it: who takes over
  the web server cannot add a runner of their own and receive the runs of a tenant (see
  [Add a runner](Add-a-runner)).
- Measures go only to the channels of their own tenant.

## Files and permissions

The orchestrator sets these at every start, and `--fix-permissions` sets them at once:

| Item | Windows | Linux |
| --- | --- | --- |
| Data folder, the `certs` folders | Administrators full, Users read | root `0755` |
| `config.json`, `mapping.json`, `runners.json`, `certs/jwt`, `certs/webserver` | Administrators full, web server read | `root:alyvix-web` `0640` (folders `0750`) |
| `server_id` | Registry value that users read | `root:alyvix-web` `0640` |
| `certs/internal/ca.crt` | Administrators full, Users read | root `0644` |
| `secrets/`, `license/`, `certs/local/`, logs of the orchestrator | Administrators only | root `0700` / `0600` |
| Logs of the web server | Administrators full, web server modify | `alyvix-web` `0750` |
| The file of `password_file` | Administrators only, content encrypted with DPAPI | Checked, not set: it belongs to root, no right for the group and the others (`0400` or `0600`, for example) |

At every start the orchestrator also checks that the installation folder and `python_home` can be
changed only by root (Windows: only by the Administrators and the system), and writes an error
otherwise.

## What you must protect

1. **The state folder** (`C:\ProgramData\Alyvix` or `/var/lib/alyvix`, the volume `alyvix-state`):
   the master key and the store. On Linux and in containers it is the key to every secret.
2. **The export file of the secrets and its passphrase**, apart from each other.
3. **The private key of your tokens** (`jwt.key`), when you sign your own tokens.
4. **The state folder of each runner** (`identity.json`), and its token file until it has
   enrolled: whoever holds them can connect as that runner and receive the runs of its tenant,
   with their secrets. And **`runners.json`** of the server: whoever can change it decides which
   runners get the runs of a tenant.
5. **The folders of the programs**: the installation folder, the Python of Alyvix 4, the runtime
   and the browsers of the runners. Whoever can change them runs code as the agents, the runners or
   the orchestrator.
6. **The backups of the database**: they hold the measures and the screenshots.
7. **Administrator access to the machines.** Administrators and root can read everything.

Recommended on Linux: mount `/proc` with `hidepid=invisible`, so that agent accounts do not see the
processes of the others, and keep the homes of the agent accounts at mode `0700`.

## Known limits

- Administrators and root of the server machine can read every secret.
- A test case that is compromised can read and change the other test cases of its own tenant, and
  stop or capture its own desktop. It cannot reach other tenants, the store or the database.
- An attacker inside the web server can do, while there, what the API lets an administrator do.
- On Linux a run is a process group without limits of its own: the limits of processes and
  memory are for the whole runner, all its runs together (see
  [Add a runner](Add-a-runner#the-settings-of-a-runner)).
- The server runs no new test case on its own machine: runs need an account for each tenant, which
  does not exist yet.
- Secrets are not wiped from memory after use. Accesses to the store are not audited yet.
- The `tenant_secret` of an OpenTelemetry channel is sent with every message to that channel.
- A domain agent account needs the domain controller, or a cached logon, to be resolved.

The scripts `tools/verify/verify_windows.ps1` and `tools/verify/verify_linux.sh` of the repository
check, on a test machine, the system features that this design relies on (see
[Troubleshooting](Troubleshooting#checking-tools)).
