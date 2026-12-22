<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Upgrade

## To a new version of this server

The orchestrator upgrades the database by itself at its start; the web server waits for it. A
runner and its server must speak the same version of the runner protocol, so upgrade them together.

Before you start, back up the database and the state folder (see
[Backup and restore](Backup-and-restore)).

**Windows: check the accounts of the agents first.** From this version an account that is a
member of the Administrators or of the Backup Operators of the machine gets no desktop and no
test case, because its test cases could read the secrets of every tenant. Take the agent
accounts out of those groups before the upgrade (they need only "Remote Desktop Users"), or,
if the test cases need an administrator, add `"allow_administrators": true` to the section
`agents` of `config.json` (see [Configuration](Configuration#agents)).

**Windows, with the installer:** open the `.msi` of the new version (or run it without pages:
`msiexec /i alyvix-server-<version>-x64.msi /qn`). It stops the services, replaces the files and
starts the services again; a runner service on the same machine is stopped and started with them.
The pages show the current settings, and only what you change there is written. If the
installation fails, Windows puts the old version back and starts its services again. The
installer also takes over a server that was installed by hand in the same folder.

**Windows, by hand** (PowerShell as Administrator):

```powershell
Stop-Service AlyvixWebServer, AlyvixOrchestrator
Copy-Item .\alyvix-server.exe "C:\Program Files\Alyvix\server\alyvix-server.exe"
Copy-Item .\alyvix_client\alyvix_client.py "C:\Program Files\Alyvix\alyvix_client\alyvix_client.py"
& "C:\Program Files\Alyvix\server\alyvix-server.exe" --install-service
Start-Service AlyvixOrchestrator, AlyvixWebServer
```

`--install-service` sets the services again; running it on an installed server is safe.

**Linux, with the package:** install the new `.deb` or `.rpm` with the package manager
(`apt-get install ./alyvix-server_<version>-1_amd64.deb` or
`dnf install ./alyvix-server-<version>-1.x86_64.rpm`). It restarts the services that were running.

**Linux, by hand** (as root):

```bash
systemctl stop alyvix-web-server alyvix-orchestrator
install -m 0755 alyvix-server /usr/lib/alyvix/server/alyvix-server
install -m 0644 alyvix_client/alyvix_client.py /usr/lib/alyvix/alyvix_client/alyvix_client.py
install -m 0644 packaging/linux/*.service /etc/systemd/system/
systemctl daemon-reload
systemctl start alyvix-orchestrator alyvix-web-server
```

**Containers:** build or pull the new images, then `docker compose up --detach` (or
`helm upgrade` with the new `image.*.tag`). The server uses the strategy `Recreate` in the chart, so
two orchestrators never use the same volumes.

**Runners:** stop the runner, replace the executable and, when needed, the runtime, start it again.
A runner of another protocol version is refused with the code `protocol_version`, and the server
writes it in its log.

The agents restart with their desktop. The orchestrator rewrites the logon tasks at its start.

**The storage quota of the tenants.** A version that brings it limits each tenant to
`server.tenant_storage_quota_mb` of the database, 51200 MiB (50 GiB) when the setting is missing.
At its first pass, when the orchestrator starts, the cleaner counts what every tenant stores, and a tenant above
90 % of its quota loses its oldest runs and measures until it is at 90 %. If a tenant stores more
than that and must keep it, raise `server.tenant_storage_quota_mb` in `config.json`, or set it to
`0` for no limit, **before the first start of the new version**; give a single tenant a quota of
its own later with `PUT /alpha/v1/super-admin/tenants/{tenant_id}/storage`. See
[Configuration](Configuration#storage-quota-of-a-tenant).

**The runners made in the API.** A version that reads `runners.json` accepts only the runners
declared there, and no longer creates runners in the API. Declare every runner that you created
with `POST /alpha/v1/super-admin/runners` in `runners.json` **before the first start of the new
version**: the same name, the name of its tenant, its location and slots, and the `token_sha256`
of a new token (`alyvix-server --new-runner-token`, see
[Add a runner](Add-a-runner#step-2-declare-the-runner-in-runnersjson)). Such a runner keeps its
certificate and works at once; the new token is needed only if it loses its state folder. A
runner that is not declared is revoked at the first start; it comes back, with its certificate,
once it is declared. With Compose, set `RUNNER_TENANT` (and `RUNNER_NAME`, `RUNNER_LOCATION`,
`RUNNER_SLOTS` as the runner was created) in `images.env` and run `start.sh`. With Helm, give each
entry of `runners` its `tenant`, and either `tokenSha256` with its `tokenSecret` or no
`tokenSecret`, so that the chart makes a new token.

## From the old Python server or the C# service

The old installations kept their data in the database **`alyvix_service`**, their secrets in clear
columns of the database and in certificate files, and the test case folders in
`<test_case_path>/<tenant>-<id>`. This server moves all of it.

```mermaid
flowchart LR
    subgraph old["Old installation"]
        olddb[("alyvix_service<br/>sessions, flow_ columns, secrets in columns")]
        oldfiles["certs/nats, certs/otel<br/>channel_<id> files"]
        oldfolders["test_case_path/<tenant>-<id>"]
        oldsvc["Services: Alyvix Service, AlyvixServer, Alyvix Server"]
    end
    subgraph new["This server"]
        newdb[("alyvix_server<br/>agents, agent_testcases, no secrets")]
        store["Secrets store"]
        newfolders["test_case_path/tenants/<tenant>"]
        newsvc["AlyvixOrchestrator, AlyvixWebServer"]
    end
    olddb -->|"--migrate-legacy: one transaction"| newdb
    olddb -->|"--migrate-legacy: secret columns"| store
    oldfiles -->|"orchestrator at its start, then deleted"| store
    oldfolders -->|"orchestrator, first folder pass"| newfolders
    oldsvc -->|"--install-service removes them, and the task alyvix_check_service"| newsvc
```

_What goes where. The old program folders stay: delete them once the new server works._

What stays as it was, on Windows:

- the configuration and state folder `C:\ProgramData\Alyvix`, with `config.json`: the key
  `sessions` is still read (now `agents`), `server.python_home` is still read when
  `system.python_home` is empty, and `jwt_bypass_address` is ignored with a warning;
- the license files and the registry value `HKLM\Software\Alyvix\server_id`;
- the logon tasks `alyvix_client_<domain>_<user>`, which the orchestrator recognises and rewrites.

What changes for the clients: every request needs a token, from every address. The API versions
`/v0` to `/v3` are no longer served.

### Steps on Windows

1. **Back up** the database `alyvix_service` and the folder `C:\ProgramData\Alyvix`.
2. **Start the old service once if it is older than 2.9.0**, so that it upgrades its database;
   `--migrate-legacy` refuses older versions.
3. **Stop the old services**, so that the old database does not change during the copy. Step 7
   (`--install-service`) removes them: `AlyvixServer`, `Alyvix Server`, and `Alyvix Service` of
   the C# version with its scheduled task `alyvix_check_service`. Until then, turn the task off
   first, because it starts `Alyvix Service` again every minute:

   ```powershell
   Get-Service "Alyvix*"
   Disable-ScheduledTask -TaskName alyvix_check_service -ErrorAction SilentlyContinue
   Stop-Service "Alyvix Service", "AlyvixServer", "Alyvix Server" -ErrorAction SilentlyContinue
   ```

4. **Turn TLS on in PostgreSQL**, as in [Install on Windows](Install-on-Windows#1-postgresql-with-tls),
   with the lines for `alyvix_service` in `pg_hba.conf` too (the command `--db-tls-init` prints them).
5. **Put the new files in place** (steps 2 and 4 of [Install on Windows](Install-on-Windows)), and add
   to `config.json` `server.database.ssl_root_cert` and a `host` that the certificate names, with
   `--setup` or with a command (or with an editor):

   ```powershell
   & "C:\Program Files\Alyvix\server\alyvix-server.exe" --configure server.database.host=localhost `
       "server.database.ssl_root_cert=C:\ProgramData\Alyvix\db-tls\root.crt"
   ```

6. **Copy the database**, before the first start of the new services:

   ```powershell
   & "C:\Program Files\Alyvix\server\alyvix-server.exe" --migrate-legacy --dry-run
   & "C:\Program Files\Alyvix\server\alyvix-server.exe" --migrate-legacy
   ```

   See [Database](Database#the-move-from-the-old-database) for what it does.
7. **Install and start** the new services (step 6 of [Install on Windows](Install-on-Windows)).
   `--install-service` removes the old services and the task `alyvix_check_service` first; it
   prints each one it removes, and stops with the name of a service that does not stop. At
   its start the orchestrator moves the secrets of the old certificate files into the store and
   deletes the files, encrypts the database password of `config.json`, and moves the test case
   folders into `tenants/`.
8. **Check** that `config.json` has `encrypted_password` and no `password`, that the agents connect,
   and that each tenant folder was moved. When both an old and a new folder exist for a tenant,
   the orchestrator moves nothing and writes an error: move the test cases by hand.
9. **Remove** the `alyvix_service` lines from `pg_hba.conf`, and export the secrets
   (see [Backup and restore](Backup-and-restore)).

On Linux the steps are the same with the paths of [Install on Linux](Install-on-Linux).
