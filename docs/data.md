# Data, logs, and cleanup

PostgreSQL. The database (`server.database.name`, default `alyvix_server`) is created at startup when it does not exist, then the migrations in `migration/` bring it to the current schema. Pool: `pool_size` (default 10). Connection and quoting: `src/db/mod.rs`.

## Two kinds of tables

**Static tables.** One SeaORM entity per table, in `src/entities/`. The schema comes from `migration/src/m0001_baseline.rs` and the migrations after it (`m0002_agents`, `m0003_drop_secret_columns`). Adding a column means touching the entity and adding a new migration: the baseline is not rewritten by hand on databases that already started.

**Measure tables.** One `performances_<testcase_id>` per test case, created on the first ingest. They have no entity: DDL, insert, and select are in `src/db/performances.rs`, with bound parameters (no SQL built by concatenating values). The cleaner and the database import (`--migrate-legacy`) recognize them by the prefix `performances_` followed only by digits.

```mermaid
erDiagram
    tenants ||--o{ agents : tenant_id
    tenants ||--o{ testcases : tenant_id
    tenants ||--o{ tags : tenant_id
    tenants ||--o{ timeperiods : tenant_id
    tenants ||--o{ nats_influx : tenant_id
    tenants ||--o{ open_telemetry : tenant_id
    testcases }o--o{ tags : tags_testcases
    agents }o--o{ testcases : agent_testcases
    testcases }o--o| timeperiods : timeperiod_id
    settings {
        int id "always 1"
    }
```

The schema says "agent" where the public API still says "session": `m0002_agents` renamed `sessions` to `agents` and `session_testcases` to `agent_testcases`.

`agent_testcases` does not mean "the test case belongs to the agent". A row means **enabled**: the agent runs it. The full list of a tenant's test cases is still returned by the session API, with `enabled` true or false.

### Columns the code treats specially

