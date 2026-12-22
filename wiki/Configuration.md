<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Configuration

This page lists every file of the server, every key of `config.json` and `runner.json`, the
format of `runners.json`, and the environment variables. It also says which program writes each file.

## Folders

| Folder | Windows | Linux | Variable that moves it |
| --- | --- | --- | --- |
| Configuration | `C:\ProgramData\Alyvix` | `/etc/alyvix` | `ALYVIX_CONFIG_DIR` |
| State | `C:\ProgramData\Alyvix` | `/var/lib/alyvix` | `ALYVIX_STATE_DIR` |
| Logs (when the database cannot be reached) | `C:\ProgramData\Alyvix\logs` | `/var/log/alyvix` | `ALYVIX_LOG_DIR` |
| Installation | The folder above the folder of the executable, for example `C:\Program Files\Alyvix` | `/usr/lib/alyvix` | `ALYVIX_SERVICE_HOME` |
| Static files of the web server, served under `/static` | `static` next to the executable | `/usr/share/alyvix/static` | `ALYVIX_STATIC_DIR` |

`ALYVIX_CONFIG_FILE` names another `config.json`. On Windows the variables of a service are the
variables of the machine.

## Files and who writes them

| File | Folder | Written by | Content |
| --- | --- | --- | --- |
| `config.json` | Configuration | You: with `--setup`, `--configure` or an editor. The orchestrator replaces the clear database password with `encrypted_password` | The settings below |
| `mapping.json` | Configuration | You | How the claims of a signed token become roles and tenants (see [APIs and sign-in](APIs-and-sign-in)) |
| `runner.json` | Configuration | You | The settings of a runner (see [Add a runner](Add-a-runner#the-settings-of-a-runner)) |
| `runners.json` | Configuration | You, `start.sh` of Compose, or the Helm chart | The runners that the runner endpoint accepts: name, tenant, location, slots and the SHA-256 of the token of each. Read at the start of the orchestrator and every 15 seconds (see [Add a runner](Add-a-runner#step-2-declare-the-runner-in-runnersjson)) |
| `certs/jwt/public.pem` | Configuration | You, or NetEye | The RSA public key that checks the signed tokens |
| `certs/webserver/from_ca/cert.crt`, `cert.key` | Configuration | You | The HTTPS certificate and key of the web server, from your certificate authority. They win over the self-signed ones |
| `certs/webserver/self_signed/cert.crt`, `cert.key` | Configuration | The orchestrator, once, when no certificate is there | A self-signed certificate for the name of the machine, its full name, `localhost` and `127.0.0.1`, valid 10 years |
| `certs/alyvix/public.pem`, `certs/alyvix/signature/public.pem` | Configuration | You (from `packaging/certs/alyvix`), the container image | The public keys of the license service |
| `server_id` (Linux) | Configuration | The orchestrator, once | The id of the installation. On Windows it is the registry value `HKLM\Software\Alyvix\server_id` |
| `HKLM\SOFTWARE\Alyvix\Server\Setup` (Windows, a registry key) | | The orchestrator, at every start, and `--configure` and `--setup`; it stays when the services are removed | The values of `config.json` that the installer proposes again, but the password (see [below](#what-the-installer-reads-on-windows)) |
| `secrets/` | State | The orchestrator | The secrets store, with `master.key` |
| `certs/internal/ca.crt` | State | The orchestrator | The certificate of the internal authority. Everybody may read it |
| `certs/local/private.key`, `public.pem` | State | The orchestrator | The local key pair of the license |
| `license/license.txt` | State | `--import-license`, or the API | The license |
| `alpha/spool/` | State | The orchestrator | Reports of runs that are waiting to be stored |
| `orchestrator/`, `webserver/`, `runner/` (Windows) | Logs | Each service | `YYYYMMDD_AlyvixService.log` |

The orchestrator sets the owning account and the permissions of these files at every start (see
[Security](Security#files-and-permissions)).

## config.json

Only `server.database.username`, the database password (`server.database.password` the first time,
or `server.database.password_file`) and `server.database.ssl_root_cert` are required. Every other
key has a default.

### Setting the values with a command

Two commands write `config.json` for you, from an elevated prompt (Windows) or as root (Linux).
Both keep every other key of the file and its order, and write the file whole, only when the
server would start with it; then they give it its permissions.

- **`alyvix-server --setup`** asks the keys of the table below one by one. The answer in brackets
  is the value in the file, else one found on the machine, else the default; Enter takes it. Found
  on the machine are: on Windows the Python folders and the PostgreSQL that their installers
  registered (the port, and `root.crt` in the data folder) and `C:\alyvix_testcases`; on Linux
  `/usr/bin` when `python3` is there and `root.crt` in the data folder of PostgreSQL. The password
  is typed without showing it, and Enter keeps the one there is. At the end the command shows the
  changes and asks before it writes.
- **`alyvix-server --configure KEY=VALUE …`** sets the keys it is given, for scripts and
  installers. A key that is not given stays as it is. `KEY=` with nothing after it takes the member
  out of the file, so that the server uses its default; the password cannot be taken away like
  this, only replaced.

| Key | Value | Installer property (Windows) |
| --- | --- | --- |
| `system.python_home` | a folder | `PYTHON_HOME` |
| `system.test_case_path` | a folder | `TEST_CASE_PATH` |
| `server.database.host` | text | `DB_HOST` |
| `server.database.port` | a port, 1 to 65535 | `DB_PORT` |
| `server.database.name` | text | `DB_NAME` |
| `server.database.username` | text | `DB_USERNAME` |
| `server.database.password` | text, never printed. It removes `encrypted_password` and `password_file`; the orchestrator encrypts it at its next start | `DB_PASSWORD` |
| `server.database.ssl_root_cert` | a file | `DB_SSL_ROOT_CERT` |
| `alpha.enabled` | `true` or `false` (`1` and `0` are taken too) | `ALPHA_ENABLED` |
| `alpha.runtime_home` | a folder | `RUNTIME_HOME` |
| `alpha.runner.listen` | address and port | `RUNNER_LISTEN` |
| `server.port` | a port | `SERVER_PORT` |
| `orchestrator.port` | a port | `ORCHESTRATOR_PORT` |
| `server.log_level` | `error`, `debug` or `off` | `LOG_LEVEL` |

A key that is not in the table, a value of the wrong type or a text with a control character is
refused with the name of the key, and nothing is written. The command prints one line for each key
that changes (the password as "not shown") and how to start the services again:

```powershell
& "C:\Program Files\Alyvix\server\alyvix-server.exe" --configure server.database.host=db.example `
    server.database.port=5432 "server.database.ssl_root_cert=C:\ProgramData\Alyvix\db-tls\root.crt"
Restart-Service AlyvixOrchestrator -Force; Start-Service AlyvixWebServer
```

```sh
sudo alyvix-server --configure server.database.host=db.example server.database.port=5432
sudo systemctl restart alyvix-orchestrator alyvix-web-server
```

A password on a command line can be seen by the other users of the machine while the command
runs. Type it in `--setup` instead, or give the pairs on the standard input with
`--configure -`, one `KEY=VALUE` per line, with the same rules (the Windows installer does so):

```sh
printf '%s\n' server.database.username=alyvix "server.database.password=$password" |
    sudo alyvix-server --configure -
```

### What the installer reads on Windows

The windows of the Windows installer run without administrator rights and cannot read
`config.json`. So at every start the orchestrator writes the values of the table above, but the
password, as text values under `HKLM\SOFTWARE\Alyvix\Server\Setup`, named as the installer
properties (`ALPHA_ENABLED` is `1` or `0`). A change made with an editor is proposed there too,
once the orchestrator has started with it. Every local account can read this key; no secret is in
it. It stays when the services are removed, so that a later installation proposes the same values.

### system

| Key | Default | Meaning |
| --- | --- | --- |
| `test_case_path` | empty | The folder under which the orchestrator makes `tenants/<tenant>` for the Alyvix 4 test cases. Empty: no Alyvix 4 test case runs |
| `python_home` | empty | The folder of the Python of Alyvix 4 (`python.exe` on Windows, `python3` on Linux). Empty: `python.exe` on the `PATH` (Windows) or `/usr/bin/python3` (Linux). `server.python_home` of earlier versions is still read when this is empty |

### server

| Key | Default | Meaning |
| --- | --- | --- |
| `port` | `443` | The HTTPS port of the web server, on every address |
| `log_level` | `error` | `off`, `error` or `debug`. Any other value means `error` |
| `access_log` | `false` | One line for each HTTP request on the console. These lines never go to the `log` table |
| `webapi_payload_MB` | `10` | The largest answer of the measure routes of Alyvix 4, in megabytes. The largest request body is fixed at 64 MiB |
| `tenant_storage_quota_mb` | `51200` | The disk space that a tenant may use in the database, in MiB (50 GiB), when the tenant has no quota of its own. `0`: no limit. See [Storage quota of a tenant](#storage-quota-of-a-tenant) |
| `web_api.timeout_ext_to_int` | `60` | Seconds that a request to an agent may take |
| `jwt_bypass_address` | | Removed. When it is present, the server writes a warning and ignores it: every request needs a token |

### server.database

| Key | Default | Meaning |
| --- | --- | --- |
| `host` | `localhost` | PostgreSQL. Must be a name in its certificate |
| `port` | `5432` | |
| `name` | `alyvix_server` | The database. The orchestrator creates it when it is missing |
| `username` | required | The role |
| `password` | | The password in clear text, only until the orchestrator starts (see below) |
| `encrypted_password` | | Written by the orchestrator. Do not write it yourself |
| `password_file` | | A file with the password and nothing else. Takes the place of the two keys above |
| `ssl_root_cert` | required in practice | The certificate of the authority that signed the certificate of PostgreSQL. Without it the server does not start |
| `pool_size` | `10` | Connections of each service to the database |

### The database password

Choose one of the two ways:

1. **`password` in `config.json`.** At its next start the orchestrator encrypts the password with
   the master key, writes it as `encrypted_password`, and removes `password` from the file. The
   web server refuses to start while a clear `password` is in the file.
2. **`password_file`.** `config.json` holds no password and is never rewritten.
   - **Linux:** the file must belong to root and give no right to the group and to the others
     (mode `0400` or `0600`, for example); the orchestrator only
     checks this, because a secret mounted by a container platform cannot be changed.
   - **Windows:** at its start the orchestrator encrypts the content of the file with DPAPI
     (machine scope), writes it back as `alyvix-password-file:v1:dpapi:...`, and closes the file to
     everybody but the Administrators. To change the password, write the new one in clear text in
     the file again.

With `password_file`, `password` and `encrypted_password` must not be in the file. The web server
never reads the password itself: it asks the orchestrator.

### agents

The desktops of the agents (shape 1). Times are in seconds; `0` or a missing key means the default.
The name `sessions` of earlier versions is still read.

| Key | Default | Meaning |
| --- | --- | --- |
| `rdp_availability_check_period` | `8` | How often each desktop is checked |
| `rdp_disconnection_check_attempts` | `3` | How many checks say "disconnected" before the desktop is taken over again |
| `rdp_disconnection_check_period` | `2` | Seconds between those checks |
| `delay_start` | `3` | Seconds between the first connections of two desktops |
| `allow_administrators` | `false` | Windows only. `true`: an account that is a member of the Administrators or of the Backup Operators of the machine can be the account of an agent. Leave it `false`: the test cases of such an agent could read the secrets of every tenant. Restart the services after a change |

### orchestrator

| Key | Default | Meaning |
| --- | --- | --- |
| `port` | `7443` | The port of the internal endpoint, always on `127.0.0.1` |

### alpha

The new test cases. Nothing of them exists while `enabled` is `false`.

| Key | Default | Meaning |
| --- | --- | --- |
| `enabled` | `false` | Turns on `/alpha/v1`, the schema `alpha` of the database, the scheduler and the runner endpoint |
| `runtime_home` | empty | The folder of the Python of the Alyvix runtime on the server machine. Today it is only read to report the version of the runtime: the server runs no test case on its own machine |
| `run_time_limit_minutes` | `30` | The longest time of one run. After it the run is killed and stored as failed |
| `runner.listen` | empty | Address and port of the runner endpoint, for example `0.0.0.0:7444`. Empty: no runner can connect. The runners that may connect are the ones of `runners.json` |
| `identity_provider` | none | An OpenID Connect provider for `/alpha/v1`: `issuer`, `jwks_url` (HTTPS), `audience`, `mapping` (written like `mapping.json`). See [APIs and sign-in](APIs-and-sign-in#an-identity-provider) |

A complete example:

```json
{
  "system": { "test_case_path": "C:\\AlyvixTestCases", "python_home": "C:\\Program Files\\Python312" },
  "server": {
    "port": 443,
    "log_level": "error",
    "database": {
      "host": "localhost",
      "username": "alyvix",
      "password_file": "C:\\ProgramData\\Alyvix\\db-password.txt",
      "ssl_root_cert": "C:\\ProgramData\\Alyvix\\db-tls\\root.crt"
    }
  },
  "agents": { "rdp_availability_check_period": 8 },
  "alpha": { "enabled": true, "runner": { "listen": "0.0.0.0:7444" } }
}
```

## Environment variables

- **Any key of `config.json`** can be set with `ALYVIX_` plus its path in capitals, with `__`
  between the levels: `ALYVIX_SERVER__PORT=8443`, `ALYVIX_SERVER__DATABASE__HOST=postgres`,
  `ALYVIX_ALPHA__ENABLED=true`. A variable wins over the file.
- **Never a password.** Every key whose name contains `password` is ignored in the environment: on
  Windows the environment of a service is in the registry, which every user can read. Use
  `password_file`.
- **Runner:** `ALYVIX_RUNNER_<KEY>` over `runner.json`, for example `ALYVIX_RUNNER_ORCHESTRATOR`.
- **Folders:** `ALYVIX_CONFIG_DIR`, `ALYVIX_STATE_DIR`, `ALYVIX_LOG_DIR`, `ALYVIX_SERVICE_HOME`,
  `ALYVIX_CONFIG_FILE`, `ALYVIX_STATIC_DIR` (see above).
- **Command line:** `--port` and `--database` win over the file and the environment (see
  [Command line](Command-line)).

## Settings kept in the database

Some settings are changed in the API, not in a file:

| Setting | Route | Meaning |
| --- | --- | --- |
| `successful_retention_period`, `failed_retention_period` | `PUT /v6/super-admin/settings` | Hours that the measures and runs are kept, for successful and failed ones. They hold for every tenant, for the old and the new test cases |
| `log_retention_period` | same | Hours that the rows of the log are kept |
| `private_key` | same | The key of encrypted Alyvix 4 test cases, for every tenant. It is kept in the secrets store and shown only as `********` |
| Channels | `/v6/super-admin/nats-influxdb`, `/v6/super-admin/otel` | See [Performance data](Performance-data#where-the-channels-are-configured) |
| Runners, tokens, package lists | `/alpha/v1/super-admin/...` | See [Running new test cases](Running-new-test-cases) |
| The storage quota of one tenant | `/alpha/v1/super-admin/tenants/{tenant_id}/storage` | See [Storage quota of a tenant](#storage-quota-of-a-tenant) |

`PUT /v6/{tenant_name}/settings` takes the same fields and, today, changes the same settings of
the whole server; only an administrator may call it.

## Storage quota of a tenant

Each tenant may use a limited disk space in the database, so that one tenant cannot fill the disk
and stop the server for the others. What counts: the test case files of the revisions, the files
of the tenant, the screenshots and artifacts of the runs (new test cases), and the screenshots of
the measures of Alyvix 4. The other rows of a run, the table `log` and the tenant folders on disk
do not count: the folders are written by the accounts of the agents, so the quota of the file
system is the tool for them.

The limit is `server.tenant_storage_quota_mb` (default 51200 MiB, `0` for no limit), or the quota
of the tenant when an administrator gave it one. With the new test cases turned on
(`alpha.enabled`), an administrator of the server reads and sets it:

```sh
curl -H "Authorization: Bearer $TOKEN" https://alyvix.example.com/alpha/v1/super-admin/tenants/3/storage
# {"quota_mb": null, "effective_quota_mb": 51200, "used_bytes": 1287345152}
curl -X PUT -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
     -d '{"quota_mb": 102400}' https://alyvix.example.com/alpha/v1/super-admin/tenants/3/storage
```

`quota_mb` is 0 (no limit) to 1073741824, or `null` to take the default of the server again.
`used_bytes` is counted again by the cleaner every 20 minutes; each write adds its own in between.

What happens near and at the limit:

- **Above 90 %** the cleaner removes the oldest runs of the tenant, new test cases and measures of
  Alyvix 4 alike, until it is at 90 %, and writes one line in the log for the tenant. Test cases,
  their revisions and the files of the tenant are never removed: when they alone are above 90 %,
  nothing is removed and the log says that the tenant needs a higher quota.
- **At the limit** the tenant stores nothing more that counts until there is room again: saving or
  creating a test case, storing a file and uploading a run answer 422 `storage_full` with the
  numbers; a scheduled run is stored as failed with the error `storage_full`; the measures of its
  Alyvix 4 agents are still stored, but without their screenshots, with one warning in the log for
  each pass of the cleaner. See [Troubleshooting](Troubleshooting).

With the new test cases turned off, only the measures of Alyvix 4 count and only
`server.tenant_storage_quota_mb` sets the limit.
