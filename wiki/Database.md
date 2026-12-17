<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Database

The server keeps its data in PostgreSQL: the configuration, the measures of the Alyvix 4 test
cases, the runs of the new test cases and the log. It never keeps a secret there: passwords, keys
and certificates of channels are in the secrets store of the orchestrator (see [Security](Security)).

## The role

Create one login role for the server. It must **not** be a superuser.

```sql
CREATE ROLE alyvix LOGIN CREATEDB;
\password alyvix
```

- `CREATEDB` is needed only when the database does not exist yet: the orchestrator creates it at
  its first start. If you create the database yourself
  (`CREATE DATABASE alyvix_server OWNER alyvix;`), you can leave `CREATEDB` out.
- At every start the orchestrator first connects to the database `postgres` to see whether its
  database exists, so the role must always be able to connect to `postgres` (the `hostssl postgres`
  lines of the access file).
- The role owns its database and creates the tables in it.
- The password goes into `config.json` or into a password file (see
  [Configuration](Configuration#the-database-password)).

## TLS is required

Both the orchestrator and the web server always connect with TLS and the full check of libpq
(`verify-full`): the certificate of PostgreSQL must be signed by the authority in
`server.database.ssl_root_cert`, and must name `server.database.host`. Without
`ssl_root_cert`, the server does not start.

```mermaid
flowchart LR
    init["alyvix-server --db-tls-init DIR"]
    root["root.crt<br/>(the authority)"]
    cert["server.crt and server.key"]
    pg["PostgreSQL<br/>ssl = on, hostssl only"]
    orch["Orchestrator"]
    web["Web server"]
    init -->|"writes"| root
    init -->|"writes"| cert
    cert -->|"copied into the data folder"| pg
    root -->|"server.database.ssl_root_cert"| orch
    root -->|"server.database.ssl_root_cert"| web
    orch -->|"TLS, verify-full, scram-sha-256"| pg
    web -->|"TLS, verify-full, scram-sha-256"| pg
```

_Where the certificates of `--db-tls-init` go. Both services read the same `root.crt`, so it must
be readable by the web server account too._

**With `--db-tls-init`** (PostgreSQL on the server machine): the command makes a new authority
(`root.crt`) and a certificate with its key (`server.crt`, `server.key`, EC P-256, valid 10 years)
for `localhost`, `127.0.0.1` and the name of the machine. The key of the authority is not kept, so
nobody can make another certificate with it. The command prints the lines for `postgresql.conf`
and `pg_hba.conf`; the install pages show them:
[Install on Windows](Install-on-Windows#1-postgresql-with-tls),
[Install on Linux](Install-on-Linux#2-postgresql-with-tls).

**With your own certificates** (for example PostgreSQL on another machine): set `ssl_root_cert` to
the certificate of the authority that signed the certificate of PostgreSQL, and `host` to a name
that the certificate holds.

The access file should accept the role only over TLS (`hostssl ... scram-sha-256`) and refuse every
connection without TLS (`hostnossl all all 0.0.0.0/0 reject` and `::/0`).

## What the server creates

Only the orchestrator changes the database. The web server waits until no migration is pending.

| Schema | Migrations | When |
| --- | --- | --- |
| `public` | `m0001_baseline`, `m0002_agents`, `m0003_drop_secret_columns` | Always. Between `m0002` and `m0003` the orchestrator moves the secrets of the old columns into the secrets store |
| `alpha` | `m0001_schema` to `m0010_videos_and_loop_keys` | Only while `alpha.enabled` is `true` |

The connections use the search path `"$user",public,alpha`.

Main tables of `public`: `tenants`, `agents` (the agent accounts), `testcases`, `agent_testcases`
(which test case runs on which agent), `tags`, `tags_testcases`, `timeperiods`, `settings`, `log`, the channel tables
`nats_influx` and `open_telemetry`, and one table of measures for each Alyvix 4 test case.

The schema `alpha` holds the test cases and their revisions, the schedules, the runners, the
personal access tokens, the parameters, files and package lists of the tenants, and the runs. The
seven tables of the runs are partitioned by month; the cleaner drops a whole month when it has
expired.

## Size and retention

The cleaner of the orchestrator deletes old data at its start, every 20 minutes and after a
change of a retention period:

- measures and runs older than `successful_retention_period` or `failed_retention_period`
  (hours);
- rows of the log, and the log files of the folder of logs, older than `log_retention_period`
  (hours);
- the pictures of the new runs that no run uses any more.

The periods are set with `PUT /v6/super-admin/settings` (see [Configuration](Configuration)). After
a change of a period the cleaner also runs `VACUUM (FULL, ANALYZE)` on the database, which locks
the tables while it runs.

## The move from the old database

An installation of the old Python server, or of the C# service, has its data in the database
**`alyvix_service`**. `--migrate-legacy` copies it once into the database of this server.

Conditions:

- The old database is on the same PostgreSQL, reached with the same role, host and TLS settings as
  `server.database`. The access file must let the role connect to `alyvix_service` over TLS
  (the line that `--db-tls-init` prints for it). Remove that line after the copy.
- The version in its `settings` table is **2.9.0 or later**. An older one is refused: start the
  old service once so that it upgrades its database, then try again.
- The new database is empty. With data in it, the command stops; `--force` empties it and copies
  again.

Steps, as an administrator or root, with the services of the new server stopped:

```bash
alyvix-server --migrate-legacy --dry-run   # counts what would be copied, writes nothing
alyvix-server --migrate-legacy             # copies
```

What it does:

- reads the old database only; it creates the new database and its tables when they are missing,
  then writes the data in **one transaction**: everything or nothing;
- keeps the ids, and continues the sequences after them;
- turns the old `sessions` into `agents`, and the columns `flow_<id>` of `testcases` into rows of
  `agent_testcases`;
- copies every table of measures, and makes its indexes as this version defines them;
- moves the secrets of the old columns (agent passwords, keys, channel credentials) into the
  secrets store, never into the new database.

The test case folders of the old version are moved later by the orchestrator: see
[Upgrade](Upgrade).
