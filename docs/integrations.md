# Measures, NATS, OpenTelemetry, license, and blocking code

Back to the [file map](../README.md). The scheduler that decides *when* a test case starts is in [scheduler](scheduler.md).

In the paths below, `<state>` is the folder where the server writes its own files (license, local key pair, internal CA, secrets store) and `<config>` is the folder with the files provided by the administrator. On Windows both are `%ProgramData%\Alyvix`; on Linux `<state>` is `/var/lib/alyvix` and `<config>` is `/etc/alyvix`. `ALYVIX_STATE_DIR` and `ALYVIX_CONFIG_DIR` override them (see [Configuration and paths](#configuration-and-paths)).

## From a run to publication

The agent runs the test case and, at the end, calls `POST /agent/v1/performances/{testcase_id}` on the orchestrator's internal endpoint (the orchestrator checks that the test case belongs to the agent's tenant and is enabled on it, and writes the agent's identity into every row). The body is `PerformancesPayload` (`src/schemas/admin.rs`): the `performances` array and `test_case_start_ns`.

`src/services/measures.rs` (`ingest`):

1. When the test case has a timeperiod, it evaluates it again with the same function as the worker (`evaluate_now`). Outside the window → the request returns success but **does not write** and does not publish (`stored = false`). An invalid timeperiod → 500 and no insert.
2. Creates `performances_<id>` when it is missing (`db/performances.rs`, `ensure_table`) and inserts the rows. Values arrive as free-form JSON: `coerce_row` fits them to the column types.
3. Commit, then `MeasuresPublisher::schedule`.

Publication is a separate task (`src/services/publication.rs`), scheduled by the orchestrator only when the rows were stored. It does not lengthen and does not fail the response to the agent. The tenant is the one of the agent that the orchestrator identified, never a value of the measures; it sends the same measures to every NATS channel and every OTEL channel of that tenant, in parallel. Errors are only logged.

On shutdown `drain` waits for tasks that are still open, at most 15 seconds.

```mermaid
flowchart LR
    Agent -->|"POST /agent/v1/performances"| Ingest["measures::ingest"]
    Ingest -->|"timeperiod of the test case"| TP{timeperiod}
    TP -->|outside| Drop[discard]
    TP -->|inside or absent| Tbl["performances_id"]
    Tbl -->|"stored: schedule"| Pub[MeasuresPublisher]
    Pub -->|"line protocol v1"| NATS
    Pub -->|"OTLP traces"| OTEL
```

Reads (measures by date, by runcode, last runs, the runs page) are the other functions of `measures.rs`, called by the routes in `src/api/testcases.rs`. They do not publish anything.

## NATS

`src/integrations/nats.rs`. Table `nats_influx`, CRUD in `src/api/admin.rs` + `src/services/admin.rs`.

Each channel has an address `host:port` (`nats_ip_port`), a subject, and `nats_influxdb_version`. Today only version **1** is published (`LINE_PROTOCOL_V1`): one Influx line per transaction. Measurement = the test case alias, or the name. Tags: domain, username, host, transaction, optional group, state. Fields: thresholds, performance, accuracy, cumulative, error level, run code, records. The timestamp is `timestamp_epoch` in nanoseconds; when it is `-1` (test not executed) the current time is used. Values are written as text by `pyjson` (`src/pyjson.rs`). A name is escaped as the line protocol asks, so it cannot add a tag, a field or a line: a comma and a space in the measurement, an equals sign too in a tag value, and a line end becomes a space.

Connection: one per channel, reused while the address matches and the state is `Connected`. TLS is required. The CA, the client certificate and the key of a channel come from the secrets store (`nats/<id>/ca`, `nats/<id>/certificate`, `nats/<id>/key`) and stay in memory. The files of older versions, `<state>/certs/nats/channel_<id>/` (`ca_channel_<id>.pem`, `private_channel_<id>.key`, `public_channel_<id>.pem`), are moved into the store at the orchestrator's start (`src/orchestrator/upgrade.rs`) and then removed.

Connect and flush timeout: 10 seconds, one reconnect; the lines of version 2 of a run wait at most 20 seconds for a channel (`PUBLISH_TIMEOUT`). When publish or flush fails, the connection is closed and the error is logged; the next attempt opens it again. Update or delete of the channel calls `invalidate`, so the next publication does not reuse the old client.

`build_line_protocol_v1` is a pure function: change the format there, without touching the client.

The runs of the new test cases are published with version 2 of the line protocol (`publish_v2`), on the subject of the channel followed by `.v2`, whatever version the channel has: see "Publication of a stored run" in [alpha.md](alpha.md).

## OpenTelemetry

`src/integrations/otel.rs`. Table `open_telemetry`.

Each channel has its own `SdkTracerProvider` (the process-global one is never touched), with a batch exporter. Measures become a parent span (the test case, from `test_case_start_ns` for `test_case_duration_ms`) and a child span per executed transaction (`transaction_performance_ms` not null). A test case exit of `false` and a transaction exit of `fail` mark the span as an error.

OTLP export is HTTP binary to `<endpoint>/v1/traces`, with the channel's `Authorization` header. The CA, the header and the tenant secret come from the secrets store (`otel/<id>/...`); the CA file of older versions, `<state>/certs/otel/channel_<id>/ca_channel_<id>.crt`, is moved into the store like the NATS files. Span resources: `service.name`, server version, hostname, `deployment.environment`, `tenant_secret`.

The batch processor exports on its own thread and uses reqwest's **blocking** HTTP client: that is why the file comment says so, and why provider create and shutdown go through `spawn_blocking`. A failed export (timeout, refused connection, HTTP error) is logged by `LoggingExporter`, because the processor would otherwise drop the spans silently.

As with NATS, update and delete of the channel call `invalidate` and shut the provider down.

The runs of the new test cases also send a gauge, `alyvix.measure.duration`, to `<endpoint>/v1/metrics` of the same collector, in an OTLP request that the server makes itself so that each point has the time of its measure (`send_metric`, with a 10 second request timeout): see "Publication of a stored run" in [alpha.md](alpha.md).

## Timeperiods

`src/integrations/timeperiods.rs`. The evaluation runs in-process with the [`timeperiod`](https://bitbucket.org/siwuerthphoenix/timeperiod) crate (Würth Phoenix, Icinga Director timeperiod format). How the crate is referenced at build time is explained in the [README](../README.md#building).

`ranges` is the JSON object stored in `timeperiods.ranges`: keys are weekdays (`monday` … `sunday`) or calendar dates (`YYYY-MM-DD`), values are comma-separated `hh:mm-hh:mm` intervals (`24:00` allowed as end). A calendar date wins over its weekday.

`evaluate_now` returns `Inside` or `Outside`, or a `TimeperiodError`:

| Error | When |
| --- | --- |
| `InvalidRanges` | `ranges` is not a JSON object of strings |
| `Evaluation` | the library rejects the timeperiod: unknown key, malformed interval, interval that ends before it starts, overlapping intervals |
| `DateOutOfRange` | the current date cannot be represented (practically never) |

How "now" is evaluated: the library only computes the intervals of the current local day, in milliseconds. The ranges are wall-clock times, so the local day and the local time are mapped to the same instants in UTC and evaluated in UTC. This way `08:00-18:00` always means 8 to 18 on the server clock, on daylight saving days too. An interval includes its start and excludes its end (`18:00` is already outside `08:00-18:00`), and `00:00-24:00` covers the whole day up to the last millisecond.

Do not pass the real time zone (for example `Europe/Rome`) to `parse_time_period`. The library computes `24:00` as "start of the day + 24 hours, then set the time to 00:00". On the 25-hour day at the end of daylight saving time, that lands on the same day at 00:00, so `00:00-24:00` covers 0 hours. In UTC every day has 24 hours, so the bug cannot happen. The test `end_of_day_ranges_up_to_the_last_millisecond` checks every day of a year.

The library logs with the `log` crate at `info`/`debug` level. The server uses `tracing` without the `log` bridge, so these records are dropped and do not fill the `log` table.

The same check is used by the worker (before `run_api`) and by `ingest` (before writing measures). They are two different moments: a test that started inside the window can be discarded when the measures arrive after the window has closed.

The hash in `timeperiods.hash` is not computed by the library. `timeperiod_hash` computes it (SHA-1 of the compact key-sorted JSON) on create and update.

## License

`src/license/mod.rs` keeps an immutable snapshot (`arc_swap`): tasks read `state()` without locks. The file on disk is `<state>/license/license.txt`.

At startup, when the local key pair is missing, it is created in `<state>/certs/local/` (`private.key`, `public.pem`). The Alyvix public keys are in `<config>/certs/alyvix/`: `public.pem` encrypts the request, `signature/public.pem` verifies the license signature.

`GET /v6/super-admin/license` builds the request. It is a JSON object (then base64) with the instance message encrypted with AES-256-CBC, the AES key encrypted with the Alyvix public key (RSA-OAEP SHA-256), the local public key, the date, and the IV. The instance code is PBKDF2-HMAC-SHA256 of the FQDN, salt = server id (registry `HKLM\Software\Alyvix\server_id` on Windows, file `<config>/server_id` on Linux). Details are in `src/license/crypto.rs`; the format is license **v2**, shared with the license server.

`POST` of the license decrypts it with the local private key, checks the signature, writes the file, and replaces the snapshot. Fields that matter to the rest of the server: `sessions_number`, `expiration_date`, `instance_code`. The state is valid only when the license instance code is this machine's and the date has not passed. Within one month of expiration the tag is `EXPIRING` but the license still counts. Otherwise it is `ACTIVE`. Expired → `EXPIRED` and zero worker sessions. Missing, unreadable, or issued to another machine → `DISABLED` and zero sessions.

Every **10 minutes** (`LICENSE_INTERVAL` in `src/orchestrator/mod.rs`) `reload` reads the file again and recomputes validity and tag, so a license written by `--import-license` while the orchestrator runs is taken. An upload recomputes them immediately. On the next reconcile (immediately when the route calls `wake`, otherwise within 2 seconds) the supervisor starts or stops workers from the new `licensed_sessions()`.

## Synchronous code inside Axum and Tokio

The runtime is multi-thread (`src/main.rs`). Routes and jobs are `async`. Anything that would block a runtime thread for more than a quick operation is moved off it.

| Blocking work | Where it is isolated |
| --- | --- |
| Path resolution, reading `config.json`, the JWT PEM, and `mapping.json` at startup | `spawn_blocking` in `src/webserver/mod.rs` and `src/orchestrator/mod.rs` |
| License crypto, reading and writing the PEMs and `license.txt` | `blocking` in `src/license/mod.rs` → `spawn_blocking` |
| `VACUUM FULL`, which takes a heavy lock | already async on the pool, but only when retention changes, not on the 20 minute pass |
| Deleting log files | `spawn_blocking` in the cleaner |
| Listing a tenant's `.alyvix` files | `spawn_blocking` in `src/services/files.rs` (`list_testcase_filenames`). Folder delete uses `tokio::fs`; folder create and permissions run in `spawn_blocking` in `src/jobs/folders.rs` |
| OTEL client (blocking HTTP, provider shutdown that flushes) | `spawn_blocking` in `src/integrations/otel.rs` |
| NATS certificates | read from the secrets store before connect, which itself is async (`async-nats`) |
| Log fallback to disk | its own `log-fallback` thread, not the Tokio pool: it must be able to write even while the runtime is shutting down |
| Timeperiod evaluation | Nothing to isolate: it computes only the current day, a few microseconds of CPU, and does no I/O. It is called directly from the worker and from `ingest` |
| HTTP to the agents | async `reqwest` in `src/integrations/agent.rs` |

Practical rule: a new `std::fs` call, a cipher, or a blocking HTTP client inside a route or inside the worker goes in `spawn_blocking` (or the async equivalent is used). The worker and the monitor run as Tokio tasks; a `std::fs` there also stalls other tasks on the same thread.

## Configuration and paths

`src/config.rs` reads `config.json` and then `ALYVIX_` variables, with `__` between levels (`ALYVIX_SERVER__DATABASE__NAME`, `ALYVIX_SERVER__PORT`, `ALYVIX_SERVER__LOG_LEVEL`).

`src/platform/paths.rs` separates what the administrator configures from what the process writes. On Windows the first three all sit under `%ProgramData%\Alyvix` (logs in `logs` under that folder). On Linux: `/etc/alyvix`, `/var/lib/alyvix`, `/var/log/alyvix`, home `/usr/lib/alyvix`. Each root can be overridden with `ALYVIX_CONFIG_DIR`, `ALYVIX_STATE_DIR`, `ALYVIX_LOG_DIR`, `ALYVIX_SERVICE_HOME`, and the config file with `ALYVIX_CONFIG_FILE`.

| What | Path relative to the roots |
| --- | --- |
| `config.json`, `mapping.json` | config |
| JWT, web certificate (`cert.crt`, `cert.key`), Alyvix public keys | `config/certs/...` |
| License, local key, internal CA, secrets store | state |
| Fallback log files | log (`orchestrator/` and `webserver/` under it) |
| Web certificate signed by a CA (`cert.crt`, `cert.key`) | `config/certs/webserver/from_ca` |
| Fallback self-signed web certificate | `config/certs/webserver/self_signed`, used only when the one in `from_ca` is missing |
