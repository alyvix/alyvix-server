<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Troubleshooting

## Where the messages are

| Source | Where |
| --- | --- |
| The log of the server | The table `log` of the database: `GET /v6/super-admin/log` (filters by date in `YYYYMMDDhhmmss`). Its level is `server.log_level` (`error` by default; `debug` for more) |
| A service that cannot start (Windows) | The Application event log, source `AlyvixOrchestrator`, `AlyvixWebServer` or `AlyvixRunner` |
| A service on Linux | `journalctl -u alyvix-orchestrator`, `-u alyvix-web-server`, `-u alyvix-runner` |
| The database cannot be reached | `<log folder>/orchestrator/YYYYMMDD_AlyvixService.log` and `<log folder>/webserver/...` (Windows: `C:\ProgramData\Alyvix\logs`, Linux: `/var/log/alyvix`) |
| The runner service on Windows | `C:\ProgramData\Alyvix\logs\runner\YYYYMMDD_AlyvixService.log` |
| Containers | `docker compose logs server`, `docker compose logs runner` |
| A request | The answer carries a request id in the header `x-request-id`; the same id is in the log |

To see what happens step by step, stop the service and run the role in a terminal (as an
administrator or root): `alyvix-server --orchestrator`. Set `server.log_level` to `debug` for the
time of the search, and `server.access_log` to `true` to see every request of the web server.

## Common messages

### Start