| Table | Column | Who writes it | Notes |
| --- | --- | --- | --- |
| `agents` | `port`, `agent_certificate_sha256` | Handshake on the orchestrator (port owned by the agent's account) | `NULL` = not registered, no monitor |
| `agents` | `status`, `status_details` | Only the monitor (and reconcile, for agents with no port) | `disconnected`, `connected`, `running` |
| `agents` | `control` | API | `play`, `stop`, `break`, `manual` |
| `agents` | `testcase_waiting_period`, `agent_waiting_period` | API | **Minutes.** The worker converts them to seconds |
| `testcases` | `order_id` | Column default | Execution order in the worker |
| `testcases` | `timeperiod_id` | API | `NULL` or `0` = always runnable |
| `timeperiods` | `hash` | Create/update in `services/catalog.rs` | SHA-1 of the compact, key-sorted JSON (`pyjson`) |
| `settings` | retention, `all_annotation_images`, `disable_api_below_v3` | Admin API | One row, id 1; the test case key is in the secrets store |
| `log` | all of them | Tracing pipeline, plus `POST .../log` | This is not the HTTP access log |
| `nats_influx`, `open_telemetry` | address, subject, endpoint | Admin API | One row = one channel of the tenant; the authorization header, the tenant secret and the certificates are in the secrets store |

`disable_api_below_v3` was the "strict multi-tenant mode" flag. The settings API still stores and returns it, but the worker no longer reads it: it always requires the agent, the test case, and the timeperiod to share the same tenant, and it takes the files from the tenant folder `<test_case_path>/tenants/<folder name>` (`tenants/generic` for the agents without a tenant).

The columns of `performances_*` are the `COLUMNS` list in `src/db/performances.rs` (timestamp, test case outcome, transaction fields, screenshots as text, `tenant_id`). Screenshots are three columns and can be omitted from read SELECTs.

## Why catalog, and why sessions and performances live elsewhere

`src/services/catalog.rs` keeps **test cases, tags, timeperiods, and tenants** together because they are the same kind of work: tenant-scoped CRUD, a short transaction, no background task, no external client in the middle. They share `Changes` / `Patch` (`src/repositories/mod.rs`) and the "id + tenant" filter. Tenants live there even though the routes are under super-admin, because create and delete must also create and remove the test case folder: that is catalog logic, not license administration.

A flow gets its own file when it is not a CRUD:

| File | Why it is not in catalog |
| --- | --- |
| `src/services/agents.rs` | Agents of the API (sessions): create and update with the password forwarded to the orchestrator, `control` that calls the agent, screenshot, super-admin list with the masked password. The repository `repositories/agents.rs` is shared with the supervisor. |
| `src/services/measures.rs` | Ingest with a second timeperiod check, then queries by runcode, time range, or last runs. The tables are not entities. |
| `src/db/performances.rs` | Dynamic SQL of the `performances_<id>` tables. Used by measures, the cleaner, and `legacy.rs`. |
| `src/services/publication.rs` | After the commit, fan-out to NATS and OTEL. It must not fail the agent request. |
| `src/services/cleaner.rs` | A retention job, not a route (except the extra vacuum when retention changes). |
| `src/services/admin.rs` | Global settings, channels, logs read by the API. Channels must invalidate live connections. |
| `src/api/catalog.rs` | Tags, timeperiods, and tenant settings only. Test cases have `src/api/testcases.rs` because the measure and run routes are many and the file would double in size. Test case logic is still in `services/catalog.rs`. |

The same split is in the repositories: `agents`, `testcases`, `tags`, `timeperiods`, `tenants`, `channels` (NATS and OTEL). There is no measures repository: it is `db/performances.rs`.

HTTP schemas follow the route files, not the services: `src/schemas/catalog.rs` (test cases, tags, timeperiods), `sessions.rs`, `admin.rs` (settings, license, channels, log).

## lax.rs

`src/schemas/lax.rs` exists because the clients (UI and agents) do not always send strict JSON. An integer may arrive as a number, as a string (`"12"`), or as a float with no fractional part. A bool accepts `"true"`, `"1"`, `"yes"`, and variants. Without this module those requests would get a 422.

The other type in the file is `Patch<T>`: in a PUT, a field may be absent (do not touch the column), `null` (clear it), or set. `Changes::patch` in `src/repositories/mod.rs` turns that three-state into a partial `UPDATE`. The `lax::patch_*` deserializers live here; the endpoints use them on update bodies (`SessionUpdate`, `TestcaseUpdate`, settings, …).

Errors from these deserializers carry a type (`int_parsing`, `int_type`, …) separated from the message. `src/api/extract.rs` puts it back into the 422 `detail`. Do not move the conversions into the handlers: the error shape is part of the contract.

## Database import (legacy.rs)

`src/db/legacy.rs` is the `--migrate-legacy` command. The service never uses it.

It imports an existing Alyvix database, `alyvix_service`. This module **only reads** it and copies into the service database, in one transaction:

- the static tables listed in `TABLES`, with the original ids (sequences are realigned afterwards); the `sessions` table becomes `agents`, and the secrets of the old columns go into the secrets store, never into the new database;
- the `testcases.flow_<session_id>` columns of the source database, which become `agent_testcases` rows (a test case enabled on that agent). Columns whose session id no longer exists are reported as ignored;
- every `performances_<id>` table, including its indexes.

It rejects a source database older than 2.9.0. When the destination database already has rows, `--force` is required. `--dry-run` prints the report and writes nothing.

## pyjson.rs

`src/pyjson.rs` produces the same strings as Python's `json.dumps` / `str()` (sorted keys, spaces, `ensure_ascii`). The timeperiod hash and the text fields sent to NATS depend on it.

## Logs

`src/logging.rs`. `tracing` events of this crate become `log` rows, but the HTTP request does not wait for the INSERT.

- The tracing layer enqueues the row (queue of 10_000, non-blocking send).
- A task writes them in batches of 100.
- When the database is not attached yet, the queue is full, the channel is closed, or the INSERT fails, a dedicated thread (`log-fallback`) appends the row to `YYYYMMDD_AlyvixService.log` in the log folder of the process (`<log_dir>/orchestrator` or `<log_dir>/webserver`).
- Two targets are not persisted: `alyvix_server::access` (one line per request) and `alyvix_server::logging` (so a writer failure does not re-enter the queue).
- In the table the level is only `ERROR` (tracing warn and error) or `DEBUG` (everything else). The console prints the same events of this crate (dependencies: the same level, never below WARN); `server.access_log` adds the HTTP request lines on the console only. The filter that decides what enters the table is `server.log_level`: `error` (default), `debug`, `off`.
- HTTP lines reach the console when `server.access_log` is `true` (environment variable `ALYVIX_SERVER__ACCESS_LOG=true`), or when `server.log_level` is `debug`. The flag prints only those lines; `debug` prints them together with every other debug event. Default is `false`.

Useful fields when logging from code: `domain`, `username`, `class_name`. They land in the columns of the same name. The rest of the message is the event text plus the other fields.

`POST /v6/super-admin/log` (and the same route on `/v4` and `/v5`) inserts a row on behalf of the agent. It does not go through this pipeline.

On shutdown `detach_database` closes the channel and waits up to 10 seconds for the writer to finish the queue.

## Cleaner

`src/services/cleaner.rs`. It runs at startup and then every **20 minutes** (`CLEANER_INTERVAL` in `src/orchestrator/mod.rs`). A `Mutex` keeps two runs from overlapping: the periodic job and the vacuum started by a settings PUT do not run together.

With `alpha.enabled` on, each run starts with the retention of the new test cases (`src/alpha/retention.rs: pass`, see [Retention](alpha.md#retention)): it logs its own failures and never stops the steps below.

One run, in a transaction:

1. Deletes from `log` the rows whose `date` is older than `log_retention_period` hours.
2. For each `performances_<id>`: deletes successful runs (`test_case_exit = 'true'`) older than `successful_retention_period` hours, and failed runs older than `failed_retention_period` hours. The unit of deletion is the whole `test_case_execution_code`: when the newest still-expired row belongs to a run, that entire run is deleted, including newer rows of the same code.
3. After the commit, the storage quota of the tenants (`src/services/storage.rs: pass`, see [Storage quota of a tenant](alpha.md#storage-quota-of-a-tenant)): counts again what each tenant stores into `tenants.storage_used_bytes`, and removes the oldest runs of a tenant above 90 % of its quota, of the new test cases and of the measures. It logs its own failure and never stops the steps below.
4. On a blocking thread, deletes log files named `YYYYMMDD_AlyvixService.log` or `YYYYMMDDHHMMSS_AlyvixService.log` whose date is within the cutoff. The current day's file does not match a past date, so it stays.
5. Only when called with `vacuum = true` (a retention change): `VACUUM (FULL, ANALYZE)` outside the transaction.

Retention values are integer hours, on the `settings` row.
