<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Command line

```text
alyvix-server [MODE] [OPTIONS]
```

Choose at most one mode. Without a mode on Windows the program expects to be started by the Service
Control Manager, and the name of the service chooses the role. Without a mode on Linux it prints
"Choose a mode: --orchestrator, --webserver or --runner (see --help)." and ends.

Every command marked **admin** needs an elevated prompt (Windows) or root (Linux), and stops with
a clear message otherwise. Errors are printed as `error: <message>`, with exit code 1.

The options with two words that earlier versions had also take an underscore, as then:
`--client_rdp`, `--rdp_sessions`, `--license_request`, `--import_license`, `--migrate_legacy`,
`--dry_run`, `--scaling_factor` and `--keyboard_hook`.

## Roles

| Option | What it does |
| --- | --- |
| `--orchestrator` | Runs the orchestrator in this terminal; Ctrl+C stops it. Needs administrator or root. The Linux unit uses it |
| `--webserver` | Runs the web server in this terminal. From an elevated prompt or root, or as `alyvix-web` on Linux (the unit). The orchestrator must be running |
| `--runner` | Runs a runner in this terminal, with `runner.json` of the configuration folder. Run it as the account of the runner, never as an administrator: on Linux it refuses to start as root, because the code of every test case would run as root too |

## Configuration

| Option | Who | What it does |
| --- | --- | --- |
| `--configure KEY=VALUE …` | admin | Sets values of `config.json`. The keys are the ones of [Configuration](Configuration#setting-the-values-with-a-command); `KEY=` with nothing after it takes the member away, so that the server uses its default, and a key that is not given stays as it is. A wrong key or value is refused, naming the key, and nothing is written. Prints one line per changed key (never the password) and how to start the services again |
| `--configure -` | admin | The same, with the `KEY=VALUE` pairs read from the standard input, one per line (empty lines are skipped), so that the password is not on the command line. The Windows installer passes its answers this way |
| `--setup` | admin | Asks the same keys one by one in the console, each with an answer in brackets that Enter takes; the password is typed without showing it. Shows the changes and asks to confirm before writing. Refused when the input is not a console: use `--configure` there |

## Services

| Option | Who | What it does |
| --- | --- | --- |
| `--install-service` | admin (Windows) | Windows: installs or updates `AlyvixOrchestrator` and `AlyvixWebServer` (automatic start, restart after a crash), removes the services of earlier versions (`AlyvixServer`, `Alyvix Server`, and `Alyvix Service` with its task `alyvix_check_service`; each is stopped first, its program folder is kept), applies the permissions. Linux: prints `systemctl enable --now alyvix-orchestrator alyvix-web-server` |
| `--uninstall-service` | admin (Windows) | Windows: removes the two services and the logon tasks of the agents (`alyvix_client_*`); the configuration and the data stay. Linux: prints the `systemctl disable` command |
| `--install-runner-service` | admin (Windows) | Windows: checks `runner.json`, protects the folders of the runner, installs `AlyvixRunner` (not started). See [Add a runner](Add-a-runner#step-4a-the-runner-as-a-windows-service). Linux: prints the `systemctl` command |
| `--uninstall-runner-service` | admin (Windows) | Windows: stops and removes `AlyvixRunner`, keeps its folders |
| `--new-runner-token FILE` | anyone who can write `FILE`; on Linux run it as the runner account | Writes a new enrolment token (32 random bytes in hexadecimal) into `FILE`, a new file or an empty one; on Linux the file gets mode `0600`, on Windows the permissions of its folder. Refuses a file that is not empty, since it may hold the token of a runner. Prints the line `"token_sha256": "..."` for the entry of the runner in `runners.json` on the server, never the token. See [Add a runner](Add-a-runner#step-2-declare-the-runner-in-runnersjson) |
| `--fix-permissions` | admin | Applies the permissions of every file and folder now (see [Security](Security#files-and-permissions)). The tenant folders follow at the next start of the orchestrator |

## License

| Option | Who | What it does |
| --- | --- | --- |
| `--license-request` | admin | Prints the license request of this machine |
| `--import-license FILE` | admin | Checks the license file and installs it; prints its status; fails when it is not valid here |

## Database

| Option | Who | What it does |
| --- | --- | --- |
| `--db-tls-init DIR` | Windows: admin. Linux: anyone who can write `DIR` | Writes `root.crt`, `server.crt`, `server.key` into `DIR` for a PostgreSQL on this machine, and prints the settings to change. The key is readable only by who made it (Linux, mode `0600`) or by the administrators (Windows). On Windows a folder that it creates gets the permissions of the data folder, so that no other user can add to it |
| `--migrate-legacy` | admin | Copies the old database `alyvix_service` into the database of the server (see [Database](Database#the-move-from-the-old-database)) |
| `--migrate-legacy --dry-run` | admin | Only counts what would be copied |
| `--migrate-legacy --force` | admin | Empties a database of the server that already has data, then copies |

## Secrets

| Option | Who | What it does |
| --- | --- | --- |
| `--new-master-key` | admin | Encrypts every secret again under a new master key. The orchestrator must be stopped |
| `--export-secrets FILE` | admin | Writes every secret into `FILE`, encrypted with a passphrase that it asks for |
| `--import-secrets FILE` | admin | Reads an export into the store of this machine. The orchestrator must be stopped |

## Diagnostics

| Option | What it does |
| --- | --- |
| `--rdp-sessions` | Prints the desktop sessions of this machine, as the orchestrator sees them |
| `--client-rdp` | Opens one RDP connection and keeps it until Ctrl+C. Options below |

They need no elevated prompt and change nothing. On Windows `--client-rdp` without `--show` to
this machine (`127.0.0.2`, the default host) connects only when a service of Windows listens on port 3389, and only an
administrator can see that: run it from an elevated prompt there.

Options of `--client-rdp`:

| Option | Default | Meaning |
| --- | --- | --- |
| `--username NAME` | | The account |
| `--domain NAME` | empty | The domain; empty for a local account |
| `--password TEXT` | | Read from the standard input when missing, so that it does not show in the list of processes. Prefer that |
| `--host HOST[:PORT]` | `127.0.0.2` | The RDP server |
| `--width`, `--height` | `1280`, `800` | Size of the desktop |
| `--scaling-factor` | `100` | Scale in percent, 100 to 500 |
| `--show` | | Shows the session in a window, with keyboard and mouse |
| `--keyboard-hook 0\|1` | `1` | With `--show`: system keys (Alt+Tab, Windows key) go to the session (`1`) or to the local desktop (`0`) |
| `--duration SECONDS` | | Closes the connection after this time |

## Overrides

| Option | Meaning |
| --- | --- |
| `--port PORT` | The HTTPS port of the web server, instead of `server.port` |
| `--database NAME` | The database, instead of `server.database.name` |

`--help` prints the options; `--version` prints the version.