| Message | What to do |
| --- | --- |
| `server.database.ssl_root_cert is not set: the connection to PostgreSQL must use TLS (see --db-tls-init)` | Turn TLS on in PostgreSQL and set `ssl_root_cert` ([Database](Database#tls-is-required)) |
| `server.database.ssl_root_cert ... does not exist or cannot be read` | Check the path. On Linux the web server (`alyvix-web`) must be able to read it: `chmod 0644` |
| A TLS error about the certificate or the host name of PostgreSQL | `server.database.host` must be a name in the certificate of PostgreSQL (`localhost`, `127.0.0.1` or the machine name with `--db-tls-init`) |
| `the database password in config.json is not encrypted yet: start the Alyvix Orchestrator first` | The web server started before the orchestrator. Start the orchestrator; the web server tries again |
| `server.database.password_file is set: remove password and encrypted_password from server.database` | Keep only one way for the password ([Configuration](Configuration#the-database-password)) |
| `the database password file ... must belong to root and have mode 0400 or 0600` | `chown root:root FILE && chmod 0600 FILE` |
| `the database password file ... was encrypted on a Windows machine: write the password in it again` | Write the password in clear text into the file again |
| `the database schema is not up to date yet: waiting for the Alyvix Orchestrator` | Normal while the orchestrator upgrades the database. If it lasts, read the log of the orchestrator |
| `cert.crt and cert.key not found in ... (CA-signed) nor ... (self-signed): start the Alyvix Orchestrator once` | Start the orchestrator first: it makes the self-signed certificate |
| `serve on port 443` with an error | Another program uses the port, or `server.port` is wrong |
| `Choose a mode: --orchestrator, --webserver or --runner (see --help).` | On Linux give a mode; the units do it for you |
| `... needs an elevated prompt (Windows) or root (Linux)` | Run the command as an administrator or root |
| `the Alyvix Orchestrator is running: stop it first` | `--new-master-key` and `--import-secrets` need the orchestrator stopped |
| Windows, until the first start of this version: `... belongs to ..., not to the Administrators or to the system` or `... is a link` | The data folder `C:\ProgramData\Alyvix`, or an item in it, was made by an account that is not an administrator, or by an administrator outside an elevated prompt (before the server was installed, for example). If you made it, run the `icacls` command of the message from an elevated prompt; otherwise look at what it holds and delete it. Then install again |
| The installer: `... belongs to ..., not to the system or to the Administrators` or `... is a link`, then `The services of Alyvix Server run as the system from ...` | The program folder was there before the installation, and an account that is not an administrator made it or put something in it: a program or a DLL there would run as the system. Delete the item if you do not know it, or install into another folder (a new folder under `C:\Program Files` is safe), then run the installer again. Nothing was changed |
| The installer: `Only an administrator can change or repair Alyvix Server` | Start the installer from an account of the Administrators group, or from a command prompt opened with "Run as administrator". A standard user who types the password of an administrator in the consent window is not enough |
| `... can be changed by ...: every agent runs code from it` in the log of the orchestrator | The program folder or `system.python_home` lets an account that is not an administrator (Linux: not root) change it. Take that right away, or move the Python to a folder that only administrators change |

### Sign-in

| Symptom | What to do |
| --- | --- |
| Every request answers 401 | Check `certs/jwt/public.pem` in the configuration folder, and restart the web server. The log says `JWT public key not found at ...` |
| Requests with a valid token answer 500 | `mapping.json` is missing from the configuration folder, or one of its JSONPaths is not valid: put it right and restart the web server. The log says `Unable to load the role mapping from ...` |
| A token is refused | It must be signed with RS512 by the key of `public.pem`, and have a future `exp`; the clocks must agree (no tolerance) |
| A user gets 401 on a tenant of `/v6`, or 403 `forbidden` on a tenant of `/alpha/v1` | The tenant must be listed in the claims, through `mapping.json`, unless the user is an administrator; and the role must allow the request (a viewer reads, an editor writes) |
| `{"result": "API VERSION DEPRECATED"}` | The client uses `/v0` to `/v3`: move it to `/v6` |

### Agents and desktops

| Symptom or message | What to do |
| --- | --- |
| The agent stays `disconnected` | Check the license seats; the password of the agent; that the account may log on through Remote Desktop or xrdp; `alyvix-server --rdp-sessions`; and try the connection with `alyvix-server --client-rdp --username <user> --domain <domain> --show`. On Windows, Remote Desktop must accept Network Level Authentication (the default), and `alyvix_client.py` must be the one that came with this version of the server |
| Windows: the agent stays `disconnected` after an upgrade, and the log of the orchestrator says `it is an administrator or a backup operator of this machine` | The account of the agent is a member of the Administrators or of the Backup Operators, and the server no longer gives a desktop to such an account. Take the account out of those groups (it needs only "Remote Desktop Users"). If the test cases need an administrator, set `"allow_administrators": true` in the section `agents` of `config.json` and restart the services: the test cases of that agent can then read the secrets of every tenant |
| Linux: `No connection for ...: nothing listens on port 3389 of this machine` | Start xrdp: `systemctl enable --now xrdp` |
| Linux: `No connection for ...: the program that listens on port 3389 belongs to the user with id ...` | A program of a user took the port of xrdp, and the orchestrator does not send it the password of the agent. Find it (`ss -ltnp 'sport = :3389'`), stop it, start xrdp, and change the password of the agent account if the program was not yours |
| Windows: `No connection for ...: nothing listens on port 3389 of this machine` | Start the Remote Desktop Services: `Start-Service TermService` |
| Windows: `No connection for ...: the program that listens on port 3389 (...) runs as ..., not as a service of Windows` | A program took the port of Remote Desktop while the Remote Desktop Services were stopped, and the orchestrator does not connect to it. Stop it (`Get-NetTCPConnection -LocalPort 3389 -State Listen` gives its process), start the Remote Desktop Services, and change the password of the agent account if the program was not yours |
| Windows, `--client-rdp`: `the program that listens on port 3389 cannot be checked (only an administrator can see it)` | Run the command from an elevated prompt |
| The desktop opens but the agent does not start | Check `system.python_home`, that the agent script is in `<installation>\alyvix_client\alyvix_client.py`, that the Python has the packages of the agent; on Windows the task `alyvix_client_<domain>_<user>` in the Task Scheduler; on Linux `~/.config/autostart/alyvix_client.desktop` and a desktop that starts it |
| `The account of agent ... belongs to agents of two tenants: it gets no tenant folder` | Use one account for one tenant |
| `...: both ... and ... exist; move the test cases by hand, the tenant waits until then` | After an upgrade, merge the old folder into the new one by hand |
| `...: the permissions of ... cannot be set, its test cases do not run` | Check that the account of the agent exists and can be resolved (for a domain account: the domain controller) |
| Tenant `generic` cannot get a folder | `generic` is reserved for the agents without a tenant: rename the tenant |
| The measures do not arrive | Check the time period of the test case: measures outside it are discarded |

### Runners

| Symptom or message | What to do |
| --- | --- |
| `--install-runner-service` says `... can be changed by ...` | Let only the Administrators own and change `runner.json`, the authority file, `runtime_home` and `browsers` |
| The runner is not in `GET /alpha/v1/super-admin/runners` | `runners.json` does not declare it, its tenant does not exist (the log of the orchestrator says `waits for a tenant named ...`), or the file is not valid (the log names the entry and what is wrong). The server reads the file every 15 seconds |
| The runner is not `enrolled` | Check the address in `orchestrator` and the firewall of port 7444, then the log of the runner (below) |
| `The runner cannot enrol yet: ...` in the log of the runner | It waits by itself: its tenant does not exist yet, or the server has not read a valid `runners.json` yet. Create the tenant, or correct the file |
| The log of the runner says `The runner cannot enrol yet: The token is not declared in runners.json on the server ...` | The SHA-256 of the token in the token file is not in `runners.json`, or the server has not read it yet: put the line of `--new-runner-token` into the entry of the runner. The runner keeps trying and enrols by itself |
| `the orchestrator refused the enrolment (enrolment_refused): The token was used before, or the runner is revoked ...` | The token works once, and the runner has no certificate any more (lost state folder), or it was revoked with `DELETE`: empty the token file, run `alyvix-server --new-runner-token` again, put the new line into `runners.json`, restart the runner |
| `... is declared for the tenant ..., but the registry has a runner with this name for another tenant` in the log of the orchestrator | A runner never passes from one tenant to another: give the entry a new name and a new token |
| `... is not in runners.json, and is revoked` in the log of the orchestrator | Its entry was removed or renamed. Put it back with the same name and tenant: the runner comes back with its certificate |
| `This server speaks version N of the runner protocol.` | Give the runner and the server the same version |
| `browser_sandbox` is `false` | In a container: start it with `runner-seccomp.json`. On a host: check that unprivileged user namespaces are allowed (on Ubuntu, AppArmor may restrict them) |
| `browser_sandbox` is `null`, or `The browser of the test cases does not start on this runner` | The runtime or its browsers are missing, or `browsers` points to another folder: `alyvix browsers install` |
| `The license lets N headless runs go at the same time; the server has M slots` | The license limits the runs: see [License](License#seats) |
| A schedule warns, or a run does not start, with `No runner of the tenant ... has the browser Firefox` (`capability_missing`) | The test case asks for a browser that no runner of that place has. On a host: `alyvix browsers install firefox` in the browsers folder of the runner, then restart the runner. In a container: build the runner image with that browser in `BROWSERS`. Or choose another browser in the settings of the test case |
| A run failed with `runner_lost` | The runner stopped or lost its connection during the run |
| A run failed with a package code (`package_not_allowed`, `packages_unavailable`, ...) | See [Running new test cases](Running-new-test-cases#python-packages) and `docs/packages.md` |

### Channels

| Symptom | What to do |
| --- | --- |
| Nothing arrives in NATS | The server connects to `tls://<nats_ip_port>` with TLS and the client certificate of the channel; the old measures go only with `nats_influxdb_version` 1, the new runs on `<subject>.v2`. Look for the error of the channel in the log |
| Nothing arrives in OpenTelemetry | The server posts to `<endpoint>/v1/traces` and `<endpoint>/v1/metrics`. Check the CA certificate and the authorization header of the channel |
| Measures of an agent are not sent | The agent has no tenant |

### Uploads

| Message | What to do |
| --- | --- |
| 503 `server_busy`: `The server is handling too many large uploads and downloads at this moment. Try again in a minute.` | Too many test case files, report files or other large bodies arrived together, or too many screenshots and report files were asked for together, and this one waited 30 seconds for its turn. Send it again. If it happens often, look in the log for who sends the uploads |
| 413 `too_large` | The body is over the limit of the route: 64 MiB for a test case file or a report file, 10 MiB for a file of a tenant |
| 422 `storage_full`: `This tenant has no room left on the server (51200 of 51200 MiB)...`; a run failed with `storage_full`; the measures of Alyvix 4 have no screenshots and the log says that the measures of the agents of a tenant are stored without them | The tenant uses all of its storage quota. The cleaner removes its oldest runs when it is above 90 % (every 20 minutes): try again later. If the log says that the tenant needs a higher quota (its test cases and files alone fill it), or it happens again, raise the quota: `PUT /alpha/v1/super-admin/tenants/{tenant_id}/storage` or `server.tenant_storage_quota_mb` (see [Configuration](Configuration#storage-quota-of-a-tenant)) |

## Checking tools

| Tool | What it checks |
| --- | --- |
| `alyvix-server --rdp-sessions` | The desktop sessions as the orchestrator sees them |
| `alyvix-server --client-rdp ... --show` | One RDP connection with a window: what the keeper does, but visible |
| `GET /alpha/v1/server` | Version, what the machine can do and why not, slots, waiting runs |
| `GET /alpha/v1/super-admin/runners` | Each runner of the registry, revoked ones too: enrolled, connections, runtime, browser sandbox, certificate |
| `GET /v6/super-admin/license_status` | The license |
| `tools/verify/verify_windows.ps1` | On a test machine: the Windows features that the server relies on (service accounts, socket owners, DPAPI, RDP, the Python of the agents). It creates temporary users and services and removes them at the end |
| `tools/verify/verify_linux.sh` | The same on Linux (POSIX ACLs, `/proc`, the web server unit, `hidepid`, `xrdp.ini`). Run as root |

Both scripts write a report file next to themselves. Run them on a test machine, not on a server in
production: they create and delete accounts.
