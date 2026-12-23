<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Backup and restore

## What to back up

| What | Where | Why | Notes |
| --- | --- | --- | --- |
| **Export of the secrets** | A file that you make with `--export-secrets` | The only way to bring the secrets to another machine | Encrypted with your passphrase. Keep the file and the passphrase apart |
| Database | PostgreSQL, database `alyvix_server` | Configuration, measures, runs, log | `pg_dump`, as for any database. It holds no secret, but it holds measures and screenshots |
| Configuration folder | `C:\ProgramData\Alyvix` or `/etc/alyvix`, volume `alyvix-config` | `config.json`, `mapping.json`, `runners.json`, token key, web certificates, `server_id` (Linux) | `runners.json` holds only the SHA-256 of the tokens of the runners |
| State folder | `C:\ProgramData\Alyvix` or `/var/lib/alyvix`, volume `alyvix-state` | The store, the license, the local key, the internal authority | On Linux it holds the raw master key: protect the backup like the secrets themselves |
| Server id (Windows) | Registry `HKLM\Software\Alyvix\server_id` | The license is bound to it | `reg export HKLM\Software\Alyvix alyvix.reg` |
| Test case folders | `<test_case_path>/tenants` | The `.alyvix` files of the Alyvix 3 test cases | |
| State of each runner | `state_dir`, volume of the runner | Its key and certificate, and its packages | Optional: a runner can enrol again with a new token and its new line in `runners.json` |
| PostgreSQL TLS files | `root.crt`, `server.crt`, `server.key` | The database connection | Or make new ones with `--db-tls-init` |

On Windows the master key is bound to the machine (DPAPI): a copy of the `secrets` folder works only
on the same Windows installation. That is on purpose. To move the secrets, use the export.

## Export the secrets

As an administrator or root. The command asks for a passphrase twice (at least 12 characters) and
never takes it from the command line.

```bash
alyvix-server --export-secrets /safe/place/alyvix-secrets.export
```

The file holds every secret, encrypted with a key derived from the passphrase (Argon2id, 64 MiB,
3 passes) and AES-256-GCM. Only administrators can read it. The internal authority is not in it.
Make a new export after you add or change agents, channels or keys.

In Compose run it in a one-time container with the server stopped, with a terminal and the file
mounted (see [Install with containers](Install-with-containers#one-time-commands)).

## Restore on the same machine

1. Stop the services.
2. Restore the database, and the folders that were lost.
3. Start the services.

## Restore on a new machine

```mermaid
flowchart TD
    lost["Server machine lost or replaced"]
    install["Install the server: the install page of your shape, up to the files and config.json"]
    db["Restore the database"]
    export{"Export file and passphrase?"}
    import["--import-secrets FILE, with the orchestrator stopped"]
    again["Enter again in the API: agent passwords, test case keys, channel credentials, tenant secrets"]
    license{"Same full name, server_id and local key?"}
    keep["The license stays valid"]
    newlic["Ask for a new license"]
    runners["Runners: give them the new ca.crt and a new token,<br/>and its line in runners.json"]
    lost -->|"step 1"| install -->|"step 2"| db -->|"step 3"| export
    export -->|"yes"| import -->|"step 4"| license
    export -->|"no"| again -->|"step 4"| license
    license -->|"yes"| keep -->|"step 5"| runners
    license -->|"no"| newlic -->|"step 5"| runners
```

_With the export file the secrets come back in one command. Without it they must be entered again.
The internal authority is always new, so every runner enrols again._

```bash
alyvix-server --import-secrets /safe/place/alyvix-secrets.export
```

- `--import-secrets` refuses to run while the orchestrator runs. It stores every value with the
  master key of the new machine.
- Put the database password in `config.json` again (or keep `password_file`).
- Restore `server_id` (the file on Linux, the registry value on Windows), and `certs/local/` and
  `license/` of the state folder, before the first start, to keep the license on a machine with
  the same full name (or import the license file again with `--import-license`).
- Put `runners.json` back in the configuration folder (or write it again), before the first
  start: a runner that it does not declare is revoked at that start.
- The new machine makes a new internal authority. For each runner: copy the new
  `certs/internal/ca.crt` to it, empty its token file and run
  `alyvix-server --new-runner-token <token file>` there, put the line that it prints into the
  entry of the runner in `runners.json` of the server, delete its `identity.json` in `state_dir`,
  and restart it (see [Add a runner](Add-a-runner#change-renew-remove)). With Compose,
  `start.sh` makes the token and the entry again once the token file is empty; with Kubernetes,
  delete the token Secret of the runner and upgrade the release. In both cases `identity.json`
  in the volume of the runner must go too.
- The agents register again by themselves when their desktop opens.

## A new master key

To replace the master key (for example after a person with access left):

```bash
# orchestrator stopped
alyvix-server --new-master-key
```

It encrypts every secret, and `encrypted_password` of `config.json`, under a new key. It writes the
new key as `master.key.next` first, so an interrupted run can be repeated. Make a new export
afterwards.
