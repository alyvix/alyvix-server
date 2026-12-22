# The new test cases (`alpha`)

Back to the [README](../README.md).

The new test cases are graphs that run headless: they need no desktop and no agent. Their code is
in `src/alpha`, next to the code of Alyvix 4, which is not changed.

## The switch

Everything of the new test cases is behind one key of `config.json`:

```json
{
  "alpha": {
    "enabled": true,
    "runtime_home": "C:\\AlyvixRuntime\\Scripts"
  }
}
```

| Key | Default | Meaning |
| --- | --- | --- |
| `alpha.enabled` | `false` | Turns the new test cases on. While it is `false` the server works exactly as before: no route under `/alpha/v1`, no route of the internal endpoint, no detection at start, no schema `alpha` in the database. |
| `alpha.runtime_home` | empty | Folder of the Python executable of the runtime of the new test cases. It is an environment of its own, apart from `system.python_home` of Alyvix 4. Empty: no test case runs on this machine. |
| `alpha.runner.listen` | empty | Address and port where the orchestrator listens for runners, for example `0.0.0.0:7444`. Empty: no runner can connect. See [Runners](#runners). |

As every key, they can be set with a variable: `ALYVIX_ALPHA__ENABLED=true`,
`ALYVIX_ALPHA__RUNTIME_HOME=/opt/alyvix-runtime/bin`.

## Where the code is

`src/alpha` mirrors the folders of the crate, so the reading rule of the README holds there too.

| Folder or file | Holds |
| --- | --- |
| `src/repositories/storage.rs`, `src/services/storage.rs` | The storage quota of a tenant: the check before a write (`room`), the bytes that a write adds (`add`), the count again from the tables (`count`), and the pass of the cleaner that trims a tenant near its quota (`pass`). See [Storage quota of a tenant](#storage-quota-of-a-tenant) |
| `src/alpha/api/` | The routes of `/alpha/v1` (`server.rs`, `runners.rs`, `packages.rs`, `storage.rs`, `testcases.rs`, `schedules.rs`, `parameters.rs` with the secrets, `files.rs`, `runs.rs` with the upload of a report, `measures.rs`, `tokens.rs`), their errors (`error.rs`) and their OpenAPI document (`AlphaApi`) |
| `src/alpha/packages.rs` | `requirements.txt` read with the rule of the runtime (`pinned`), and checked against the allow list of a tenant (`check`, `Refused`) |
| `src/alpha/tenant_secrets.rs` | The secrets of a tenant in the secrets store of the orchestrator: names, values for a run, set and delete |
| `src/alpha/schemas.rs` | The JSON bodies of those routes |
| `src/alpha/capabilities.rs` | What the machine can do: `Host`, `Capabilities`, `Detected` |
| `src/alpha/db.rs` | Making and upgrading the schema `alpha` (`migrate`, `schema_is_current`) |
| `src/alpha/entities/` | SeaORM entities of the static tables, and the enum types (`enums.rs`) |
| `src/alpha/repositories/` | The partitioned tables of the runs (`partitions.rs`: `ensure_month`, `months`, `drop_month`) |
| `src/alpha/retention.rs` | What the cleaner deletes of the new test cases (`pass`): expired months and runs, pictures that no run shows, leases that ended. See [Retention](#retention) |
| `migration/src/alpha/` | The migrations of the schema `alpha`, a list apart from the ones of the public schema |
| `src/alpha/session/` | The session protocol spoken with the process of a run: `framing.rs`, `client.rs` (`Session`), `messages.rs` |
| `src/alpha/runs/` | Executing a run: `run.rs` (`Request`, `Failure`, `converse`), `process/` (`Process`: a job object on Windows, a process group on Linux), `local.rs` (`execute`), `pool.rs` (`RunnerPool`), `wire.rs`, `endpoint.rs` (`Endpoint`), `declared.rs` (`Declarations`: `runners.json`) and `remote.rs` for runners |
| `src/alpha/scheduler.rs` | When a run starts: the schedules that are due, the queue, the seats of the license, "run now" (`Scheduler`, `parallel_runs`) |
| `src/alpha/ingest/` | Storing a run: `mod.rs` takes every run that leaves the scheduler (`run`), `report.rs` reads a report file or a test case file as untrusted input (`read`, `read_testcase`, `Report`, `Invalid`), `store.rs` writes its rows in one transaction (`store`, `store_failed`) |
| `src/alpha/publication.rs` | What a stored run sends to the channels of its tenant: `StoredRun`, the lines of version 2 of the line protocol (`line_protocol_v2`), the trace (`record_trace`), the points of the gauge (`duration_points`) and the export to an OpenTelemetry channel (`export`). `src/services/publication.rs: schedule_run` starts it after the commit |
| `src/alpha/runner.rs` | The role `runner` of the executable, with the installation of the Python packages of a run |
| `src/alpha/repositories/runners.rs` | The registry of the runners: the rows of the declared runners (`declare`, `new_token`, `restore`), enrolment, fingerprint of the certificate, renewal, changes, revocation (`revoke`, `retire`); the runners that a tenant may use (`of_tenant`) |
| `src/alpha/repositories/schedules.rs` | The schedules that are due and their next time; the revision and the archive of a run; the schedules of a tenant as the API reads and changes them |
| `src/alpha/repositories/runs.rs` | The rows of the partitioned tables of a run: written as JSON, read as typed rows for the API, and the measures of a test case (`trend`, `summary`); every read takes the tenant |
| `src/alpha/repositories/packages.rs`, `parameters.rs` | The allow list of the Python packages of a tenant, and its parameters that are not secret |
| `src/alpha/repositories/files.rs` | The files of the file parameters of a tenant, with their limits (`FILE_MAX_BYTES`, `COUNT_MAX`, `TOTAL_MAX_BYTES`): the list without the content, store, delete, and the content for a run (`for_run`) |
| `src/alpha/repositories/tokens.rs` | The personal access tokens: making one, the tokens of a user or of everybody, revocation, and what the token of a request allows (`verify`) |
| `src/alpha/repositories/testcases.rs` | The test cases of a tenant, their revisions, the head and the editing leases; every function takes the tenant (`owned` finds a deleted test case too) |

## Capabilities

One executable serves hosts with desktops, hosts without them and containers. When the orchestrator
starts with the switch on, it looks once at the machine and keeps the answer.

```mermaid
flowchart TB
    subgraph orch ["Alyvix Orchestrator (orchestrator::run)"]
        probe["Host::probe"]
        detected["Detected: runtime_version, capabilities"]
        report["standard error: Detected::report"]
        jobs["Desktop jobs: spawn_watcher, DesktopKeeper"]
        endpoint["endpoint.rs: GET /web/v1/alpha/capabilities"]
    end
    subgraph web ["Alyvix Web Server"]
        route["alpha/api/server.rs: GET /alpha/v1/server"]
        client["OrchestratorClient::alpha_capabilities"]
    end
    files["Files and environment of the machine"]
    caller["A caller with a token of any role"]
    files -- "container marks, xrdp, dist-info of the runtime" --> probe
    probe -- "Host::capabilities" --> detected
    detected -- "four lines, once at start" --> report
    probe -- "in_container: the jobs do not start" --> jobs
    detected -- "kept in Orchestrator.alpha" --> endpoint
    caller -- "HTTPS, bearer token" --> route
    route -- "asks" --> client
    client -- "loopback HTTPS, caller checked by the system" --> endpoint
    route -- "ServerInfo: version, runtime_version, capabilities, capacity, scheduler" --> caller
```

_The capabilities are found by the orchestrator, which has the rights to look, and are read by the
web server through the internal endpoint, as every other thing the web server cannot do itself._

| Capability | It is there when | Otherwise the reason says |
| --- | --- | --- |
| `desktop_sessions` | The process is not in a container, and the system keeps desktops: Windows, or Linux with `xrdp` in `/usr/sbin` or `/usr/local/sbin` | "A container keeps no desktops." or "xrdp is not installed." |

- **Nothing is started to find them.** The orchestrator is LocalSystem or root and never starts a
  program from a path that a configuration value chooses. The version of the runtime is read from
  the file `alyvix_alpha-<version>.dist-info/METADATA` of its `site-packages`
  (`src/integrations/core_version.rs`, the code that reads the version of Alyvix 4).
- **A container** is known by a file that the engine leaves (`/.dockerenv`, `/run/.containerenv`,
  `/run/systemd/container`) or by a variable (`KUBERNETES_SERVICE_HOST`, `container`). An image
  for an engine that leaves no mark sets `container` itself.
- **In a container the desktop jobs do not start**: the watcher of the desktops, the keeper and
  its logon tasks. Nothing else of Alyvix 4 changes, and on a host they start as before, whether
  `xrdp` was found or not.
- **The report** is written once at every start on standard error, whatever `server.log_level`
  is, so the journal of systemd and the log of a container have it:

  ```text
  Capabilities of this machine:
    desktop sessions: yes
    runtime: not installed
  ```

## `GET /alpha/v1/server`

Any role. It goes through the same middleware as `/v6`: a request without a valid token gets 401,
a valid token without a role gets 403 `forbidden`.

```json
{
  "version": "2.9.1",
  "runtime_version": "0.4.0",
  "capabilities": {
    "desktop_sessions": { "available": true }
  },
  "capacity": {
    "runners": [
      { "name": "rome-1", "tenant_id": 3, "location": "rome", "slots": 2, "free": 1, "busy": 1 },
      { "name": "office-1", "tenant_id": 5, "location": "default", "slots": 4, "free": 4, "busy": 0 }
    ]
  },
  "scheduler": { "seats": 3, "waiting": 2, "in_progress": 3, "longest_wait_seconds": 41 }
}
```

With the switch on, the route is in `/v6/openapi.json` and in the Swagger page too.

`capacity` is what the `RunnerPool` of the orchestrator holds at this moment
(`RunnerPool::capacity`, read through `GET /web/v1/alpha/capacity` of the internal endpoint). It
takes no slot.

- **The orchestrator runs no test case itself**, on a host too: every run goes to a runner of
  its tenant.
- **`runners`** are the runners with at least one open connection, by name. An administrator
  gets all of them; any other caller gets only the runners of the tenants of its token, so
  one tenant does not learn the machines of another. `free` counts the
  connections that wait for a run, `busy` the ones with a run. A runner may have fewer connections
  than `slots` while it starts or after a connection ended. `tenant_id` is the only tenant that
  the runner serves. Without `alpha.runner.listen` the list is empty.

`scheduler` is `Scheduler::status` of the orchestrator, read through
`GET /web/v1/alpha/scheduler` of the internal endpoint.

- **`seats`**: the headless runs that the license lets go at the same time, as counted at the last
  pass of the scheduler (see [The scheduler](#the-scheduler)). When it is lower than the slots of
  `capacity`, the license is the limit.
- **`waiting`** and **`longest_wait_seconds`**: the runs that wait for a seat or for a free slot,
  and how long the oldest of them has waited. **`in_progress`**: the runs that have a slot now.

## `GET /alpha/v1/sign-in`

How a client signs its user in. It is the one route of `/alpha/v1` that needs no token
(`is_public` in `src/api/middleware.rs`): a client asks it before the user has one. It says only
what the provider publishes anyway.

```json
{
  "identity_provider": {
    "issuer": "https://login.example.com/realms/alyvix",
    "client_id": "alyvix-studio"
  }
}
```

- **`identity_provider`** is `null` when `alpha.identity_provider` is not in `config.json`: the
  user then signs in with a [personal access token](#personal-access-tokens).
- **`issuer`** is the `issuer` of [A second issuer of signed tokens](#a-second-issuer-of-signed-tokens).
  The client reads the discovery document of the provider at
  `<issuer>/.well-known/openid-configuration`.
- **`client_id`** is the `audience` of that section: the client that the user signs in to at the
  provider, and the `aud` of the ID token that the client then sends to the server.

Studio signs in with the authorisation code flow and PKCE (S256), in the browser of the system,
with the redirect to `http://127.0.0.1:<port>/callback` on a port that the system chooses. The
client at the provider is a public client (no secret) that allows that redirect for any port, as
RFC 8252 asks for native applications. The test over HTTP checks the answer without a token.

## Errors of `/alpha/v1`

Every answer of `/alpha/v1` with a status of 400 or more has one body (`ErrorBody`,
`src/alpha/api/error.rs`):

```json
{
  "code": "name_taken",
  "message": "The tenant has another test case with this name.",
  "request_id": "3f0c9a1e5b7d4c2a9e8f6b1d0c3a5e7f"
}
```

- **`code`** is stable: a client acts on it, never on the message.
- **`message`** is for the user. It never holds a path, a query, a library name or an error of the
  system: those go to the log of the web server, with the request id.
- **`details`** is there for a request that is not valid (`invalid_request`): the `detail` list of
  the other versions, which says where. A test case refused for its packages has them too: see
  [The package allow list](#the-package-allow-list).
- **`request_id`** is also in the header `x-request-id`. Support finds the log of the request with it.

A route answers with an `ApiError`. Some answers are made before the route: by the
authentication (401; every route but `GET /alpha/v1/sign-in` needs a token), by an extractor (422 for a body, a query or a path that is not valid, 413
for a body that is too large, and the refusal of a role or a tenant: see below) or by the router (404, 405).
They have the bodies of the other versions, so the middleware `structured_errors` gives them this
body, chosen by their status. It runs inside the middleware of the request context, which gives
every request its id, and only for the paths under `/alpha/v1`: the other versions answer as
before.

**401 or 403.** 401 `unauthorized` means "sign in again": the token is missing, not valid or
expired. 403 `forbidden` means "ask for access": the token is valid, but the role or the tenants
of the caller do not allow the request, or the tenant of the address does not exist. The other
versions answer both with their 401 `{"result":"unauthorized"}`, byte for byte, as before. The
policies of `src/auth/mod.rs` (`authorize_tenant`, `authorize_admin`, `authorize_any_role`) and an
unknown tenant return `AppError::NotAllowed`, whose answer is that 401 with the marker
`CallerNotAllowed` among its extensions; `structured` turns an answer with the marker into the 403.

```mermaid
flowchart LR
    caller["Caller"]
    context["api/middleware.rs: request_context"]
    structured["alpha/api/error.rs: structured"]
    auth["api/middleware.rs: authenticate"]
    route["A route of /alpha/v1"]
    caller -- "request" --> context
    context -- "request with its RequestId" --> structured
    structured -- "request" --> auth
    auth -- "401 with the body of the other versions" --> structured
    auth -- "request with its Principal" --> route
    route -- "ApiError in the extensions of the answer, 422 of an extractor, or 401 marked CallerNotAllowed" --> structured
    structured -- "ErrorBody: code, message, details, request_id" --> context
    context -- "answer with the header x-request-id" --> caller
```

_Where an error of `/alpha/v1` gets its body. The route does not know the request id: it puts the
`ApiError` among the extensions of its answer, and `structured` writes the body with the id that
`request_context` gave the request. A 500 writes what went wrong to the log with the same id._

| Code | Status | When |
| --- | --- | --- |
| `bad_request` | 400 | The request cannot be read |
| `unauthorized` | 401 | The token is missing, not valid or expired: sign in again |
| `forbidden` | 403 | The token is valid, but the role or the tenants of the caller do not allow the request, or the tenant does not exist |
| `user_required` | 403 | See [Personal access tokens](#personal-access-tokens) |
| `not_found` | 404 | No such address, or nothing of the tenant there: a test case, a run, a picture or an artifact of another tenant is not found |
| `request_unknown` | 404 | See [Schedules in the API](#schedules-in-the-api) |
| `method_not_allowed` | 405 | The address does not take the method |
| `name_taken`, `testcase_exists`, `lease_held`, `testcase_unavailable`, `run_exists`, `report_missing`, `report_too_large` | 409 | See the routes |
| `head_changed` | 412 | See [Saving a new head](#saving-a-new-head) |
| `too_large` | 413 | The body is over the limit of the route |
| `range_not_satisfiable` | 416 | See [Runs in the API](#runs-in-the-api) |
| `invalid_request`, `archive_invalid`, `report_invalid`, `testcase_mismatch`, `tenant_unknown`, `testcase_unknown`, `timeperiod_unknown`, `location_unknown`, `role_not_allowed` | 422 | The request breaks a rule |
| `package_not_allowed`, `requirements_invalid` | 422 | See [The package allow list](#the-package-allow-list) |
| `too_many_secrets` | 422 | See [Parameters and secrets of a tenant](#parameters-and-secrets-of-a-tenant) |
| `too_many_files`, `files_too_large` | 422 | See [Files of a tenant](#files-of-a-tenant) |
| `storage_full` | 422 | The tenant uses all of its storage quota: a new test case, a revision, a file or an uploaded run is refused. See [Storage quota of a tenant](#storage-quota-of-a-tenant) |
| `if_match_missing` | 428 | See [Saving a new head](#saving-a-new-head) |
| `internal_error` | 500 | Anything else; the details are in the log |
| `queue_full` | 503 | See [Schedules in the API](#schedules-in-the-api) |
| `report_timeout` | 503 | See [The report file of a run](#the-report-file-of-a-run) |
| `server_busy` | 503 | Too many large bodies, too many uploaded files to unpack, or too many screenshots and report files to build again for a download, at the same time: the request waited 30 seconds for its turn. Send it again |

## Test cases in the API

The test cases of a tenant, their revisions and their editing leases
(`src/alpha/api/testcases.rs`). `{tenant_name}` is the name of the tenant, as in `/v6`. A viewer
reads; an editor (or an administrator) writes. A test case of another tenant, or a deleted one,
is 404 for every route: every query of `repositories/testcases.rs` takes the tenant, and the tables
without a tenant of their own (revisions, leases) are read through a test case of the tenant.

| Route | Who | Does |
| --- | --- | --- |
| `GET /alpha/v1/{tenant_name}/testcases` | viewer | The test cases by name, in pages (`limit` 1 to 500, default 100; `offset`); `next_offset` is `null` on the last page. Each item is what the route of one test case gives, with its head and its lease: two queries for the page, not one for each test case |
| `POST /alpha/v1/{tenant_name}/testcases?name=...` | editor | Creates a test case from its file (the body, `application/vnd.alyvix.testcase+zip`), with the file as first revision and head. 201 with the test case. The id is the `testcase_id` of the file |
| `GET /alpha/v1/{tenant_name}/testcases/{testcase_id}` | viewer | The test case, its head revision and its lease (`null` when nobody edits it) |
| `PATCH /alpha/v1/{tenant_name}/testcases/{testcase_id}` | editor | Renames it: `{"name": "..."}`. 409 `name_taken` when the tenant has another test case with the name |
| `DELETE /alpha/v1/{tenant_name}/testcases/{testcase_id}` | editor | Deletes it softly (204): its revisions and runs stay, its name is free again |
| `GET .../testcases/{testcase_id}/revisions` | viewer | The revisions, the newest first, in pages as above |
| `GET .../revisions/{revision_id}` | viewer | What a revision is: hashes, required capabilities, size, origin, parent |
| `GET .../revisions/{revision_id}/archive` | viewer | The test case file of the revision |
| `GET .../revisions/{revision_id}/graph` | viewer | `{"testcase": ..., "layout": ...}`, so a viewer does not unpack the file |
| `PUT .../testcases/{testcase_id}/head` | editor | Saves a file as the new head, with `If-Match` (see below) |
| `PUT .../testcases/{testcase_id}/lease` | editor | Takes or renews the editing lease for two minutes: `{"holder": "...", "client_id": "..."}` |
| `DELETE .../testcases/{testcase_id}/lease?client_id=...` | editor | Ends the lease of that editor (204); a lease of another editor stays |

**A file that a user sends is untrusted.** It is read on the blocking pool with
`ingest/report.rs: read_testcase`, which shares its code with the reader of the test case inside
a report: at most 64 MiB (the body limit of the two routes that take a file, 413 above it), at
most 4096 entries, 128 MiB for one unpacked entry and 256 MiB for all of them. It must be a test
case, not a report, and its hashes must be the ones of its manifest (`Archive::verify`). The file
stored is the one sent, written again from its entries. A file that breaks a rule is 422
`archive_invalid`, with the message of the reader, which names the file and never the server.

- **Names.** 1 to 100 characters, no `/`, `\` or control character (the name of the file without
  `.alyvix`). Unique among the test cases of the tenant that are not deleted.
- **The id is the `testcase_id` of the file, and it is unique on the server**, among all tenants
  and deleted test cases too (the key of `alpha.testcases`). A second `POST` of the same file is 409
  `testcase_exists`: the file is saved with `PUT .../head`, or as a copy, which gets a new id.
- **`created_by` of a revision stays empty**: the token says roles and tenants, not who the user is.

### Saving a new head

A save sends the file with the content hash of the revision it was based on: `If-Match` holds the
`content_sha256` of that revision (64 lowercase hexadecimal digits, quoted as an entity tag or
not). The test case row is locked for the save, so two saves are made one after the other.

```mermaid
sequenceDiagram
    participant S as Studio
    participant W as Web server (api/testcases.rs: save_head)
    participant B as Blocking pool (report.rs: read_testcase)
    participant D as Database (repositories/testcases.rs: save_head)
    S->>W: PUT .../testcases/{testcase_id}/head, If-Match: content hash, body: file
    W->>W: based_on: no hash in If-Match is 428 if_match_missing
    W->>B: the file
    B-->>W: manifest and revision, or 422 archive_invalid
    W->>W: another testcase_id in the file than in the address is 422 testcase_mismatch
    W->>D: packages::of_tenant: the allow list of the tenant
    D-->>W: rows, or a package outside them is 422 package_not_allowed
    W->>D: lock the test case of the tenant (SELECT ... FOR UPDATE)
    alt the head has another content hash than If-Match
        D-->>W: Changed
        W-->>S: 412 head_changed
    else the same content as a revision of the test case
        D->>D: head_revision_id = that revision
        D-->>W: Head(revision)
        W-->>S: 200 RevisionInfo
    else a new content
        D->>D: insert the revision (parent: the head, origin: editor), head_revision_id = it
        D-->>W: Head(revision)
        W-->>S: 200 RevisionInfo
    end
```

_A save. A 412 tells Studio that somebody else saved in the meantime: it reads the new head and
offers to open it, to save on top of it (a new `PUT` with the new hash) or to save a copy._

**The editing lease** is advice; the check of `If-Match` is the guarantee. One row of
`alpha.edit_leases` per test case. The editor that holds the lease renews it with the same
`client_id`; another editor gets 409 `lease_held`, whose message says who edits it and until
when, and takes it only after it has ended. `GET .../testcases/{testcase_id}` shows a lease that
has not ended.

**Deleting a tenant.** The tables `testcases`, `schedules`, `runners`, `blobs` and `runs` keep
their tenant (`ON DELETE RESTRICT`). The route of every version that deletes a tenant
(`DELETE /v6/super-admin/tenants/{tenant_id}`) asks first (`alpha::db::keeps_tenant`) and answers
409 with a message when the tenant has such rows, before the orchestrator deletes the folder of
the tenant. Without the schema `alpha` it answers as before. Only what configures a tenant goes
with it: its allow list of packages, its parameters, its files, the access tokens limited to it
and its rows of `sync_state` (`ON DELETE CASCADE`), and its secrets,
which the orchestrator removes with the other secrets of a tenant that no longer exists.

## Schedules in the API

When the test cases of a tenant run, and where they may (`src/alpha/api/schedules.rs`). Every
route is for editors (and administrators), the reads too, except `GET .../run-requests/...`, which a
viewer may ask. A schedule of another tenant is 404: every query of `repositories/schedules.rs`
for the API takes the tenant.

| Route | Does |
| --- | --- |
| `GET /alpha/v1/{tenant_name}/schedules` | The schedules, the oldest first, in pages (`limit`, `offset`, `next_offset` as for the test cases). The schedules of a deleted test case are listed too, so they can be deleted |
| `POST /alpha/v1/{tenant_name}/schedules` | Creates a schedule (201). It never ran, so it is due at once |
| `GET /alpha/v1/{tenant_name}/schedules/{schedule_id}` | One schedule with the `warnings` that a save would give now, and nothing is changed: a client asks this after a new revision of the test case, or when the runners changed |
| `PUT /alpha/v1/{tenant_name}/schedules/{schedule_id}` | Sets every field of a schedule; a field left out takes its default |
| `DELETE /alpha/v1/{tenant_name}/schedules/{schedule_id}` | Deletes it (204); its runs stay, without it |
| `POST .../schedules/{schedule_id}/run-now` | One run of what the schedule runs, now (202 `{"request_id": "..."}`) |
| `POST .../testcases/{testcase_id}/run-now` | One run of the head revision of a test case, with or without a schedule, now (202 `{"request_id": "..."}`). Body: `{}`, or `{"location": "<label>"}` with a label of `GET .../locations` |
| `GET .../run-requests/{request_id}` | Where a run asked with "run now" is: `{"state": ..., "run_id": ..., "reason": ...}` |
| `GET /alpha/v1/{tenant_name}/locations` | `{"locations": [...]}`: the labels that a schedule of the tenant can ask for |

The body of `POST` and `PUT`:

```json
{
  "testcase_id": "0b6c2f0e-6a43-4c0e-9d0f-4f5b8f3a2c11",
  "revision_id": null,
  "interval_minutes": 5,
  "timeperiod_id": 3,
  "location": "rome",
  "enabled": true,
  "parameters": { "city": "Rome" }
}
```

- **`testcase_id`** is a test case of the tenant that is not deleted; **`revision_id`** one of its
  revisions, or `null` for the head as it is when the schedule is due. Otherwise 422
  `testcase_unknown`.
- **`timeperiod_id`** is a timeperiod of the tenant: one whose `tenant_id` is the tenant, as the
  routes `/v6/{tenant_name}/timeperiods` show them. A timeperiod of another tenant, or one without
  a tenant, is 422 `timeperiod_unknown`. `null`: always.
- **`interval_minutes`** is at least 1. When a `PUT` changes it and the schedule ran before, the
  next time is counted again from the last run, so a shorter interval takes effect at once.
- **`location`**: 1 to 64 letters, digits, `.`, `_` or `-`; `local` asks for the slots of the
  server. `null`: any place.
- **`parameters`**: the values that are not secret, by name (1 to 100 characters, no control
  character), at most 64 KiB as JSON. They go over the parameters of the tenant with the same
  name. The runtime checks them against the parameters of the test case when the run starts.
  Secrets are not here: see [Parameters and secrets of a tenant](#parameters-and-secrets-of-a-tenant).

**The answer of a save** is `{"schedule": {...}, "warnings": [...]}`. A warning never stops the
save; each has a stable `code` and a `message`:

| Code | When |
| --- | --- |
| `location_unset` | The schedule has no location, and the places of the tenant have more than one label: its runs may go to any of them, and their durations are then not comparable |
| `no_runner_available` | No place of the tenant has the location of the schedule, or the tenant has no place at all |
| `capability_missing` | No place that the schedule allows has every capability that the revision requires; the message names what is missing on the place that lacks least |

The last two are the decisions of `RunnerPool::take` made in advance: the run itself would be
stored as failed with the same code.

**Browser engines.** A revision whose test case needs a browser also requires the engine of its
settings (`settings.browser.engine` of `testcase.json`), as the capability `browser:chromium`,
`browser:firefox` or `browser:webkit` (`ingest/report.rs: stored`, for a saved test case and for
the test case of a report). A runner states the engines that its runtime has installed (see
[On the machine of the runner](#on-the-machine-of-the-runner)). One rule says what a place lacks,
for the warnings and for `RunnerPool::take` (`pool.rs: lacks`): a capability lacks when the place
does not state it, except an engine, which lacks only when the place states at least one engine
and not this one. A place that states no engine, such as a runner of an older version or one
whose runtime did not answer, is not counted as lacking any. A missing engine has its own message,
with the same code:

```text
No runner of the tenant at the location "rome" has the browser Firefox. An administrator can add
it to a runner (the container image is built with the browsers of BROWSERS, for example "chromium
firefox"), or the test case can use another browser: its settings, Browser engine.
```

A revision saved before the runners stated engines requires no engine.

**The places of a tenant** are the runners of the tenant in the registry that are not revoked,
connected or not, with the capabilities they said at their last connection
(`repositories/runners.rs: of_tenant`). `GET .../locations` lists their labels.
A runner that is offline counts, so a schedule for it is saved without a warning.

**"Run now"** sends the test case, the revision, the location and the parameters of the schedule
to the scheduler, with the trigger `manual`. The run is not tied to the schedule: a run of the
schedule that waits or goes on does not stop it, and its row has no schedule. 409
`testcase_unavailable` when the test case was deleted or has no revision; 503 `queue_full` when
1000 runs wait already.

**"Run now" for a test case** (`POST .../testcases/{testcase_id}/run-now`) does the same for any
test case of the tenant, with no schedule: the head revision as it is when the run starts, the
parameters of the tenant, the trigger `manual`. The body is JSON and required: `{}` runs at any
place; a `location` must be one of the labels of `GET .../locations`, otherwise 422
`location_unknown`, whose message lists the labels. A test case of another tenant is 404; a
deleted one, or one without a revision, 409 `testcase_unavailable`.

**Where a run asked with "run now" is.** Both routes answer `{"request_id": "<uuid>"}`, and
`GET .../run-requests/{request_id}` answers what the scheduler knows of it
(`src/alpha/run_requests.rs`):

| `state` | `run_id` | `reason` | When |
| --- | --- | --- | --- |
| `queued` | `null` | `null` | It waits in the queue of the scheduler |
| `running` | `null` | `null` | It has a place and runs, or its report is being stored |
| `finished` | the run | `null` | The run is stored; `GET .../runs/{run_id}` and `.../report` read it |
| `not_started` | the failed run | why | No place could take it, its packages were refused, or its process or runner refused to start it. The failed run is stored with the same message |
| `not_stored` | `null` | why | The run ended but the database did not take it |

The requests live in the memory of the orchestrator, beside the queue. One that ended is kept one
hour, and at most 10 000 are kept: the oldest that ended go first. A request of another tenant,
one that is forgotten and any request after a restart of the orchestrator are 404
`request_unknown`. The runs of a schedule have no request.

```mermaid
sequenceDiagram
    participant E as Editor
    participant W as Web server (api/schedules.rs)
    participant D as Database (repositories/schedules.rs, runners.rs)
    participant O as Orchestrator (endpoint.rs)
    participant S as Scheduler (scheduler.rs)
    E->>W: POST /{tenant_name}/schedules, ScheduleBody
    W->>D: definition: test case and revision of the tenant
    D-->>W: required capabilities, or 422 testcase_unknown
    W->>D: timeperiod_of: timeperiod of the tenant
    D-->>W: yes, or 422 timeperiod_unknown
    W->>D: of_tenant: locations and capabilities of the runners
    W->>W: warnings: location_unset, no_runner_available, capability_missing
    W->>D: create (or update), filtered by tenant
    W-->>E: 201 ScheduleSaved: schedule and warnings
    E->>W: POST /{tenant_name}/schedules/{schedule_id}/run-now
    W->>D: find: the schedule of the tenant, or 404
    W->>O: POST /web/v1/alpha/run-now, RunNow (tenant, test case, revision, location, arguments)
    O->>S: Scheduler::run_now
    S->>D: definition: test case of the tenant, not deleted
    S-->>O: Asked: queued with a request id, not_found or queue_full
    O-->>W: Asked
    W-->>E: 202 request_id, 409 testcase_unavailable or 503 queue_full
    E->>W: GET /{tenant_name}/run-requests/{request_id}
    W->>O: GET /web/v1/alpha/run-requests/{request_id}?tenant_id=...
    O->>S: RunRequests::status, for the tenant only
    S-->>O: queued, running, finished, not_started, not_stored, or unknown
    O-->>W: RequestStatus, or 404
    W-->>E: 200 RequestStatus, or 404 request_unknown
```

_A save, a "run now" and where that run is. The web server checks everything against the tenant
of the address before it writes; the scheduler, which lives in the orchestrator, is reached
through the internal endpoint, as `GET /alpha/v1/server` reads its status._

```mermaid
stateDiagram-v2
    [*] --> queued: run_now (Scheduler)
    queued --> running: a place takes it (Scheduler pass)
    queued --> not_started: no place at its location (ingest)
    running --> finished: its run is stored (ingest)
    running --> not_started: packages, process or runner refused it (ingest)
    running --> not_stored: the database did not take it (ingest)
    finished --> [*]: forgotten after one hour
    not_started --> [*]: forgotten after one hour
    not_stored --> [*]: forgotten after one hour
```

_The states of a request of "run now". The scheduler moves it to `running`; the job that stores
the runs (`ingest/mod.rs`) gives it its end, with the id of the stored run._

When the orchestrator cannot be reached, the save, "run now", `GET .../run-requests/...` and
`GET .../locations` answer 500 and nothing is written.

Three tests need the database (`cargo test -- --ignored alpha::api::schedules` with
`ALYVIX_TEST_DATABASE_URL`): the checks of a save and of every route from another tenant, the
places of a tenant and the warnings they give, and "run now" into a scheduler built in the test,
of a schedule and of a test case, with its request id, its state `queued`, a request of another
tenant, a location that the tenant does not have and a deleted test case.
The internal route and its client are only compiled: the orchestrator is not started by a test.

## Parameters and secrets of a tenant

The values that the runs of a tenant get, beside the ones of a schedule
(`src/alpha/api/parameters.rs`).

| Route | Who | Does |
| --- | --- | --- |
| `GET /alpha/v1/{tenant_name}/parameters` | viewer | `{"parameters": {...}}`: the values of the tenant that are not secret |
| `PUT /alpha/v1/{tenant_name}/parameters` | editor | Replaces them all (204), with the limits of the parameters of a schedule: names of 1 to 100 characters, at most 64 KiB as JSON |
| `GET /alpha/v1/{tenant_name}/secrets` | editor | `{"names": [...]}`: the names of the secrets, never a value |
| `PUT /alpha/v1/{tenant_name}/secrets/{name}` | editor | Sets a secret (204): `{"value": "..."}`, 1 to 8192 bytes. 422 `too_many_secrets` when the tenant has 100 already |
| `DELETE /alpha/v1/{tenant_name}/secrets/{name}` | editor | Deletes it (204), or 404 |

- **The parameters** are one row of `alpha.tenant_parameters` for each tenant, a JSON object.
- **The secrets are in the secrets store**, which only the orchestrator opens: the web server sends
  them through the internal endpoint (`/web/v1/alpha/tenants/{id}/secrets`), as it does for the
  other secrets of a tenant. They are one sealed entry for each tenant (`SecretKey::TenantSecrets`,
  the file `tenants/{id}/secrets.enc`), a JSON object of the values by name. A change reads the
  entry, changes it and writes it back while it holds a lock, so two changes do not undo each other.
- **A value is written only.** No answer gives it back. Its body is read by hand, not by the JSON
  extractor, whose error would quote it: a body that is not valid gets a fixed message. In memory
  it is a `SecretString`, which `Debug` and the log never print.

**What a run gets.** The scheduler reads the parameters that the revision declares (the
`parameters` of its `testcase.json`) when it puts a run in the queue:

- **arguments**: the parameters of the tenant, with the ones of the schedule or of "run now" over
  them, and only the names that the revision declares as values. A parameter of type `file` is
  never sent as an argument: it gets a file of the tenant (see [Files of a tenant](#files-of-a-tenant)).
- **secrets**: the secrets of the tenant that the revision declares as `secret`. Their values are
  read from the store only when the run has its slot, and go only into the `run` command of the
  session.
- **A declared parameter without a value is refused by the runtime**, not by the server: the run
  fails with `arguments_invalid`, whose message names the parameter. A secret that the tenant does
  not have is such a parameter, unless the test case gives it a default.

```mermaid
sequenceDiagram
    participant E as Editor
    participant W as Web server (api/parameters.rs)
    participant D as Database (repositories/parameters.rs)
    participant O as Orchestrator (endpoint.rs)
    participant T as Secrets store (tenant_secrets.rs)
    participant S as Scheduler (scheduler.rs)
    participant R as Process of the run
    E->>W: PUT /{tenant_name}/parameters, ParametersBody
    W->>D: replace: the row of the tenant in alpha.tenant_parameters
    W-->>E: 204
    E->>W: PUT /{tenant_name}/secrets/{name}, the value
    W->>O: PUT /web/v1/alpha/tenants/{id}/secrets, TenantSecret
    O->>T: put: the sealed entry of the tenant, under a lock
    O-->>W: SecretChanged
    W-->>E: 204, or 422 too_many_secrets
    S->>D: definition: declared parameters and requirements.txt of the revision
    S->>D: parameters::of_tenant
    S->>S: admit: values of the tenant under the ones of the run, declared names only
    S->>T: values, when the run has its slot
    S->>R: run command: arguments and the declared secrets
```

_A parameter and a secret, from the editor to a run. The web server never holds a value longer
than the request, and nothing but a run reads a value out of the store._

`src/alpha/tenant_secrets.rs` has two tests with a store in a temporary folder: the secrets of one
tenant are not seen or deleted from another, the file holds no value, 100 changes at the same time
are all kept, and the limit. A test of the scheduler (database) checks what a run gets.

## Files of a tenant

A test case that needs a file of the machine declares a parameter of type `file`. The runtime
copies the file into the working folder of the session before the first node, and a node gets
the path of the copy. On the server the files are kept for each tenant, and a run gets them with
its test case (`src/alpha/api/files.rs`, `src/alpha/repositories/files.rs`). They are managed by
editors only, as the secrets:

| Route | Does |
| --- | --- |
| `GET /alpha/v1/{tenant_name}/files` | `{"files": [{"name", "file_name", "size_bytes", "sha256", "updated_at"}]}`, by name. Never the content |
| `PUT /alpha/v1/{tenant_name}/files/{name}?file_name=...` | Stores the body as the file `name` (204), in the place of a file with that name |
| `DELETE /alpha/v1/{tenant_name}/files/{name}` | Deletes it (204), or 404 |

- **No route gives the content back.** The list says the size and the SHA-256 (64 lowercase
  hexadecimal digits) of each file, so a client can tell whether the file it has is the one
  stored. Only a run reads the content.
- **`name`** has the rule of the name of a parameter: 1 to 100 characters, no control character.
- **`file_name`** is the name of the file on the machine of the run, Windows or Linux, and the
  name that the copy of the runtime keeps: 1 to 255 bytes, no control character and none of
  `/ \ < > : " | ? *`, not `.` or `..`, no `.` or space at the end, and not a name that Windows
  keeps for a device (`CON`, `PRN`, `AUX`, `NUL`, `COM1` to `COM9`, `LPT1` to `LPT9`, also with
  an extension). Otherwise 422 `invalid_request`.
- **Limits** (`repositories/files.rs`): a file has 1 byte to 10 MiB (an empty body is 422
  `invalid_request`, a larger one 413 `too_large`); a tenant has at most 100 files (422
  `too_many_files`) and 64 MiB of them together (422 `files_too_large`). A file that takes the
  place of another one counts only once. Two uploads of a tenant at the same time take turns:
  each holds a lock on the row of the tenant while it counts.
- **The files are rows of `alpha.tenant_files`**, content included (`bytea`), and go with their
  tenant. They are test data, not secrets: a password belongs in a secret.

**Which file a run gets.** For each parameter of type `file` that the revision declares, the
scheduler takes the file of the tenant whose name is the text that the schedule (its
`parameters`) or "run now" gives for the parameter; without a value, the file with the name of
the parameter. The parameters of the tenant do not choose a file. The names are resolved when
the run enters the queue (`Scheduler::admit`, `Wanted::files`); the content is read only when
the run has its slot, and only for a revision that declares a file parameter. A file that the
tenant does not have is not given, and neither is a value that is not a text: the runtime refuses
the run and names the parameter, as for a missing secret. Two parameters may name the same file,
so a run is refused with `files_too_large` when its files are more than 100 or take more than
64 MiB.

**Where the files are on the machine of the run.** Each file is written to
`files/<index>/<file_name>` in the folder of the run, before the runtime starts: the index is
the place of the file in the list of the run, so two files with the same file name do not meet.
The `run` command of the session names each file by that path, relative to the folder of the
run, where the runtime starts. On a runner the files travel with `start`: their file names and
sizes in the message (`wire.rs: FileHeader`), their bytes after the test case file. The runner
checks the limits of a run before it reads them, and never takes a path from a message. The
files go away with the folder of the run.

```mermaid
sequenceDiagram
    participant E as Editor
    participant W as Web server (api/files.rs)
    participant D as Database (repositories/files.rs)
    participant S as Scheduler (scheduler.rs)
    participant R as Runner (runner.rs)
    participant C as Runtime of the run (alyvix session --stdio)
    E->>W: PUT /{tenant_name}/files/{name}?file_name=..., the bytes of the file
    W->>W: FileName checked, SHA-256 made on the blocking pool
    W->>D: put: lock on the tenant, limits counted, row of alpha.tenant_files written
    W-->>E: 204, or 413 too_large, or 422 too_many_files or files_too_large
    S->>S: admit: each file parameter with the name of its file (Wanted::files)
    S->>D: for_run: the content, when the run has its slot
    S->>R: start (FileHeader: file name and size of each file), then the test case file, then the bytes of each file
    R->>R: limits of a run checked, files written to files/index/file_name in the folder of the run
    S->>C: run command, relayed by the runner: files, each one by its path in the folder of the run
    C->>C: copies each file into the working folder of the session
```

_A file from its upload to the runtime of a run. On the machine of the server `local.rs: start`
writes the files in the same place. The web server never sends a file back, and nothing but a
run reads its content from the database._

Tests: the file name and the limits of a runner (plain); store, replace, delete, another tenant,
a deleted tenant, the count and the bytes of a tenant with uploads at the same time (database,
`alpha::api::files`); the routes over HTTP with 413 and 422 (`alpha::api::over_http`); the file
that a run gets by the name of the schedule, by the name of the parameter, and none for a file of
another tenant (database, `alpha::scheduler`); a file that reaches the test case on the machine of
the server and on a runner (runtime, `alpha::runs::local`, `alpha::runner`).

## The package allow list

The code nodes of a test case may use Python packages, named in its `requirements.txt`. A tenant
may use only the packages of its allow list, each with one exact version, which an administrator
sets (`src/alpha/api/packages.rs`):

| Route | Does |
| --- | --- |
| `GET /alpha/v1/super-admin/tenants/{tenant_id}/packages` | `{"packages": [{"name", "version", "hashes"}]}`, by name; with `Accept: text/plain` the same list as a requirements file with hashes; 404 for a tenant that does not exist |
| `PUT /alpha/v1/super-admin/tenants/{tenant_id}/packages` | Replaces the whole list in one transaction and answers it, as `GET` does. The body is JSON, or with `Content-Type: text/plain` a requirements file with hashes |

- **A package** is a name of the package index, one exact version and the SHA-256 of each of its
  files that may be installed (64 lowercase hexadecimal digits), 1 to 256, each once, kept sorted:
  a package with compiled code has a file for each system and version of Python. At most 500
  packages, each name once. The column is `tenant_packages.hashes`, an array of `bytea`
  (migration 5 of the schema carried the one hash of each package of before into it).
- **The format of the tools** (`packages.rs: hashed`, `write_hashed`) is the one that
  `pip-compile --generate-hashes` (pip-tools) and `uv pip compile --generate-hashes` write: one
  `name==version` for a package, followed by one or more `--hash=sha256:<64 hex>`, on the same
  line or on continuation lines that end with `\`. Comments and empty lines ask for nothing; an
  environment marker after `;` is accepted and not stored: the list is a permission, not an
  installation plan. Every other line (an option such as `--index-url`, `-r` or `-e`, an
  address, a package without `==` or without a hash, a hash of another algorithm, a name or a
  version that the JSON would refuse, a package named twice) is 422 `invalid_request`, with
  `"details": [{"line": 3, "message": "..."}]`: the number of the line where the package starts
  and why. `GET` writes each package with one hash on a line, by name and with the hashes sorted,
  so a list is downloaded, changed and sent again. The administrator guide is
  [docs/packages.md](packages.md).
- **Names are compared as the package index compares them** (PEP 503): lower case, and every run
  of `-`, `_` and `.` as one `-`. They are stored that way: `Ruamel_Yaml` is `ruamel-yaml`. A
  version is compared as text.
- **`requirements.txt` is read with the rule of the runtime** (`packages.rs: pinned`): one
  `name==version` on a line, an empty line or a comment asks for nothing, and a package named
  twice is a line that cannot be used.
- **At save time** (`POST .../testcases`, `PUT .../head`) a file that asks for a package outside
  the list, or for another version, is 422 `package_not_allowed`, with
  `"details": [{"package": "numpy==2.1.0"}]`. A file with a line that cannot be used is 422
  `requirements_invalid`, with `"details": [{"line": 2}]`. The text of the file is kept with the
  revision (`testcase_revisions.requirements`).
- **At run time** the scheduler checks the revision again, with the list as it is then, before
  the run looks for a place. A refused run is stored as failed with the same code and a duration
  of 0, as a run that no place can take; "run now" still answers 202.

```mermaid
flowchart LR
    admin["Administrator"]
    read{"api/packages.rs: NewList, by Content-Type"}
    json["schemas.rs: PackagesBody, JSON"]
    text["packages.rs: hashed, then PackagesBody::from_hashed"]
    wrong["422 invalid_request with the lines"]
    route["api/packages.rs: replace_packages"]
    table["alpha.tenant_packages"]
    save["api/testcases.rs: create, save"]
    admit["scheduler.rs: admit"]
    check{"packages.rs: check"}
    stored["Revision stored with its requirements"]
    unprocessable["422 package_not_allowed or requirements_invalid"]
    queue["Queue of the scheduler"]
    failed["Ended with End::Refused: a failed run"]
    admin -- "PUT the whole list" --> read
    read -- "application/json or none" --> json
    read -- "text/plain" --> text
    text -- "a line that cannot be used" --> wrong
    json -- "packages with their hashes" --> route
    text -- "packages with their hashes" --> route
    route -- "delete and insert, one transaction" --> table
    table -- "rows of the tenant" --> check
    save -- "requirements.txt of the file" --> check
    admit -- "requirements of the revision" --> check
    check -- "save, allowed" --> stored
    check -- "save, refused" --> unprocessable
    check -- "run, allowed" --> queue
    check -- "run, refused" --> failed
```

_Two formats for the list, one check for a save and for a run. A list that changes after a save
does not touch the stored revisions: their runs fail until the list has their packages again._

- **The checks at save time and at run time compare name and exact version only**: the hashes
  do not count there.
- **A run that is allowed takes its packages with it**: each one with every SHA-256 of the allow
  list as it was when the run was put in the queue (`scheduler.rs: Wanted::packages`). The
  runner installs them, each file checked against the hashes of its package, before it starts
  the run, unless it installed the list when it connected (see
  [Python packages on a runner](#python-packages-on-a-runner)).
- **Only runners prepare the packages today.** A run on the machine of the server gets none, so
  the runtime refuses a test case with packages there (`packages_missing`).
- **Every package that the code imports is in the list,** also the ones that the listed packages
  depend on: the runner installs the listed packages only, so the allow list and
  `requirements.txt` name the dependencies too.
- **Several SHA-256 values for a package.** A package with compiled code has another file for
  each system and version of Python; with the hash of each file that the runners of the tenant
  take, one list fits every kind of runner. A package of pure Python has one file for all.
- **A revision stored before this check** has no `requirements` and counts as asking for nothing.

Tests: the reader of `requirements.txt`, the check, and the reader and the writer of the format
of the tools with continuation lines, comments, markers and each refusal (plain,
`alpha::packages`, `alpha::schemas`); the list of a tenant in both formats, a save with and
without the package, and from another tenant (database, `alpha::api::packages`,
`alpha::api::testcases`, `alpha::api::over_http`); the hash of a package of before carried over by
migration 5 (database, `alpha::db`); the packages that a run takes with all their hashes
(database, `alpha::scheduler`).

## Runs in the API

The runs of a tenant and what each one holds (`src/alpha/api/runs.rs`). A viewer reads them. A run,
a picture or an artifact of another tenant is 404: every statement of the reads in
`repositories/runs.rs` takes the tenant, also the ones that are given the start of a run found
before, and a picture must be of the tenant itself (`blobs.tenant_id`), not only linked from a run
of it.

| Route | Does |
| --- | --- |
| `GET /alpha/v1/{tenant_name}/runs` | The runs, the newest first, in pages (`limit`, `offset`, `next_offset` as for the test cases). Filters: `testcase_id`, `from` (included), `to` (not included), `exit` (`ok`, `warning`, `critical`, `failed`) |
| `GET .../runs/{run_id}` | The run, its artifacts (kind, media type, size, SHA-256, and for a video `start_offset_us`: when it began, `number`: its place in the order the pages opened, and `file_name`: its name in the report) and one page of its spans, with the same `limit` and `offset` |
| `GET .../runs/{run_id}/values` | Its values (variables, outputs, texts, lines of the console), in the order of the run, in pages |
| `GET .../runs/{run_id}/screenshots/{span_id}/{role}` | A screenshot of a span (`success`, `failure` or `annotation`) as one image file: WebP, or PNG with `?format=png` |
| `GET .../runs/{run_id}/artifacts/{kind}` | An artifact (`video`, `network_log`, `diagnostic_trace`, `flow` or `log`), whole or one range of its bytes. `?number=<n>` picks a video of a later page: the `number` that the run lists for it; without it, the first one |
| `GET .../runs/{run_id}/report` | The run as one report file (`.report.alyvix`), which the runtime and the editor open as a file of `alyvix run`, see [The report file of a run](#the-report-file-of-a-run) |
| `POST /alpha/v1/{tenant_name}/runs` | Editors, administrators and uploaders: stores the report file of a run made outside the server, see [Uploading a report](#uploading-a-report) |

- **The times of `from` and `to`** are written as in RFC 3339, with `Z` or an offset whose `+` is
  sent as `%2B`. With them PostgreSQL reads only the partitions of their months: the statement has
  a placeholder for each filter that is given, and the values are bound, so the months are known
  when it is planned. **Without them** the list covers every month; it is ordered by the start,
  the key of the partitions, so PostgreSQL reads the newest partitions first and stops when the
  page is full. A large `offset` still costs the rows it skips.
- **A run is found by its id alone.** The key of `runs` holds the start too, so this one lookup
  looks into every partition; everything after it is read with the start of the run, in one
  partition of each table.
- **The span tree is given flat, in pages.** A run may have 200 000 spans, so the tree is not
  built on the server. The spans come by number, each with `parent_span_id`, and the reader of a
  report checked that a parent always comes before its children: a client that reads the pages in
  order attaches every span to a parent it has already. Each span has its metrics
  (`{"ttfb": 12.5}`) and the roles of its screenshots, which are the addresses of the screenshot
  route.
- **A screenshot is rebuilt on the server**, so a browser never needs the codec of the screenshot
  store. A picture is a row of `blobs`: a key frame, or a delta frame on top of its base, with at
  most 16 delta frames above a key frame. The chain is read with a recursive query that follows
  `base_blob_id` among the pictures of the tenant only, and `alyvix_imgstore::rebuild_chain`
  rebuilds it on the blocking pool. The rows are not trusted: a chain that reaches no key frame of
  the tenant, a size, a codec or a pixel hash that does not agree is 500, and the reason goes to
  the log. A picture with a side over 16 383 pixels, which WebP cannot hold, comes as PNG.
- **The tag of a picture** (`ETag`) is its identity in the tenant, `blobs.sha256`. It is weak,
  because another version of the encoder may write the same pixels as other bytes. The answer
  says `Cache-Control: private, no-cache`: the browser keeps the file and asks again with
  `If-None-Match`, and the server answers 304 without rebuilding.
- **An artifact is streamed** from its pieces (`run_artifact_chunks`, at most 4 MiB each): one
  piece is read at a time, and only the part of it that the range needs (`substring`). `Range:
  bytes=first-last`, `bytes=first-` or `bytes=-count` gives 206 with `Content-Range`; a range that
  starts after the end is 416 `range_not_satisfiable` with `Content-Range: bytes */<size>`. Several
  ranges, another unit or a header that cannot be read are ignored, as RFC 9110 allows, and the
  whole artifact is sent. Every answer says `Accept-Ranges: bytes`, so a video can be played from
  any point. When the pieces do not add up to the size of the artifact the answer is 500 before any
  byte is sent; a piece that is gone while the artifact is sent cuts the answer, and the log says
  why.

```mermaid
sequenceDiagram
    participant B as Browser
    participant W as Web server (api/runs.rs: read_screenshot)
    participant D as PostgreSQL (repositories/runs.rs)
    participant P as Blocking pool (alyvix_imgstore)
    B->>W: GET .../runs/{run_id}/screenshots/{span_id}/{role}, If-None-Match
    W->>D: screenshot: runs, run_span_screenshots and blobs, all of the tenant
    D-->>W: blob id and sha256, or nothing: 404 not_found
    alt If-None-Match holds the tag W/"sha256"
        W-->>B: 304 with ETag
    else
        W->>D: chain: WITH RECURSIVE over base_blob_id, pictures of the tenant, at most 16 deltas
        D-->>W: frames, the key frame first
        W->>P: rebuild_chain(frames), then Picture::to_file(WebP or PNG)
        P-->>W: image file, or an error: 500 internal_error
        W-->>B: 200 image/webp or image/png, ETag, Cache-Control: private, no-cache
    end
```

_A screenshot. Only the first query runs when the browser has the picture already; the frames are
read and rebuilt only for a picture that the browser does not have._

```mermaid
sequenceDiagram
    participant B as Browser
    participant W as Web server (api/runs.rs: read_artifact)
    participant D as PostgreSQL (repositories/runs.rs)
    B->>W: GET .../runs/{run_id}/artifacts/video, Range: bytes=first-last
    W->>D: artifact: the row of the tenant, the number and the size of each piece
    D-->>W: StoredArtifact, or nothing: 404 not_found
    W->>W: wanted: the range, or 416 range_not_satisfiable, then pieces: which parts of which pieces
    W-->>B: 206 headers: Content-Range, Content-Length, Accept-Ranges: bytes
    loop each piece that the range touches
        W->>D: artifact_bytes: substring of the piece, artifact of the tenant
        D-->>W: at most 4 MiB
        W-->>B: the bytes, as part of the body
    end
```

_An artifact. The headers leave before any byte; the body is a stream that reads one piece at a
time, so a video is never whole in memory._

Four tests need the database (`cargo test -- --ignored alpha::api::runs alpha::repositories::runs`
with `ALYVIX_TEST_DATABASE_URL`): the filters, pages, spans and values of runs stored from the
report of the fixtures, and every read from another tenant; the plan of a list with a time range,
which names the partition of its month and not the one of another month; a screenshot that is a
key frame, its tag and 304, a delta frame made with `StoreWriter`, a base or a link to a picture of
another tenant and a frame with a wrong pixel hash; and a video of two pieces, whole, across the
two pieces, at its end and outside it. The same routes are asked over HTTP by the test of
[The routes over HTTP](#the-routes-over-http).

### The report file of a run

`GET /alpha/v1/{tenant_name}/runs/{run_id}/report` gives a stored run back as one report file
(`src/alpha/report_file.rs`, `api/runs.rs: read_report`), so that the editor opens a run of the
server in its player and `alyvix report show` reads it, as a file that `alyvix run` wrote. A
viewer may ask; a run of another tenant is 404.

| Answer | When |
| --- | --- |
| 200 `application/vnd.alyvix.report+zip` | The file, with `Content-Disposition: attachment; filename="<test case>_<start>.report.alyvix"`: the name of the test case with every character that is not a letter, a digit, `-`, `_` or `.` written as `_`, then the start in the offset of the run, as the runtime names its files |
| 404 `not_found` | No run with this id in the tenant |
| 409 `report_missing` | The run has no report: it could not start, its runner was lost or its report was refused. The run itself says why |
| 409 `report_too_large` | The revision, the artifacts and the pictures are over 64 MiB, the limit of an upload |
| 503 `report_timeout` | The file was not written in 120 seconds |

- **The file is rebuilt from the rows**; the uploaded file is not kept a second time. `testcase/`
  is the archive of the revision of the run, `manifest.json` comes from its manifest with the id
  of the run, `run.json`, `spans.jsonl` and `values.jsonl` are written from `runs`, `run_spans`,
  `run_span_metrics` and `run_values`, the lines of `values.jsonl` and `spans.jsonl` in the order
  of the run, and the members of `artifacts/`, `flow.jsonl` and `log.jsonl` are the artifacts as
  they were received. The pictures go into one `screenshots/run.axs` as the frames that the
  database keeps: each frame that a picture of a span needs is copied once, with the frames it is
  built on, and no picture is decoded or encoded. A run with hundreds of pictures comes back in
  the time of a copy.
- **Bounded.** The archive of the revision, every artifact and every frame of the pictures count
  once against 64 MiB before they are read, so the file is never larger than an upload may be;
  the file is written on the blocking pool.
- **What does not come back as it was sent.** The values are the same, the bytes may not be:
  numbers come back as decimals (`2000.0`), the attributes of a span in another order, and a
  `"truncated": false` is left out. The frames of the pictures have the bytes they were sent
  with, but `run.axs` may hold fewer of them and number them in another way: the frames that no
  span shows, and the ones no shown picture is built on, were never stored. A
  run uploaded with the logic of a revision that the server has already holds the test case of
  that revision. Every video comes back byte for byte under its name, with `videos` of `run.json`
  as the report had it, and a key of a loop comes back as a number or a text, as it was written
  (`run_spans.text_keys` keeps the places of the keys that are texts of digits).
- **A run stored before the server kept whole reports** (before `m0009`) has no `log` artifact
  and no `testcase_name`, `report_trigger` or `browser_headless`. Its `log.jsonl` starts with a
  warning line that says so, then has the lines of the console of the browser; the name is the
  one of the test case now, the trigger is `schedule` for a run of a schedule and `manual` for
  the others, and the browser is taken as headless. A run stored before `m0010` gives a key of a
  loop that is a text of digits back as a number.

```mermaid
sequenceDiagram
    participant C as Editor or runtime (viewer of the tenant)
    participant W as Web server (api/runs.rs: read_report)
    participant D as PostgreSQL (repositories/runs.rs)
    participant P as Blocking pool (report_file.rs: write)
    C->>W: GET .../runs/{run_id}/report
    W->>D: gather: the run of the tenant, report_parts, artifacts, screenshots and the frames they need (each once), values
    D-->>W: Gathered, or 404 not_found, 409 report_missing, 409 report_too_large
    W->>P: Gathered
    P-->>W: the archive (alyvix_format::Archive), as bytes
    W-->>C: 200 application/vnd.alyvix.report+zip, attachment, or 503 report_timeout after 120 s
```

_The report file of a run. Every read takes the tenant; the archive is written only when
everything it needs is read and under the limit._

One test needs the database (`cargo test -- --ignored alpha::api::runs::tests::an_uploaded_report_comes_back`):
the report of the fixtures, with the videos of two pages, a network log, a way of the run,
metrics whose names have a dot (`score.c1`), loop keys `2`, `"2"` and `"b"` and a line of the
console, is uploaded and read back as a file. The two files hold the same members; the members
of `testcase/`, `manifest.json`, the artifacts (both videos), `flow.jsonl` and `log.jsonl` are
equal byte for byte, and `run.json` (with its `videos`), the lines of `spans.jsonl` (with the
three keys as they were written) and `values.jsonl` and the pictures of `run.axs` are equal in
content. `GET .../runs/{run_id}` lists both videos with their `number` and `file_name`, and the
metrics with their names; `?number=1` gives the second video, `?number=2` is 404. The same run
with the new columns emptied and its `log` deleted gives the warning line and the key `"2"` as a
number; a run without a report gives 409, another tenant and an unknown run 404.

## Measures in the API

A measure is an item of the definition: a graph, a group, a node or a detail, named by the
`item_ref` of its spans (`main/node/n2`). The item is the same in every run, also after the user
renames it; `name` is what the user reads. The routes read the spans of the runs of one test case
(`src/alpha/api/measures.rs`, `repositories/runs.rs: trend, summary`). A viewer reads them.

| Route | Does |
| --- | --- |
| `GET /alpha/v1/{tenant_name}/testcases/{testcase_id}/measures?item=...` | The trend of one measure: a point for each of its spans in the runs of the range, the oldest run first, in pages (`limit`, `offset`, `next_offset`). A point has the run id, the start of the run, the number of the span, `iteration`, the name, the status, the duration and the three thresholds |
| `GET .../testcases/{testcase_id}/measures/summary` | For each item of the test case in the range, by item, in pages: the name in the newest run, the number of points, the points of each status (`ok`, `warning`, `critical`, `failed`, `timed_out`, `not_executed`), and the minimum, maximum, average, p50, p90, p95 and p99 of the duration in microseconds |

- **The range** is `from` (included) and `to` (not included), written as in RFC 3339, as for the
  list of runs; it is the start of the run that counts. **Without `to` it ends now, and without
  `from` it starts 24 hours before `to`**, so a query never reads every month by accident. The
  answer says the range it read (`from`, `to`).
- **Where the rows come from.** The spans are joined to the runs of the test case and of the
  tenant, with the range on both tables: PostgreSQL reads only the partitions of the months of the
  range. A trend finds its spans through the index on (`item_ref`, `started_at`) of `run_spans`,
  and its runs through the one on (`testcase_id`, `started_at`) of `runs`.
- **A span inside a loop** runs several times in one run. Each time is a point of the trend, with
  its own `iteration` (the keys of the loops around it, the outermost first), and each time counts
  in the summary.
- **The durations of the summary** are only of the spans that were executed; a span that was not
  executed counts among the points and in `not_executed`. The percentiles are computed by
  PostgreSQL with `percentile_cont`, which interpolates between the two nearest durations. An item
  whose spans were never executed in the range has `null` for every duration. The span of the run
  itself (its item is empty) is not a measure: its numbers are the ones of the list of runs.
- **A deleted test case** still shows its measures. A test case of another tenant, or one that
  does not exist, is 404 `not_found`.

Two tests need the database (`cargo test -- --ignored alpha::api::measures`): four runs stored
from the report of the fixtures, one of them in October, one with a span in a loop and one with
another name; the points, the pages and the bounds of the range; the counts and the percentiles of
the summary, checked against numbers computed by hand; a deleted test case; and every read from
another tenant.

## Uploading a report

A run made outside the server, for example in a build pipeline, is sent as its report file
(`POST /alpha/v1/{tenant_name}/runs`, `src/alpha/api/runs.rs: upload_run`). The body is the
file itself (`application/vnd.alyvix.report+zip`), as for the creation of a test case. An
editor, an administrator or an `uploader` of the tenant may upload. The role `uploader` allows
nothing else: it is the role of the token of a pipeline (see
[Personal access tokens](#personal-access-tokens)).

| Answer | When |
| --- | --- |
| 201 `{"run_id": "..."}` | The run is stored. Its address is `.../runs/{run_id}` |
| 200 `{"run_id": "..."}` | The tenant has this run already: nothing changed, so a pipeline may send the same report again |
| 409 `run_exists` | A run with the id of the report is stored already, but not in this tenant |
| 413 `too_large` | The body is over 64 MiB (`REPORT_MAX_BYTES`, the limit of the report of a run of the server) |
| 422 `report_invalid` | The file is not a report that can be read, or its start cannot be true. The message is the one of the reader or of `store`: it names the file, never the server. A report with more than 10 000 screenshots, with one of more than 50 megapixels or with more than 8 000 megapixels together is refused before any picture is decoded (`ingest/report.rs: pictures_fit`); the message says to take fewer screenshots or a smaller viewport |
| 422 `testcase_unknown` | The tenant has no test case with the id of the report |

- **The file is untrusted.** It is read with `ingest/report.rs: read` on the blocking pool, with
  the same rules as the report of a run of the server, then stored with `ingest/store.rs: store`
  in one transaction.
- **An upload never makes a test case.** The test case of the report must be of the tenant,
  deleted or not (`repositories/testcases.rs: owned`), as `store` asks too. A test case of another
  tenant and one that does not exist give the same answer, so the answer says nothing of other
  tenants.
- **What the server knows wins.** The row has the trigger `upload`, no schedule, no runner and no
  location; `server_id` is the id of this server, which the web server reads once when it starts
  (the registry on Windows, `<config dir>/server_id` on Linux). When it could not be read, the
  log says so and an upload answers 500.
- **The start is believed only inside the retention.** A report may name any start, and a month of
  partitions is made for the start it names. So the start must be at most the retention of the
  runs before now (the longer of `successful_retention_period` and `failed_retention_period` of
  the settings, in hours, as the cleaner reads them) and at most 10 minutes after now, for the
  clock of the machine that made the run (`ingest/mod.rs: upload_believed`).
- **The revision.** When the test case has a revision with the logic hash of the report, the run
  points to the newest one; otherwise the test case inside the report becomes a new revision with
  the origin `run`.
- **A run id is unique on the server.** `store` looks for the id among the runs of every tenant.
  When the run is of the tenant the answer is 200; when it is not, 409 `run_exists`, and nothing
  of that run is shown. The answer tells only that the id is taken, an id that the caller sent.
- **An uploaded run is not published** to the NATS and OpenTelemetry channels of the tenant (see
  [Publication of a stored run](#publication-of-a-stored-run)): the web server stores it, and it
  holds none of the credentials of the channels, which only the orchestrator reads. It would need
  a notice to the orchestrator after the commit.

```mermaid
sequenceDiagram
    participant P as Pipeline (token of an uploader or of an editor)
    participant W as Web server (api/runs.rs: upload_run)
    participant B as Blocking pool (report.rs: read)
    participant D as PostgreSQL (repositories, ingest/store.rs)
    P->>W: POST /{tenant_name}/runs, body: report file (over 64 MiB is 413 too_large)
    W->>B: the bytes of the file
    B-->>W: Report, or Invalid: 422 report_invalid
    W->>D: testcases::owned: the test case of the report, of the tenant
    D-->>W: yes, or no: 422 testcase_unknown
    W->>D: upload_believed: the retention periods of the settings row
    D-->>W: from now minus the longer period to now plus 10 minutes
    W->>D: store(Origin: tenant, trigger upload, server_id), the range
    alt the start is outside the range
        D-->>W: Refused: 422 report_invalid
    else a run with this id is stored already
        D-->>W: Duplicate
        W->>D: runs::find: the run among the runs of the tenant
        W-->>P: 200 RunUploaded when it is there, else 409 run_exists
    else a new run
        D->>D: ensure_month, the revision of the logic hash or a new one with origin run, every row in one transaction
        D-->>W: run id
        W-->>P: 201 RunUploaded
    end
```

_An upload. The report is read and checked before anything is written; the partitions of a month
are made only for a start inside the range, and the rows of the run are written in one
transaction or not at all._

One test needs the database (`cargo test -- --ignored alpha::api::runs::tests::an_uploaded_report_is_stored`): a
report of a test case that no tenant has, then of one of another tenant; a good report (trigger
`upload`, a new revision with origin `run`) and the same again (200); a second run that shares
the revision; starts before the retention and after now, and a longer retention that lets the old
one in; a cut file, no file and a test case file; and the id of a run of another tenant (409). The
body limit (413) and the reading of the server id were not tried: no test starts the web server.

## A second issuer of signed tokens

Studio signs its user in at an identity provider that speaks OpenID Connect, with the
authorisation code flow in the browser of the system, and sends the token of the provider to the
server. `alpha.identity_provider` of `config.json` names that provider. It is a second issuer next
to the key file of NetEye (`docs/api.md`, "JWT"), which stays as it is (`src/auth/issuer.rs`).

```json
"alpha": {
  "enabled": true,
  "identity_provider": {
    "issuer": "https://login.example.com/realms/alyvix",
    "jwks_url": "https://login.example.com/realms/alyvix/protocol/openid-connect/certs",
    "audience": "alyvix-studio",
    "mapping": {
      "role": {
        "admin": [["$.groups[?(@ == 'alyvix-admins')]"]],
        "editor": [["$.groups[?(@ == 'alyvix-editors')]"]],
        "viewer": [["$.groups[?(@ == 'alyvix-viewers')]"]]
      },
      "tenants": "$.alyvix_tenants"
    }
  }
}
```

- **`issuer`** is the `iss` of the tokens, letter for letter. **`audience`** is the `aud` they must
  name: the client of Alyvix at the provider. **`jwks_url`** is where the public keys are read
  (`jwks_uri` of the discovery document of the provider). It must start with `https://`; plain
  HTTP is taken only for a provider on the machine of the server.
- **`mapping`** says where the roles and the tenants are in the claims of these tokens, with the
  rules of `mapping.json`. It is apart from `mapping.json`, because the tokens of a provider do
  not have the claims of the tokens of NetEye.
- **Only `/alpha/v1` takes these tokens**, and only with the switch on, as for a personal access
  token.
- **What is checked:** the signature, made with a private key (RSA or elliptic curve; a token
  signed with a shared secret is refused), `iss`, `aud` and `exp`, which are all required. The
  clocks may differ by 60 seconds.
- **The keys of the provider change over time.** They are kept in memory and read again when they
  are an hour old, so a key that the provider removed stops being trusted, and when a token names
  a key (`kid`) that is not among them, which is how a new key arrives. The provider is asked at
  most once a minute, so tokens with invented key names do not make the server ask it at every
  request. When the provider does not answer, the keys it gave before are still used. A key of a
  kind that the server does not know is left out and does not hide the others. The answer of the
  provider is read up to 1 MiB, within 10 seconds, and a redirect is not followed.
- **When `identity_provider` cannot be used** (an address that is not HTTPS, a JSONPath that is
  not valid, no issuer or no audience), the log says so at the start of the web server and the
  tokens of the provider are 401.

```mermaid
sequenceDiagram
    participant A as api/middleware.rs: authenticate
    participant I as auth/issuer.rs: Issuer
    participant K as Keys in memory
    participant P as Identity provider (jwks_url)
    A->>I: verify(token), after the key file refused it
    I->>I: the header: a signature with a private key, and the name of the key (kid)
    I->>K: the key kid, when the keys are less than an hour old
    alt the key is not there, or the keys are old
        I->>P: GET jwks_url, at most once a minute
        P-->>I: the key set, or no answer: the keys of before are kept
        I->>K: the keys of the answer
    end
    K-->>I: the key, or nothing: the token is refused
    I->>I: signature, iss, aud, exp
    I-->>A: the claims, read with the mapping of the provider, or nothing: 401 unauthorized
```

_A token of the identity provider. The provider is asked only when a key is missing or the keys
are old; most requests are checked with the keys in memory._

A plain test (`auth::issuer`) starts a provider on the loopback address: a good token, another
issuer, another audience, an expired token, a shared secret, the key of somebody else, a new key
of the provider with and without the pause, and a provider that stops answering.

On Linux the job "Runner service" of the workflow Alpha tries a real provider
([tools/check_identity_provider.sh](../tools/check_identity_provider.sh)): Keycloak 26.8 in a
container, over HTTPS with a certificate of an authority that the machine trusts, and the two
realms of `tools/keycloak`. The routes of a tenant are asked with the ID tokens of its users, as
Studio sends them. An administrator reads and writes; a viewer of the tenant reads and is refused
when it writes; an editor of another tenant is refused; a token for another client of the realm,
a token of another realm with the same names and a token that ended more than a minute ago are
401; the routes of the previous versions do not take these tokens; after Keycloak gets a new
signing key, a token signed with it is taken without a restart. The roles and the groups are in
the ID token because the client has a mapper for each: Keycloak puts neither there by itself.
Other providers were not tried, and neither was the sign-in of a person in the browser.

## Personal access tokens

A personal access token is for a place with no identity provider and for automation, for example
a build pipeline that uploads its runs. It is sent like a signed token, `Authorization: Bearer
axp_...`. The prefix `axp_` tells the authentication which check to use
(`src/api/middleware.rs: authenticate`, `src/alpha/repositories/tokens.rs: verify`).

- **The token** is `axp_` and 64 hexadecimal digits: 256 random bits of the operating system. It
  is shown once, in the answer that makes it. The table `alpha.access_tokens` keeps its SHA-256
  only: the token is random, so a slow password hash would add nothing.
- **What it allows:** one role (`admin`, `editor`, `viewer` or `uploader`) for one tenant, or for
  every tenant (`tenant_id` is `null`). A token with the role `admin` is always for every tenant.
  The roles mean what they mean for a signed token (`docs/api.md`, "Who can do what"). An
  `uploader` may only send reports (`POST /alpha/v1/{tenant_name}/runs`): it reads nothing.
- **Only `/alpha/v1` takes it**, and only with the switch on. The other versions of the API keep
  their one way in, the signed token: there a personal access token is 401 like any text that is
  not a signed token.
- **It ends** at its expiry (1 to 366 days after it was made, 90 when the body does not say) or
  when it is revoked. A tenant that is deleted takes its tokens with it.
- **`last_used_at`** is written at most once a minute, so a token in use is not a write at each
  request.
- **Only a user who signed in manages tokens.** A request that comes with a personal access token
  cannot list, make or revoke tokens (403 `user_required`), so a token that leaked cannot make
  another one that outlives it. The user is named by the claim `user` of the signed token (the
  one of NetEye), or `preferred_username`, or `sub`; a signed token with none of them is refused
  in the same way.

| Route | Who | Does |
| --- | --- | --- |
| `GET /alpha/v1/super-admin/tokens` | administrator | The tokens of everybody, the newest first, in pages; revoked and expired ones too |
| `POST /alpha/v1/super-admin/tokens` | administrator | Makes a token: `name`, `role`, `tenant_id` (required; `null` is every tenant), `expires_in_days`. 201 with the token |
| `DELETE /alpha/v1/super-admin/tokens/{token_id}` | administrator | Revokes a token. 204, also when it was revoked before |
| `GET /alpha/v1/{tenant_name}/tokens` | viewer | The tokens that the user made for the tenant |
| `POST /alpha/v1/{tenant_name}/tokens` | viewer | Makes a token of the user for the tenant: `name`, `role`, `expires_in_days`. An editor or an administrator may ask for `editor`, `viewer` or `uploader`; a viewer for `viewer` only; nobody for `admin` (422 `role_not_allowed`) |
| `DELETE /alpha/v1/{tenant_name}/tokens/{token_id}` | viewer | Revokes a token that the user made for the tenant. A token of somebody else is 404 |

```mermaid
sequenceDiagram
    participant C as Client (Authorization: Bearer ...)
    participant A as api/middleware.rs: authenticate
    participant T as repositories/tokens.rs: verify
    participant D as PostgreSQL (alpha.access_tokens, tenants)
    participant R as Route (extractors of api/extract.rs)
    C->>A: request
    alt the token starts with axp_, the path is under /alpha/v1 and the switch is on
        A->>T: the token, now
        T->>D: the row with the SHA-256 of the token, not revoked, not expired
        D-->>T: role, tenant id, last_used_at, or nothing
        T->>D: the name of the tenant, and last_used_at = now when it is older than a minute
        T-->>A: TokenGrant (role, tenant), or nothing: 401 unauthorized
        A->>R: Principal::Token
    else a token of the key file
        A->>A: JwtVerifier::verify: signature and expiry
        A->>R: Principal::Claims (read through mapping.json)
    else any other token, with an identity provider in config.json and a path under /alpha/v1
        A->>A: Issuer::verify: the keys of the provider, iss, aud, exp
        A->>R: Principal::Claims (read through the mapping of the provider), or 401 unauthorized
    end
    R->>R: authorize_tenant, authorize_admin: the role and the tenant of the principal
    R-->>C: the answer, or 403 forbidden
```

_The ways in. After the authentication a route does not know which one was used: it asks the
principal for its roles and its tenants. Only the token routes ask for a user who signed in.
Without an identity provider, any other token gets the answer of the key file, as in the other
versions of the API._

One test needs the database (`cargo test -- --ignored alpha::api::tokens`): a token of every role,
what is not a token, the expiry, the revocation, the tokens of a user in a tenant and the ones of
another user, and the tokens of a deleted tenant. Plain tests check what each role of a token
allows (`src/auth/mod.rs`) and which paths take a personal access token
(`src/api/middleware.rs`). The authentication itself was not tried with a request: no test starts
the web server.

## Database: the schema `alpha`

The new test cases use the database of Alyvix 4 and a schema of their own. Tenants and
timeperiods are the tables of the public schema, so there is one place for tenants. Everything
else is in `alpha`, and `DROP SCHEMA alpha CASCADE` takes all of it away.

```mermaid
erDiagram
    tenants ||--o{ testcases : "tenant_id (restrict)"
    testcases ||--o{ testcase_revisions : "testcase_id (cascade)"
    testcase_revisions |o--o| testcases : "head_revision_id"
    testcases ||--o{ schedules : "testcase_id (cascade)"
    timeperiods |o--o{ schedules : "timeperiod_id (set null)"
    testcases ||--o| edit_leases : "testcase_id (cascade)"
    tenants |o--o{ access_tokens : "tenant_id, null for every tenant"
    tenants ||--o{ tenant_packages : "tenant_id (cascade)"
    tenants ||--o| tenant_parameters : "tenant_id (cascade)"
    tenants ||--o{ tenant_files : "tenant_id (cascade)"
    tenants ||--o{ runners : "tenant_id (restrict)"
    tenants ||--o{ blobs : "tenant_id (restrict)"
    blobs |o--o{ blobs : "base_blob_id (restrict)"
    testcases ||--o{ runs : "testcase_id"
    testcase_revisions ||--o{ runs : "revision_id"
    schedules |o--o{ runs : "schedule_id (set null)"
    runners |o--o{ runs : "runner_id (set null)"
    runs ||--o{ run_spans : "run_id, started_at (cascade)"
    run_spans ||--o{ run_span_metrics : "run_id, span_id, started_at (cascade)"
    run_spans ||--o{ run_span_screenshots : "run_id, span_id, started_at (cascade)"
    blobs ||--o{ run_span_screenshots : "blob_id (restrict)"
    runs ||--o{ run_values : "run_id, started_at (cascade)"
    runs ||--o{ run_artifacts : "run_id, started_at (cascade)"
    run_artifacts ||--o{ run_artifact_chunks : "artifact_id, started_at (cascade)"
```

_The tables of the schema `alpha` and what each one points to; `tenants` and `timeperiods` are the
tables of the public schema. The table `sync_state` (one row for a peer server and a tenant) is
left out: nothing uses it yet. The columns are in `migration/src/alpha/m0001_schema.sql`, and
`m0002_parameters_and_requirements.sql` adds `tenant_parameters` and the column `requirements` of
`testcase_revisions`, `m0003_tenant_files.sql` adds `tenant_files`,
`m0004_runner_of_one_tenant.sql` makes the tenant of a runner required,
`m0005_package_hashes.sql` gives a package of `tenant_packages` several hashes,
`m0006_runner_browser_sandbox.sql` adds the column `browser_sandbox` of `runners`, and
`m0007_way_of_a_run.sql` adds the artifact kind `flow`, `m0008_start_of_a_video.sql` adds the
column `start_offset_us` of `run_artifacts`, `m0009_whole_report_of_a_run.sql` adds the artifact
kind `log` and the columns `testcase_name`, `report_trigger` and `browser_headless` of `runs`,
which the [report file of a run](#the-report-file-of-a-run) needs, and
`m0010_videos_and_loop_keys.sql` adds the columns `number` and `file_name` of `run_artifacts`
(every video of a run, one row each) and `text_keys` of `run_spans`._

- **Made only with the switch on.** The orchestrator makes the schema and applies its migrations
  at its start (`alpha::db::migrate`), after the ones of the public schema. The web server waits
  until none is pending (`alpha::db::schema_is_current`).
- **A list of migrations of its own.** The migrations run in a transaction whose search path
  starts with `alpha`, so the table that remembers them is `alpha.seaql_migrations` and the one of
  the public schema never sees them. They have no way back: dropping the schema is the way back,
  and the next start makes it again.
- **The search path of every connection** is `"$user",public,alpha` (`db::SEARCH_PATH`). The
  ORM writes the name of an enum type without its schema, so the schema must be on the path; it
  is the last one, and PostgreSQL skips it while it does not exist. The names of the tables are
  always written with their schema.
- **Enum types.** A state is a PostgreSQL enum type with a Rust enum of the same values
  (`src/alpha/entities/enums.rs`), in snake case, as the report of a run writes them. A test
  compares every one with the database.
- **Hashes** are `bytea` columns of 32 bytes; the table refuses another length.
- **A deleted test case** keeps its row (`deleted_at`), so its old runs keep their definition, and
  its name is free again: the name is unique among the test cases of a tenant that are not
  deleted.

### The seven tables of the runs

`runs`, `run_spans`, `run_span_metrics`, `run_values`, `run_span_screenshots`, `run_artifacts` and
`run_artifact_chunks` are partitioned by month on `started_at`, in UTC. Every row holds the
`started_at` of its run, so the rows of a run are in the partitions of one month.

- **A partition has the name** `<table>_y<year>m<month>`, for example `alpha.run_spans_y2026m12`.
  The migrations make none. The code that stores a run asks for the month first
  (`partitions::ensure_month`, which does nothing when the partitions are there); a run whose
  month has no partition is refused by PostgreSQL.
- **Deleting one run** deletes its rows in the other six tables: the foreign keys cascade.
- **Dropping a month** (`partitions::drop_month`) drops seven tables in one transaction, with
  no row left behind and no `VACUUM FULL`. PostgreSQL does not drop a partition that rows of
  another table may point to, so each one is detached first, the tables that point to others
  before the ones they point to. A detach locks the whole table, so the seven tables are locked
  first, in the order in which a run is written, and the drop waits at most 5 seconds for them.
- **Pictures** are rows of `blobs`, stored once for each tenant. A month that is dropped leaves
  them; the sweep of the [retention](#retention) deletes the pictures that no run shows any more.
- **A metric has a name, not an enum value**: the runtime names them, and some names hold a name
  that the user chose (`mark.<name>`, `transfer_bytes.<resource type>`).

### Tests that need a database

The tests of `src/alpha/db.rs` make a database of their own on a PostgreSQL server, apply both
lists of migrations to it, and drop it at the end. They are not run by a plain `cargo test`:

```sh
ALYVIX_TEST_DATABASE_URL=postgres://postgres:<password>@127.0.0.1:5432/postgres cargo test -- --ignored alpha::
```

The user of the address must be allowed to create databases. Use a server for tests only: never
the address of a server that holds data.

### The routes over HTTP

One of these tests (`cargo test -- --ignored alpha::api::over_http`) starts the whole router of
the web server on a port of the loopback address, with a database of its own, a key file made for
the test and a small identity provider on another port. It asks the routes as a client does:

- Every route of a tenant answers 401 to a request with no token, and 403 `forbidden` to an
  editor of another tenant and to a personal access token that may only upload. The list of the
  routes in the test is compared with the count of the tenant operations of the OpenAPI document,
  so a new route that is not added to the test makes it fail.
- A viewer gets 403 on every route that changes something; an editor on the routes of an
  administrator, and an administrator on a tenant that does not exist, too. `/v6` answers the same
  callers with its 401 `{"result":"unauthorized"}`, byte for byte.
- Each item of the list of the test cases is the answer of the route of that test case.
- The errors 401, 403, 404, 405, 416 and 422 have the body of `/alpha/v1`, and the other versions
  keep their own.
- A report uploaded with a personal access token is read back: the run, the list with a time
  range, a measure, a screenshot with its tag (304 the second time), an artifact whole, with
  `Range`, and with `HEAD`.
- A personal access token and a token of the identity provider are refused outside `/alpha/v1`,
  and a revoked token is refused at the next request.
- A second test writes and reads the parameters of a tenant (a viewer reads, does not write, and
  does not see the names of the secrets), sends secret bodies that are not valid and checks that
  no answer quotes the value, stores, lists and deletes a file of the tenant (413 for a file over
  10 MiB, 422 for a file name that is a path or a device of Windows, an empty file or no file
  name, and no answer with the content), sets the allow list of a tenant as an administrator, and
  creates test cases that it refuses (`package_not_allowed`, `requirements_invalid`, with their
  `details`) and allows.

The orchestrator is not started: a route that needs it answers 500 with the code `internal_error`
and nothing of the inside of the server. What a request to a real orchestrator answers is not
covered by this test.

## The session with the process of a run

A run is a process of the runtime, `python -m alyvix session --stdio`, and the server is its host.
They speak the session protocol of the runtime: JSON-RPC 2.0 messages, each after a
`Content-Length` header. The protocol goes over a reader and a writer, whatever they are: the pipe
of a child on this machine, or the connection of a runner. The server reads a message of a run
up to 16 MiB (the protocol allows 64 MiB, for the editor): a run that sends a larger one ends as
failed.

```mermaid
sequenceDiagram
    participant S as Server (client.rs: Session)
    participant R as Runtime (alyvix session --stdio)
    S->>R: initialize (protocol version, host name)
    R-->>S: runtime version, platform, capabilities
    S->>R: load (path of the test case file in the folder of the run)
    R-->>S: the documents of the test case
    S->>R: run (RunOptions: arguments, secrets, files, report folder)
    R-->>S: run_id
    loop while the run goes on
        R-)S: events: span.started, span.finished, value.changed, log
    end
    R-)S: run.finished (RunFinished: exit, state, report_path)
    S->>R: shutdown
    R-->>S: null, then the process ends
```

_One run, as `Session::call` and `Session::next_event` see it. The secrets of the run travel only
in the `run` command, never on the command line or in the environment._

- **The process of a run is not trusted**: it executes the code of a user and drives a browser on
  pages nobody controls. `framing.rs` checks the limits of the protocol before it takes memory (a
  header line of 256 bytes, a body of 64 MiB), and `messages.rs` reads what the runtime sends into
  types: a value that is not of the protocol is an error, not a guess.
- **A session has no time limit of its own.** The code that owns the run bounds the whole run and
  kills the process when the time is over.

The tests with the real runtime are not run by a plain `cargo test`. They need the folder of the
Python executable of an environment where the runtime and its browser are installed:

```sh
ALYVIX_TEST_RUNTIME_HOME=/opt/alyvix-runtime/bin cargo test -- --ignored alpha::session alpha::runs
```

## The folder, the process and the report of a run

`src/alpha/runs/` holds what executes a run. **The server starts no run on its own machine**:
every run of the scheduler goes to a runner of its tenant, so no test case runs with the account
of the server. `local.rs` and `process/` are the parts that a runner uses on its machine (see
[Runners](#runners)); the session of the run is held by the server, and the runner copies its
bytes both ways. The tests of `local.rs` put the parts together on one machine, as the diagram
shows them.

```mermaid
flowchart TB
    request["Request: archive, arguments, secrets, files, time limit"]
    subgraph local ["local.rs"]
        folder["new folder run-&lt;id&gt;: testcase.alyvix, files, report, tmp, home"]
        converse["converse: Session over the pipes"]
        take["open_report: one plain file, size limit"]
        remove["remove_folder"]
    end
    subgraph process ["process/: Process"]
        spawn["spawn: clean environment, in a job object (Windows) or a process group (Linux)"]
        stop["end: wait, then kill the job or the group"]
    end
    runtime["python -I -m alyvix session --stdio, and its browser"]
    spool["spool: &lt;run_id&gt;.alyvix-report"]

    request -->|"bytes of the test case file and of the files of the run"| folder
    folder -->|"Spec: program, folder, environment, Limits"| spawn
    spawn -->|"starts inside the job or the group"| runtime
    spawn -->|"Pipes: stdin, stdout"| converse
    converse -->|"initialize, load, run, shutdown"| runtime
    runtime -->|"report file in the report folder"| take
    converse -->|"RunFinished, or a Failure"| stop
    stop -->|"every process of the run is dead"| take
    take -->|"copy"| spool
    take -->|"always, also after a failure"| remove
```

_The parts of one run. On a runner the pipes go to the connection of the run in place of
`converse`, and the report is sent over it. For the server the result is `Executed`
(`RunFinished`, path of the report in the spool) or a `Failure` with a stable code._

- **On Windows, the job object** (`process/windows.rs`) holds the runtime and everything it
  starts: the browser, its helpers. It has a limit of processes and of memory, and it kills all
  of them when its handle is closed, so a server that dies leaves no run behind. The process
  starts suspended and is put in the job before it executes anything.
- **On Linux, a process group** (`process/linux.rs`). The runtime leads a new group, and the end
  of the run kills the whole group, also after a normal end. Two things are weaker than on
  Windows, and are left to the container or to the service of the runner: a process that leaves
  the group on purpose (a new session) is not killed with the run, and nothing sets the
  processes and the memory of one run. When the runner dies, the runtime of a run in progress
  ends at the end of its input; what else the run started ends with the container or with the
  service.
- **Only three handles are inherited**: the pipes of standard input, output and error. Standard
  error is the technical log of the runtime; the server keeps its last 64 KiB for its own log.
- **The environment is written from nothing.** On Windows: the system folder, a `PATH` with the
  system folders only, and `TEMP`, `USERPROFILE`, `APPDATA` and `LOCALAPPDATA` inside the folder
  of the run. On Linux: a `PATH` with the system folders only, `HOME` and `TMPDIR` inside the
  folder of the run, and `LANG=C.UTF-8`. On both, the folder of the browsers and, on a runner,
  the folder of the Python packages (`ALYVIX_PACKAGES_DIR`). No variable of the server reaches
  the run. Python starts in isolated mode (`-I`), so the folder of the run is not a place where
  it looks for modules.
- **The time limit covers the whole run**, from the start of the process. After it, or after any
  error of the session, everything is killed at once (`run_time_limit`, `runtime_lost`). After a
  normal end the runtime has ten seconds to leave.
- **The report is untrusted input.** It is taken only when every process of the run is dead: the
  report folder must be a plain folder with one plain file under the size limit; a link is never
  followed. The file is copied to the spool for the code that stores runs.
- **The folder of the run is always removed**, with the profile and the temporary files of the
  browser.

| `Failure` | Code | When |
| --- | --- | --- |
| `Start` | `run_start_failed` | The folder or the process could not be made |
| `TimeLimit` | `run_time_limit` | The run did not end in time and was killed |
| `Refused` | the code of the runtime, for example `archive_invalid` | The runtime answered a command with an error |
| `Session` | `runtime_lost` | The runtime ended or sent something that is not of the protocol |
| `RunnerLost` | `runner_lost` | The connection with the runner ended during the run |
| `Refused` | `packages_unavailable` | The runner could not install the Python packages of the run: its package index cannot be reached, does not have them as built packages, or the installer could not start |
| `Refused` | `packages_hash_mismatch` | A package file from the package index of the runner does not have the SHA-256 of the allow list |
| `Refused` | `packages_time_limit` | The installation of the packages did not end within the time of the run, or in 30 minutes |
| `Refused` | `files_too_large` | The files of the file parameters of the run are more than 100 or take more than 64 MiB: two parameters named the same file (see [Files of a tenant](#files-of-a-tenant)) |
| `Report` | `report_invalid` | The report is not one plain file of a sane size |

### Where a run goes

`pool.rs` decides the place of a run: one connected runner of its tenant. A runner opens one
connection for each run it can execute at the same time, so an idle connection is a free slot of
that runner, and the pool gives the connection away with the slot. A runner with no connection
is no place.

```mermaid
flowchart TB
    need["Need: tenant, capabilities, location"]
    tenant{"Places with slots that serve the tenant, at the location if one is asked"}
    able{"Places that lack no capability (pool.rs: lacks)"}
    free{"Places with a free slot"}
    none["NoPlace: no_runner_available"]
    missing["NoPlace: capability_missing"]
    wait["Ok(None): the run waits"]
    slot["Slot: most free slots, then runner name"]

    need -->|"RunnerPool::take"| tenant
    tenant -->|"none"| none
    tenant -->|"some"| able
    able -->|"none"| missing
    able -->|"some"| free
    free -->|"none"| wait
    free -->|"some"| slot
```

_`RunnerPool::take`. A `Slot` gives its place back when it is dropped. The location of the slot is
stored with the run. `endpoint.rs: execute_on` executes a run on the connection of a slot._

- A runner serves one tenant only, the one it was created for.
- A run that names a location never goes elsewhere: when the places of that location are busy it
  waits.
- The seats of the license are not counted here: the scheduler does it.

## The scheduler

`src/alpha/scheduler.rs` decides when a run starts. It lives in the orchestrator and works in
passes: one at every tick, one as soon as a run ends, and one when "run now" is asked.

`orchestrator::run` starts it whenever `alpha.enabled` is true, together with the job that stores
the runs (see [From the scheduler to the database](#from-the-scheduler-to-the-database)). A tick
is 5 seconds. A run is killed after `alpha.run_time_limit_minutes` (default 30). Without
`alpha.runner.listen` no place exists, so a schedule that is due gets a failed run with the code
`no_runner_available`. The schedules are written by the routes of
[Schedules in the API](#schedules-in-the-api), and "run now" comes from the web server through
`POST /web/v1/alpha/run-now` of the internal endpoint.

```mermaid
flowchart TB
    due["repositories/schedules.rs: due (enabled, next_run_at reached)"]
    going{"The schedule has a run that waits or goes on"}
    period{"integrations/timeperiods.rs: evaluate_now"}
    definition{"repositories/schedules.rs: definition (test case of the tenant, not deleted, with a revision)"}
    skipped["Skipped: the schedule moves one interval on (advance)"]
    queue["Queue: the runs that wait (Wanted)"]
    now["Scheduler::run_now (trigger: manual)"]
    admit{"Scheduler::admit: packages.rs: check, with the allow list of the tenant"}
    seat{"Runs in progress < parallel_runs"}
    take{"RunnerPool::take, tenant with fewest runs first"}
    waits["The run stays in the queue"]
    run["endpoint.rs: execute_on, on the connection of the slot"]
    ended["Ended: sent to the code that stores runs"]

    due -->|"each schedule"| going
    going -->|"yes: logged"| skipped
    going -->|"no"| period
    period -->|"outside, or it cannot be read"| skipped
    period -->|"inside, or the schedule has none"| definition
    definition -->|"none: logged"| skipped
    definition -->|"found: then advance"| admit
    now -->|"definition found"| admit
    admit -->|"allowed: arguments and secret names set"| queue
    admit -->|"package_not_allowed: never started"| ended
    queue -->|"every pass"| seat
    seat -->|"no"| waits
    seat -->|"yes"| take
    take -->|"Ok(None): the places are busy"| waits
    take -->|"NoPlace: never started"| ended
    take -->|"Slot"| run
    run -->|"Executed or Failure"| ended
```

_One pass of `Scheduler::pass`: the schedules that are due go into the queue, then the queue
gives away the seats and the slots that are free._

- **A schedule** runs its test case every `interval_minutes`. `revision_id` empty means the head
  revision, as it is when the schedule is due. A schedule that never ran is due at once. Its next
  time is counted from the pass that took it, so a server that was down does not run what it
  missed.
- **One run for each schedule.** A schedule that is due while its run before waits or goes on is
  skipped, and the log says so. "Run now" is never skipped for that.
- **The timeperiod** is evaluated with the function of Alyvix 4, on the local clock of the server.
  Outside it nothing is queued. A schedule whose timeperiod was deleted runs always.
- **The license** is read through one function, `parallel_runs`:
  `min(slots, sessions_number - desktop sessions that hold a seat)`. The slots are the local ones
  plus the ones of the connected runners; the desktop sessions that hold a seat are the first
  `sessions_number` by id, also when idle. An invalid license gives zero. When the result is
  lower than the slots the log says so, once for each change.
- **The tenants take turns.** The next run to start is of the tenant with fewest runs in
  progress, then the one that waited longest. A run that waited more than a minute is written in
  the log.
- **A run that no place can ever take** (`no_runner_available`, `capability_missing`) leaves the
  queue at once and is sent on as failed. It is checked only when a seat is free, because asking
  the pool takes a connection.
- **The log says it once, not for every run** (`scheduler.rs: WithoutPlace`). Each of these runs
  has its row, with the code and a message that names the location and what is missing. The log
  gets one message when a test case, with the location that its runs ask for, begins to have no
  place, one when the reason changes, and one when a run of it gets a place again. The message
  is an error of the `log` table and a line on the standard error, which the journal of systemd
  or the log of a container keeps; when `log_level` is `off` the line is written all the same.
  As a Windows service the orchestrator has no standard error that anybody reads, so there the
  message goes to the Event Log too (source `AlyvixOrchestrator`). When the database does not
  answer, the row goes to the fallback log file, as every row. The scheduler keeps this state
  in memory: after a restart of the server the first run without a place says it again.
  The job "Runner service" of the workflow Alpha runs twice a test case that asks for a browser
  that the runner does not have, and reads the journal of systemd on Linux and the Application
  event log on Windows: both runs are stored as failed, and the message is there once.
- **"Run now"** (`Scheduler::run_now`) needs a test case of the tenant that asks, and takes an
  optional revision and location. At most 1000 runs wait at the same time, and at most 500 of
  one tenant, so that no tenant alone keeps the schedules of the others out: beyond that a
  "run now" answers 503 `queue_full`, and a schedule misses that run and says so in the log
  (a warning). The route
  `POST .../schedules/{schedule_id}/run-now` asks it with what its schedule runs.
- **Before a run enters the queue** (`Scheduler::admit`) it gets its arguments, the names of its
  secrets and the names of its files, and its packages are checked against the allow list of the
  tenant: see [Parameters and secrets of a tenant](#parameters-and-secrets-of-a-tenant),
  [Files of a tenant](#files-of-a-tenant) and [The package allow list](#the-package-allow-list). A
  refused run (`package_not_allowed`, `requirements_invalid`) is sent on as failed at once.
- The archive of the revision, the values of the secrets and the content of the files are read
  only when the run has its slot.

Four tests need the database (`cargo test -- --ignored alpha::scheduler` with
`ALYVIX_TEST_DATABASE_URL`). They play the runner by hand on the connections of the pool: a due
schedule, the timeperiod, a schedule whose run goes on, two seats for three runs of two tenants, a
location that no place has, "run now" for the test case of another tenant, a desktop session
that holds a seat, the arguments and the secrets that a run gets (and not the ones of another
tenant), a run refused for a package that only the list of another tenant has, and the file that
a run gets by the name in the schedule or by the name of the parameter (and not a file of another
tenant).

## Reading a report

A run ends with a report file (`.report.alyvix`, a ZIP archive). It comes from a runner or, later,
from an upload, so **it is untrusted input**. `src/alpha/ingest/report.rs: read` turns its bytes
into typed rows, or refuses the whole file. It does not touch the database: the next section
writes the rows. `read` unpacks, hashes and decodes pictures, so it is called on the blocking
pool.

The archive and the screenshot store are read with two crates of the Alyvix runtime,
`alyvix-format` and `alyvix-imgstore` (see "Building" in `README.md`).

```mermaid
flowchart TB
    bytes["Report file: bytes that are not trusted"]
    archive["alyvix_format: Archive::read (ZIP rules, size limits, known entry names)"]
    verify["Archive::verify (the hashes of the manifest are the ones of the test case inside)"]
    lines["run.json, spans.jsonl, values.jsonl, log.jsonl, flow.jsonl: typed with serde, unknown fields refused"]
    store["alyvix_imgstore: Store::open, every picture decoded once"]
    check["check: span tree, times, screenshot numbers, attributes"]
    definition["definition: the test case inside, written again as an archive of its own"]
    report["Report: manifest, run, spans with metrics, values, definition, frames, artifacts"]
    invalid["Invalid: a message about the file"]

    bytes -->|"read"| archive
    archive -->|"entries"| verify
    verify -->|"entries"| lines
    lines -->|"screenshots/run.axs"| store
    store -->|"frames"| check
    check -->|"testcase/ entries"| definition
    definition -->|"all parts"| report
    archive -->|"refused"| invalid
    verify -->|"refused"| invalid
    lines -->|"refused"| invalid
    store -->|"refused"| invalid
    check -->|"refused"| invalid
```

_`report.rs: read`, from the bytes of a file to a `Report`. Any step can refuse the file; nothing
of a refused file is kept._

- **Numbers never go negative and always fit their column**: a time or a count is read as an
  unsigned number and must fit `bigint`; a span number starts from 1 and must fit `integer`.
- **The span tree**: only the span of the run has no parent; every other span names a span that
  comes before it; no number is used twice. A span that was executed has its four times.
- **Attributes of a span**: a number becomes a metric (`Span::metrics`, for the table
  `run_span_metrics`), a text, a truth value or a null stays an attribute. Objects and lists are
  refused.
- **`item_ref`** (`Reference::item_ref`) is one text for the reference of a span: the graph, then
  `node/<id>` or `group/<id>`, then `detail/<name>`, for example `main/node/n2`. It is empty for
  the span of the run.
- **The log**: the lines of the console of the browser are kept as values of the kind `console`
  whose name is the level of the line, and the whole `log.jsonl` is kept as it is, as the
  artifact `log` (`application/x-ndjson`), so that the report file of the run can be given back.
- **Pictures**: every frame of `screenshots/run.axs` is decoded once, so a frame that cannot be
  shown is never stored. The identity of a frame (`Frame::sha256`) is the hash of its payload; for
  a delta frame the hash of its base comes first, because the same difference from another base is
  another picture.
- **Artifacts**: every video, the network log, the diagnostic trace and the log. The videos are
  the files that `videos` of `run.json` names (in reports of a runtime that writes it), and only
  those, each with its place in the list (`run_artifacts.number`, 0 for the first page), its name
  (`file_name`) and when it began (`start_offset_us`, microseconds from the start of the run on
  the clock of the machine), so that a viewer shows each video in step with the replay of the
  run. A name must be one that the runtime gives, `video.webm` or `video-<one or two
  digits>.webm`, so a report cannot name another entry or a path, and there are at most 111
  videos; a name given twice, or a video that `run.json` names and the report does not hold,
  refuses the report. Their bytes count against the limit of the whole report (64 MiB). A report
  without `videos` keeps `artifacts/video.webm` only, without a start.
- **Loop keys** are kept as texts (`run_spans.iteration`); a key that the report wrote as a text
  although it reads as a whole number, such as `"2"`, has its place in `text_keys`, so that the
  report file of the run gives it back as a text.
- **The way of the run** (`flow.jsonl`, in reports of a runtime that writes it): one line for
  each node that the flow reached, in the order they began, measured or not. Every line is
  read, and a line that is not such a step refuses the report; the lines are then stored as
  they are, as the artifact `flow` (`application/x-ndjson`). A viewer reads it to replay the
  run on the graph of its revision through every node: a branch, a loop, the start node. A
  run without it can be replayed through its measured nodes only.
- **Limits**: the ones of `alyvix_format::Limits` that the caller gives, and 200 000 lines for
  each of the four line files.

The tests read the report of the fixtures of the runtime repository
(`alyvix/spec/fixtures/archives/portal_login_timeout.report.alyvix`) and change one entry at a
time to break one rule at a time.

## Storing a run

`src/alpha/ingest/store.rs: store` writes a `Report` to the database: every row of the run in one
transaction, or none. The job of the next section calls it for each run that the scheduler sends
on.

```mermaid
sequenceDiagram
    participant C as Caller (the code that takes the runs of the scheduler)
    participant S as ingest/store.rs: store
    participant D as PostgreSQL (schema alpha)
    C->>S: Origin (tenant, trigger, schedule, server, runner, location), Assigned or none, Report, believed start
    S-->>C: Refused, when the start cannot be true or the run is not the one that was started
    S->>D: repositories/partitions.rs: ensure_month (the seven partitions of the month of the run)
    S->>D: BEGIN
    S->>D: testcases: the test case of the report, of the tenant of the run
    S->>D: testcase_revisions: the revision that was given, or the newest with the same logic_sha256, or a new one (origin: run)
    S->>D: runs: is the run id stored already
    S->>D: runs: the row of the run
    S->>D: blobs: each frame, ON CONFLICT (tenant_id, sha256) DO NOTHING, then its id
    S->>D: run_spans, run_span_metrics, run_values, run_span_screenshots
    S->>D: run_artifacts and run_artifact_chunks (pieces of 4 MiB)
    S->>D: COMMIT
    S-->>C: the id of the run
```

_`store`, from a report that was read to the committed rows. A refusal or an error after `BEGIN`
rolls everything back._

- **What the server knows wins over what the report says.** The tenant, the trigger, the schedule,
  the runner and the location of the row come from `Origin`, never from the report. The report
  gives the host name, the account of the run, the times and the results. What only the report
  file needs is kept beside them, so that the file can be given back: the name of the test case
  when it ran (`testcase_name`), the trigger that the report names (`report_trigger`: `manual`,
  `schedule` or `editor`) and whether the browser had no window (`browser_headless`).
- **A report cannot write into another tenant**: its test case must be a test case of the tenant
  of the run.
- **A run that this server started** (`Assigned`) must come back with the run id that the session
  named, the test case that was asked, and exactly the revision that was given (the same
  `content_sha256`). Anything else is refused.
- **Another run** (an upload, later) points to the newest revision of the test case with the
  same `logic_sha256`; when there is none, the test case inside the report is stored as a new
  revision with the origin `run`.
- **The start of the run is believed only inside a range that the caller gives.** The partitions
  of a month are made for what the report says, so a start outside the range is refused before
  any partition is made.
- **A run is stored once.** The key of `runs` holds the start too, so the run is first looked
  for by its id alone; the second time the answer is `Duplicate` and nothing changes.
- **Pictures are stored once for each tenant** (`blobs`, unique on `tenant_id` and `sha256`). A
  delta frame points to the row of its base.
- **The rows travel as JSON.** `repositories/runs.rs: insert` gives PostgreSQL one bound
  parameter for each statement, a JSON list, and `jsonb_populate_recordset` turns it into rows
  with the types of the columns of the table, 2000 rows at a time. Only the pieces of an artifact
  are bound as bytes.
- **A run without a report** (`store_failed`: it could not start, its runner was lost, its report
  was refused) gets a row with the exit `failed`, a stable code and a message for the user.

Two tests need the database (`cargo test -- --ignored alpha::ingest::store` with
`ALYVIX_TEST_DATABASE_URL`): the report of the fixtures stored, stored twice, stored as another
run with the same pictures and revision, with a metric and an artifact of two pieces; and the
refusals (another tenant, another run, another revision, a start outside the range), after which
no row is left.

## From the scheduler to the database

`src/alpha/ingest/mod.rs: run` is a job of the orchestrator. It takes the runs that leave the
scheduler (`Ended`) one at a time, so one report at a time is in memory, and gives each of them
its row.

```mermaid
flowchart TB
    ended["scheduler.rs: Ended (the run, its place, its start, its end)"]
    period{"The run is of a schedule, and now is outside its timeperiod"}
    nothing["Nothing is stored"]
    kind{"End"}
    file{"Executed: is there a report file in the spool"}
    read["report.rs: read, on the blocking pool"]
    store["store.rs: store (Assigned: test case, revision, run id of the session)"]
    failed["store.rs: store_failed (stable code, message for the user)"]
    delete["The report file is deleted from the spool"]
    answers{"Does the database answer (ping)"}
    wait["Wait 30 seconds and ask the database again"]
    kept["Logged; the report file stays in the spool"]

    ended -->|"schedule row, runner id by name"| period
    period -->|"yes"| nothing
    period -->|"no"| kind
    kind -->|"NoPlace, Refused or Failure: its code"| failed
    kind -->|"Executed"| file
    file -->|"no: the code of the runtime, or report_invalid"| failed
    file -->|"yes: the bytes"| read
    read -->|"Report"| store
    read -->|"Invalid: report_invalid"| failed
    store -->|"Refused: report_invalid"| failed
    store -->|"stored, or Duplicate"| delete
    failed -->|"row written"| delete
    nothing -->|"done"| delete
    store -->|"database error"| answers
    failed -->|"database error"| answers
    answers -->|"yes, first error: the run is tried again"| period
    answers -->|"yes, second error: the run is given up"| kept
    answers -->|"no"| wait
    wait -->|"it answers: the run is tried again"| period
    wait -->|"the server stops"| kept
```

_`ingest/mod.rs: take`, from a run that left the scheduler to its row. A report file stays in the
spool only when the database gives an error twice while it answers, or when the server stops
during an outage of the database._

- **The timeperiod is looked at a second time**, when the run ends: a scheduled run that ends
  outside the timeperiod of its schedule is not stored, a failed one too. "Run now" has no
  timeperiod. A schedule that was deleted while its run went on leaves a run without a schedule.
- **`Origin`** comes from the scheduler: tenant, trigger, schedule, the location of the place (or
  the one that was asked, for a run that never had a place) and the runner, looked for by its name
  in the registry. `server_id` and the host name of a failed run are the ones of the server.
- **A run of the scheduler is believed** when its report starts between the moment the run got
  its place and now, with 10 minutes more on both sides for a runner whose clock is not the one of
  the server.
- **A report that is refused** (`Invalid` of the reader, `Refused` of `store`, or a file that
  cannot be read) becomes a failed run with the code `report_invalid` and the reason as message.
  The file is deleted.
- **A run that ended without a report file** becomes a failed run with the code and the message
  that the runtime gave, or `report_invalid`.
- **An outage of the database loses no run.** After an error the job asks the database whether
  it answers (`ping`). While it does not, the run waits and the database is asked again every 30
  seconds; the runs that end in the meantime wait behind it, and the scheduler starts nothing
  new, because it cannot read the schedules. When the database answers, the run is tried again.
  The duration of a failed run is taken when the run reaches the job, not after the wait.
- **A run is given up** when the database answers and gives an error for it twice: an error of
  this kind would stop every run behind it. It is logged with the path of the report file, which
  stays in the spool; so does the report of a run that waits when the server stops. Nothing takes
  these files again: an editor can upload one (`POST /alpha/v1/{tenant_name}/runs`), and the run
  is then stored with the trigger `upload`.
- **When the server stops**, the run that is being stored is stored whole. The runs that were in
  progress are not stored: their runners see the closed connection and kill them.

Two tests need the database (`cargo test -- --ignored alpha::ingest::tests` with
`ALYVIX_TEST_DATABASE_URL`): eight runs leave a scheduler that is played by hand, and the test
looks at the seven rows, at the run that must have none, and at the empty spool; and a run of a
tenant that does not exist is given up with its file kept. A plain test gives a run to a database
address where nothing listens: the run waits until the stop of the server, and its file is kept.
A database that answers again after an outage was not tried.

## Publication of a stored run

After a run got its row, the orchestrator sends it to the channels of the tenant of the run: the
OpenTelemetry channels get a trace and a gauge for each measure, the NATS channels get version 2
of the line protocol. The channels are the ones of Alyvix 4 (`/super-admin/otel`,
`/super-admin/nats-influxdb`), with their credentials from the secrets store. The code is in
`src/alpha/publication.rs` (what is sent), `src/services/publication.rs: schedule_run` (when) and
`src/integrations/` (how: `nats.rs: publish_v2`, `otel.rs: send_metric`).

```mermaid
sequenceDiagram
    participant I as ingest/mod.rs: take
    participant P as MeasuresPublisher (services/publication.rs)
    participant D as PostgreSQL
    participant O as OpenTelemetry collector of a channel
    participant N as NATS server of a channel
    I->>D: store or store_failed, one transaction
    D-->>I: the id of the run that got its row
    I->>P: schedule_run(tenant, run id), a task of its own
    Note over I: the job goes on with the next run at once
    P->>D: the channels of the tenant, their credentials from the secrets store
    P->>D: StoredRun::read: the run, its spans and metrics, the names of the test case and of the tenant
    par each OpenTelemetry channel
        P->>O: the spans of the trace, sent by the batch processor of the channel to /v1/traces
        P->>O: the points of alyvix.measure.duration to /v1/metrics, at most 10 seconds
    and each NATS channel
        P->>N: line protocol version 2 on the subject of the channel with .v2, at most 20 seconds
    end
    Note over P: a channel that fails is logged once for the run, the whole publication ends within 60 seconds
```

_From a stored run to the channels of its tenant. The job that stores the runs only starts the
task; the reading of the database and every channel have their own time limit._

- **Which runs.** Every run that the orchestrator stores: scheduled runs and "run now", with or
  without a report. A run that could not start (no place, a package that is not allowed, a lost
  runner) has a row and no span: its trace is one span, marked as an error, with its
  `error_code`; it has no gauge point and no line, because it has no measure. A run that ended
  outside the timeperiod of its schedule has no row and is not published, and a report that was
  stored already is not published again. An uploaded run is not published (see
  [Uploading a report](#uploading-a-report)).
- **A task of its own for each run**, as the measures of Alyvix 4: the job that stores the runs
  never waits for a channel, so a collector that does not answer delays no run. The task ends
  within 60 seconds, so the tasks under way are at most the runs stored in the last minute. When
  the server stops, it waits for them at most 15 seconds after the last run is stored.
- **What a measure is.** A span with an item (`item_ref`): an event graph, a function call, a
  group, a node or a detail. The span of the run is not a measure, as in the measures of the API.
- **The name of the test case** is the one it has when the run is published, a few moments after
  the run.

### OpenTelemetry: the trace

One trace for each run. The root span is the run, named after the test case, from its start to
its end. Under it there is a span for each span of the run that was executed, with its real start
(the start of the run and `start_offset_us`), its end (the start and `wall_us`) and its real
parent. A span that was not executed has no times and is not in the trace. The root span has the
status error when the exit of the run is `failed`; a span has it when its status is `failed` or
`timed_out`, with `error_message` as the description of the status. `warning` and `critical` are
the attribute `status`.

| Attribute | Span | Value |
| --- | --- | --- |
| `testcase` | root | The name of the test case |
| `testcase_id` | root | The id of the test case, the same after a rename |
| `tenant` | root | The name of the tenant |
| `location` | root | The location of the run, when it has one |
| `run_id` | root | The id of the run |
| `run_path` | root | The run in the API, `/alpha/v1/{tenant_name}/runs/{run_id}`, without the address of the server: no setting holds it |
| `server_id`, `host` | root | The server that stored the run, and the machine that ran it |
| `trigger`, `exit`, `state` | root | `schedule` or `manual`; `ok`, `warning`, `critical` or `failed`; the Nagios state |
| `error_code` | root, measure | When there is one |
| `kind`, `item_ref`, `status` | measure | The kind of span, its item and its status |
| `iteration` | measure | The keys of the loops around it, the outermost first, joined with `/`; only inside a loop |
| `duration_us`, `wall_us`, `timing_source` | measure | The measure and the time on the wall |
| `warning_ms`, `critical_ms`, `timeout_ms` | measure | The limits that the measure has |
| `metric.<name>` | measure | Each metric of the span, for example `metric.ttfb`, or `metric.score.c1` for the score of a component of a step of vision: the name of the metric is kept as it is, dots included |

The resource of each signal is the one of the traces of Alyvix 4: `service.name`,
`service.version`, `host.name`, `deployment.environment` and `tenant_secret` of the channel.

### OpenTelemetry: the gauge

Traces and gauges go to the same collector. The endpoint of a channel is the address of the
collector: the traces go to `<endpoint>/v1/traces`, as for Alyvix 4, and the gauges to
`<endpoint>/v1/metrics`, OTLP over HTTP with protobuf.

| Metric | Unit | Value | Attributes |
| --- | --- | --- | --- |
| `alyvix.measure.duration` (gauge) | `ms` | `duration_us` / 1000 | `measure` (the name of the span), `item_ref`, `iteration` (only inside a loop), `testcase`, `testcase_id`, `tenant`, `location` (when the run has one), `status` |

There is one point for each measure that was executed; a measure that was not executed has no
duration and no point. The points of a run are sent at once, in one request, so a value is sent
once. **The time of a point is the start of its measure**, the same time as its line of the line
protocol and as the start of its span in the trace. The server makes the OTLP request itself
(`otel.rs: send_metric`) for this reason: a meter of the OpenTelemetry SDK gives every point the
time of the sending. Two runs that end together keep a point each.

### From a point in Grafana to its run

No signal holds a whole link to a run: the server does not know the address that its readers
use for it, and no setting holds one. The dashboard knows that address, so the dashboard builds
the link, from what the signals carry:

| From | Carries | A link built by the dashboard |
| --- | --- | --- |
| A point of `alyvix.measure.duration` | The labels `tenant` and `testcase_id`, and the time of the measure | The runs of that test case in the time range of the dashboard |
| The root span of a trace | `run_id` and `run_path` | The run itself |

For the gauge, a data link of the panel (panel editor, "Data links") with the address of the
server in front:

```text
https://alyvix.example.com/alpha/v1/${__field.labels.tenant}/runs?testcase_id=${__field.labels.testcase_id}&from=${__from:date:iso}&to=${__to:date:iso}
```

`${__field.labels.<name>}` is the label of the series of the point, and `${__from:date:iso}` and
`${__to:date:iso}` are the ends of the time range of the dashboard, written as the filters `from`
and `to` of [the list of the runs](#runs-in-the-api) read them. For a trace, a correlation of
the trace data source does the same with `${__span.tags.run_path}` after the address of the
server.

The link opens a route of the API, which asks for a token: a program follows it, and a person
follows it once a page shows a run. These links were written from the documentation of Grafana
and were not tried with a Grafana server.

### NATS: line protocol version 2

One line for each measure of the run, on the subject of the channel followed by `.v2` (for a
channel with the subject `alyvix`, the subject `alyvix.v2`), whatever `nats_influxdb_version` the
channel has. A consumer of version 1 subscribes to the subject of the channel and never gets
these lines; the measurement `alyvix_measure` keeps them apart too, because a line of version 1 is
named after its test case.

| Part | Key | Value |
| --- | --- | --- |
| Measurement | | `alyvix_measure` |
| Tag | `host` | The machine that ran the run |
| Tag | `item_ref` | The item of the measure, the same in every run |
| Tag | `iteration` | The loop keys joined with `/`; left out outside a loop |
| Tag | `kind` | `graph`, `function_call`, `group`, `node` or `detail` |
| Tag | `location` | The location of the run; left out when it has none |
| Tag | `measure` | The name of the measure in this run |
| Tag | `server_id` | The server that stored the run |
| Tag | `status` | `ok`, `warning`, `critical`, `failed`, `timed_out` or `not_executed` |
| Tag | `testcase`, `testcase_id` | The name and the id of the test case |
| Field | `duration_us`, `wall_us` | Integers; left out for a measure that was not executed |
| Field | `warning_ms`, `critical_ms`, `timeout_ms` | Floats, the limits that the measure has |
| Field | `metric.<name>` | Floats, the metrics of the span. A dot in a name, as in `metric.score.c1`, is written as it is: the line protocol escapes only commas, equal signs, spaces and backslashes |
| Field | `run_id` | A string, the id of the run. Every line has it, so a line of a measure that was not executed still has a field |
| Timestamp | | The start of the measure in nanoseconds; for a measure that was not executed, the start of the run |

The tags are written in the order of their keys. A tag without a value is left out, because the
line protocol has no empty tag. In tag values and field keys, commas, equal signs, spaces and
backslashes are escaped with a backslash, and a line break becomes an escaped space. The only
field that is a string is `run_id`, an id with no character to escape. A measure with the status
`not_executed` has its line with the status tag and without a duration, so its series shows the
run instead of a gap. An example, a node that timed out:

```text
alyvix_measure,host=monitor01,item_ref=main/node/n2,kind=node,location=rome,measure=open_login,server_id=server-1,status=timed_out,testcase=portal_login,testcase_id=019ae5c9-0000-7000-8000-000000000001 duration_us=10000000i,wall_us=10001000i,warning_ms=2000,critical_ms=4000,timeout_ms=10000,metric.ttfb=12.5,run_id="019ae5c9-11d0-7a44-8c3e-5b6c7d8e9f10" 1796286000312000000
```

### What is never sent

The arguments of the run (a secret is `***` there, other values are clear), the values of the run
(variables, outputs, texts read, console lines), the attributes of a span that are text (an
address, the text of a locator), the screenshots and the artifacts. What is sent is made of the
names, the numbers and the words of the server listed above; `error_message`, which the runtime
writes with the secrets masked, is the description of an error status.

### When a channel fails

- **OpenTelemetry, traces**: the batch processor of the channel sends them on its own thread. A
  request has a timeout of 10 seconds; one that fails is logged once for each batch (`Unable to
  send ... spans on OTEL channel`), and its spans are lost.
- **OpenTelemetry, gauges**: the request has a timeout of 10 seconds. A failure, or an answer
  that is not a success, is logged once for the run (`Unable to send the run ... on OTEL channel`).
- **NATS**: the connection and the flush have 10 seconds each, the whole sending 20. A failure is
  logged once for the run, and the connection is closed: the next run opens a new one.
- **Every case**: the other channels and the next runs go on, and nothing is sent again. The run
  stays in the database whatever happens to its publication.

### A renamed test case

The name of the test case is the tag `testcase` and the attribute `testcase`, so after a rename
the new points form a new series, as with any tag that changes. `testcase_id` is sent as well: a
dashboard that groups by `testcase_id` follows the test case through a rename. In the same way
`item_ref` follows a measure whose name changed.

### Tests

Plain tests (`cargo test alpha::publication`) build a run by hand and check the exact lines of
version 2 (tags, fields, escaping, a measure that was not executed, the timestamps, a run without
a location), the trace with an in-memory exporter (parents, times, error status, attributes,
nothing of the arguments or of the text attributes), the trace of a run without a report, the
points of the gauge with their times, and the path of the run for a tenant name with a space and a slash.
`cargo test integrations::nats` checks the subject of version 2, and that version 1 gives the
lines of before.

One test needs the database (`cargo test -- --ignored alpha::ingest::tests::a_stored_run` with
`ALYVIX_TEST_DATABASE_URL`): the tenant has two OpenTelemetry channels, one towards a small
collector on a port of the loopback address, the other towards a port that takes the connection
and never answers. The run of the report of the fixtures and a run without a place are stored
without waiting for the collectors, and the collector that answers gets the trace of both runs and
the gauge of the first.

Two checks send the lines to a real NATS server that asks every client for a certificate. An
ignored test (`cargo test -- --ignored integrations::nats::`, with the program `nats-server` on
the path) publishes lines of version 1 and of version 2 through the publisher of the channels and
reads them back from their subjects; the workflow Alpha runs it on Linux and on Windows. The check
of the container deployment ([docs/containers.md](containers.md), "What the workflow checks")
sends the lines of real runs through NATS to a Telegraf, which reads them as InfluxDB line
protocol.

## Retention

The runs of the new test cases, their pictures and the editing leases are deleted by
`src/alpha/retention.rs: pass`, a step of the cleaner of Alyvix 4 (`src/services/cleaner.rs`,
see `docs/data.md`), only with the switch on. It is a step of the cleaner and not a job of its
own, so it runs when the cleaner runs (when the orchestrator starts, every 20 minutes, and right
after a change of a retention period), with the same two settings of the settings row, and the
lock of the cleaner keeps two passes apart. It runs before the measures of Alyvix 4 are cleaned;
it logs each of its failures and gives none back, so neither part stops the other.

| Step | What is deleted | When |
| --- | --- | --- |
| Months | The seven partitions of a month, with every row in them (`partitions::drop_month`) | The month ended at least `DROP_MARGIN` (1 hour) before the oldest start that an upload may name: now minus the longer of the two periods |
| Runs | A run, and through the foreign keys its spans, metrics, values, screenshot links, artifacts and their chunks | A successful run that started more than `successful_retention_period` hours ago; a failed run that started more than `failed_retention_period` hours ago |
| Pictures | A row of `blobs` | No screenshot of a run shows it, it is not the base of another picture, and it was stored more than `BLOB_MARGIN` (1 hour) ago |
| Leases | A row of `edit_leases` | The lease has ended: nothing reads it any more |

- **Successful and failed.** The cleaner of Alyvix 4 tells them apart by `test_case_exit`
  (`true` or not). Here a run is successful when its exit is `ok`, `warning` or `critical`, and
  failed when it is `failed`: the same line that the publication draws, where only a `failed` run
  has the error status. A run that never started, lost its runner or had its report refused is
  stored with the exit `failed`, so it is a failed run.
- **The start counts, not the end.** A run expires by `started_at`, the column of the partitions
  and of the check of an upload, so a month, a run and an upload are measured on the same clock.
  A run is at most `alpha.run_time_limit_minutes` long.
- **Every tenant, the global settings.** As in Alyvix 4, the two periods are the ones of the
  settings row and hold for every tenant.
- **No run in progress.** The rows of a run are written when the run has ended, in one
  transaction, so nothing that the retention reads is a run in progress.
- **Batches.** Runs are deleted 500 by statement and pictures 1000 by statement, each batch in a
  transaction of its own that waits at most 5 seconds for a lock and runs at most 2 minutes. A
  large backlog is so many small transactions, and the batches go on until one is not full.
- **No `VACUUM FULL`.** A dropped month gives its space back at once; the space of deleted rows is
  used again after the autovacuum of PostgreSQL. (After a change of a retention period the cleaner
  of Alyvix 4 still ends with `VACUUM (FULL, ANALYZE)` of the whole database, and that includes
  the tables of `alpha`.)
- **A retention of zero or less.** The cleaner of Alyvix 4 deletes every row up to now with zero,
  and also rows of the future with a negative value. Here a negative value counts as zero, as for
  the check of an upload: every run that started before now is deleted, and every month but the
  one of now is dropped (and the month before it, in the first hour of a month). A retention so
  long that it reaches before 1970 deletes nothing and drops nothing.

**Months and uploads.** The month to keep (`first_kept_month`) is computed from the range of the
starts that an upload may name (`ingest::within_retention`, the function of `upload_believed`):
every month before it ended at least an hour before the oldest start that an upload may name. So
every run in it is expired, an upload can no longer name it, and an upload that was let in a
moment before is still stored into a month that stays. The month of now is never dropped. Two
cases are left, and both lose only runs that are expired anyway: when a retention period is made
shorter while a report is being stored, its month may go, and the store fails or its run goes
with the month; and a run of the scheduler that waited for the database longer than the retention
makes its month again (`ensure_month`), and the next pass deletes it. A drop locks the seven
tables in the order in which a run is written, so a run being stored waits instead of meeting
the drop in a deadlock.

**Pictures and the ingest.** The ingest writes the new pictures of a run and the links to them in
one transaction, so the sweep never sees a new picture without its links. A picture that the
tenant had already is the case left: the sweep could delete it between the moment the ingest finds
it and the moment it links it. So the ingest takes a shared lock on it (`FOR KEY SHARE`), the
sweep passes over the pictures that are locked (`FOR UPDATE SKIP LOCKED`), and when the sweep
deleted the picture just before the lock, the ingest stores it again. `BLOB_MARGIN` keeps every
picture of the last hour, for a writer that would store a picture and its link in two
transactions. The foreign keys to `blobs` refuse to delete a picture that is still linked, so a
batch that would break a link fails whole and the next pass tries again. A delta frame is newer
than its base, so the sweep goes from the newest picture to the oldest, and it makes another
round after a round that deleted something: the base of a deleted frame is found in the same
round or in the next one.

**What is never deleted.** The month of now; a run inside its retention; a picture that a kept
run shows, or the base of one, also through a chain of delta frames; a picture of the last hour
or one that the ingest holds; test cases, revisions and schedules. The personal access tokens
stay: the list of the tokens shows the expired and the revoked ones too. The runners stay with
the hash of their enrolment token: the row is the runner, the list of the runners shows the
revoked ones, and a used token is already refused by `enrol`. The files, the parameters and the allow
list of a tenant are not touched.

```mermaid
sequenceDiagram
    participant C as services/cleaner.rs: Cleaner::clean
    participant P as alpha/retention.rs: pass
    participant M as repositories/partitions.rs
    participant D as PostgreSQL
    C->>P: pass(db, now), with the switch on and the lock of the cleaner
    P->>D: the settings row
    D-->>P: successful_retention_period and failed_retention_period, or no answer: the pass ends
    P->>M: months, then drop_month for each month before first_kept_month
    M->>D: LOCK TABLE of the seven tables, DETACH and DROP of each partition
    loop until a batch is not full
        P->>D: EXPIRED_RUNS: up to 500 expired runs, the foreign keys take their rows
    end
    loop until a round deletes nothing
        P->>D: UNUSED_BLOBS: up to 1000 pictures, newest first, locked ones skipped
    end
    P->>D: delete the edit_leases that ended
    P-->>C: nothing: a step that fails is logged once and the next step goes on
    C->>D: the log rows and the measures of Alyvix 4, as before
```

_One pass of the retention. Each step stands alone: when one fails it is logged, and the pass
asks the database whether it answers; when it does not, the pass ends and the next pass of the
cleaner tries again. When something was deleted, one line of the log says how much._

### Tests

Plain tests (`cargo test alpha::retention`) check the month to keep against the range of an
upload (the end of a month exactly at the oldest start of an upload, one hour less, the month of
now, the first hour of a month, a negative and a very long retention) and the instant before which
a run is expired. `cargo test alpha::repositories::partitions` reads the month from the name of a
partition.

Four tests need the database (`cargo test -- --ignored alpha::retention` with
`ALYVIX_TEST_DATABASE_URL`):

- Successful runs (one of them `critical`) and failed runs on each side of their retention, in two
  tenants and two months: only the expired ones go, with their rows in the six other tables and
  the pictures that only they showed; the month that is partly expired stays. A retention longer
  than every run changes nothing, and a second pass changes nothing more.
- Four months: the two that are wholly expired are dropped, the one whose end is the oldest start
  of an upload stays for the hour of the margin and goes after it, and with a retention of zero
  every run goes and only the month of now stays.
- Pictures: one that nothing shows goes, of another tenant too; a chain of a key frame and two
  delta frames that a run shows stays whole, and the same chain that nothing shows goes whole; a
  picture of the last half hour stays; a picture locked as the ingest locks it stays until the
  lock ends. A second pass changes nothing.
- An ended lease goes and a living one stays.

Not tried: the ingest that stores a picture again because the sweep deleted it between its two
statements, and a drop of a month at the same moment as a run being stored; both depend on the
timing of two connections.

## Storage quota of a tenant

Each tenant has a limit on the disk space that it uses in the database, so that one tenant cannot
fill the disk and stop the server for every tenant. The limit is in MiB: the column
`tenants.storage_quota_mb` of the tenant, or when it is `NULL` the default of the server,
`server.tenant_storage_quota_mb` of `config.json` (51200, 50 GiB). 0, in either place, is no
limit. An administrator of the server reads and sets it:

| Route | Who | What |
| --- | --- | --- |
| `GET /alpha/v1/super-admin/tenants/{tenant_id}/storage` | administrator | `quota_mb` (the own value or `null`), `effective_quota_mb` (the one that applies), `used_bytes` |
| `PUT /alpha/v1/super-admin/tenants/{tenant_id}/storage` | administrator | Body `{"quota_mb": 102400}`: 0 to 1073741824 MiB, or `null` for the default of the server. The answer is the one of `GET` |

**What counts** (`src/repositories/storage.rs`): the archives of the revisions
(`testcase_revisions.size_bytes`), the files of the tenant (`tenant_files.size_bytes`), the pictures
of the runs (`blobs.size_bytes`, a column that the database computes from `data`, so the count
does not read the pictures), the artifacts of the runs (`run_artifacts.size_bytes`), and the
pictures of the measures of Alyvix 4 (the three picture columns of `performances_<testcase_id>`).
The other rows of a run (spans, values, metrics), the table `log` and the tenant folders on disk do
not count: the folders are written by the accounts of the agents, not by the server, and the quota
of the file system is the tool for them.

**The count** is kept in `tenants.storage_used_bytes`. Every write adds what it stores, in its own
transaction and as its last step (`storage::add`, which locks the row of the tenant until the
commit): a revision its archive, a file its size less the file it replaces, a stored run the
archive of a new revision, the pictures that the tenant did not have and its artifacts, the
measures of Alyvix 4 the length of their pictures as they were sent. The cleaner counts again from
the tables in every pass (`storage::count`), which takes away what the retention, the trim and the
deletions removed; for the measures it takes the size that PostgreSQL keeps for each picture
(`pg_column_size`, after its compression), so the count reads no picture.

**At the limit** (a limit above zero and `used >= limit`) the tenant stores nothing more of what counts:

| Write | What happens |
| --- | --- |
| A new test case, a saved revision, a file, an uploaded report | 422 `storage_full`, with the numbers and what to do: "This tenant has no room left on the server (51200 of 51200 MiB). The server removes its oldest runs to make room: try again in some minutes. If it happens again, an administrator of the server can raise the storage quota of the tenant." |
| A run of the scheduler with a report in the spool | The report is not read: the run is stored as failed with the code `storage_full` and a message of the same kind, and the report file is deleted |
| The measures of an agent of Alyvix 4 (`/agent/v1/performances/{testcase_id}`) | The measures are stored, because their rows do not count, but without their pictures (the three picture columns are `NULL`), and they are published as always. The agent does not send them again, so a refusal would lose them. The log has one warning for a tenant in each pass of the cleaner, not one for each request |

The check is made before the write (`storage::room`), not in its transaction: writes of one tenant
that run at the same moment may each pass it and go over the limit by their own size.

**The pass** (`src/services/storage.rs: pass`) is a step of the cleaner, after the retention of the
new test cases and of the measures of Alyvix 4, so it counts what they left. A tenant above 90 % of
its limit loses its oldest runs until it is at 90 %. One cut-off time is used for both stores: the
runs of the new test cases (`alpha.runs.started_at`, deleted in batches of 500 as the retention
deletes them; the foreign keys take the rest) and the runs of the measures of Alyvix 4 (every
measure of a run that has a measure before the cut-off). The cut-off keeps the newest part of the
time since the oldest run, in proportion to the room that the runs may take: with 100 bytes of runs
and room for 60, the newest 60 % of the time stays. When the bytes are not spread evenly, a second
and a third round in the same pass go on, and the next pass after them. The pictures that no run
shows any more are swept in the same pass, then every tenant is counted again. The archives of the
revisions and the files are never removed: when they alone are above 90 %, no run is removed and
the log says once in a pass that the tenant needs a higher quota.

```mermaid
sequenceDiagram
    participant C as services/cleaner.rs: Cleaner::clean
    participant S as services/storage.rs: pass
    participant Q as repositories/storage.rs
    participant R as alpha/retention.rs
    participant D as PostgreSQL
    C->>R: retention::pass (switch on), then the measures of Alyvix 4 by their retention
    C->>S: pass(db, alpha, server.tenant_storage_quota_mb, now)
    S->>Q: count: the bytes of each tenant from the tables
    Q->>D: SUM of size_bytes and of pg_column_size, UPDATE tenants.storage_used_bytes
    loop at most 3 rounds, while a round removed something
        Note over S: a tenant above 90 % of its limit, whose revisions and files are below it
        S->>D: when its oldest run started (alpha.runs and performances_*)
        S->>R: delete_runs_before(tenant, cut-off): batches of 500 runs
        S->>D: DELETE of its measures of the runs before the cut-off
        S->>R: sweep_blobs: the pictures that no run shows, older than one hour
        S->>Q: count again
    end
    S-->>C: nothing: a failure is logged, the cleaning of the logs goes on
```

_One pass of the storage quota. The count first, then the trim of the tenants near their limit,
the sweep of the pictures that the trimmed runs showed, and the count again. The info line of the
log says for each trimmed tenant how many runs and measures went and the cut-off._

With the switch `alpha.enabled` off only the measures of Alyvix 4 count, and the route that sets the
quota of a tenant is not there: `config.json` sets the limit.

### Limits

- A picture younger than one hour is never swept (the rule of `UNUSED_BLOBS`): the pictures of
  runs trimmed in their first hour go in a later pass.
- Writes of one tenant at the same moment can each pass the check and go over the limit by their
  own size; the next writes are refused.
- A deletion (a file, a test case) frees its room at the next pass of the cleaner, not at once.
  The count after a pass can miss a write that was being stored during the pass until the next
  pass.
- The measures of a test case of Alyvix 4 without a tenant count for no tenant.
- The tenant folders on disk and the table `log` are not part of the quota.

### Tests

`cargo test repositories::storage services::storage` checks the quota that applies (own, default,
0) and the cut-off. With the database (`cargo test -- --ignored storage`, and the test of the spool
in `alpha::ingest`):

- Each write adds what it stores (a test case, a new revision, the same content again, a file and a
  smaller one in its place, a report with its revision, pictures and log, measures of Alyvix 4),
  and the pass counts the same bytes from the tables; a count that went wrong is set right.
- A tenant at 2 MB of runs and measures with a quota of 1 MiB (the default of the server) keeps its
  four newest runs and its newer measures, its pictures of the runs that went are swept in the same
  pass, and it ends below 90 %; a tenant with a quota of its own and one with 0 lose nothing; a
  second pass removes nothing.
- A tenant whose revisions alone are above its quota loses no run, and its measures of Alyvix 4
  are stored without their pictures; without the schema only the measures count.
- A run of the spool of a tenant without room is stored as failed with `storage_full` and the
  numbers, nothing of its report is stored and the file is deleted.
- Over HTTP (`alpha::api::over_http`): only an administrator reads and sets the quota, a wrong
  quota is 422, an unknown tenant 404; at the limit a new test case, a revision, a file and an
  upload are refused with `storage_full` and the numbers; with 0 the upload is stored.

## Runners

A runner is this executable in a third role, `alyvix-server --runner`: a place outside the server
that executes runs and nothing else. It holds the runtime, the certificate of the internal
authority of the server, and its own key and client certificate. It holds no database address, no
secrets store and no token of the API. A runner always dials out: it has no listening port.
The image `alyvix-runner`, its enrolment in Compose and the Helm chart are in
[docs/containers.md](containers.md).

```mermaid
sequenceDiagram
    participant A as Administrator
    participant F as runners.json (configuration folder)
    participant D as Declarations (declared.rs)
    participant O as Orchestrator (endpoint.rs: Endpoint)
    participant R as Runner (runner.rs)
    participant C as Runtime (alyvix session --stdio)
    A->>R: alyvix-server --new-runner-token (token file), ca.crt, runner.json
    A->>F: name, tenant, location, slots, token_sha256
    D->>F: read at the start and every 15 seconds (Declarations::pass)
    D->>D: rows of alpha.runners made to match (repositories/runners.rs: declare, new_token, restore, revoke)
    D->>O: Endpoint::accept (the declared runners, with their tenants)
    R->>O: TLS 1.3 without a certificate: enrol (token, certificate request)
    O-->>R: enrolled (client certificate, 30 days), or refused enrolment_waiting while the tenant does not exist
    loop one connection for each slot
        R->>O: TLS 1.3 with the client certificate: hello (versions, capabilities, browser_sandbox)
        O-->>R: welcome (name, slots, heartbeat)
        loop each package list that the enabled schedules of the tenant need now
            O->>R: prepare (packages with name, version, hashes)
            R->>R: installs the list, or finds it installed
            R-->>O: prepared (null, or the code of a run that would fail)
        end
        loop while idle
            O->>R: ping
            R-->>O: pong (with a certificate request when the certificate is near its end)
        end
        O->>R: start (time limit, Python packages with their hashes, file names and sizes), then the test case file and the files
        R->>R: installs the packages when the run has some that are not installed yet
        R->>C: new folder with the files, starts the runtime in it
        R-->>O: started
        O->>C: the session of the run, relayed by the runner (initialize, load, run, shutdown)
        C-->>O: answers and events, relayed by the runner
        R-->>O: runner.ended (timed out or not, size of the report)
        O->>R: send_report
        R-->>O: the report file, then the connection is closed
    end
```

_From the token to the report of a run. The administrator declares the runner in a file of the
server; nothing in the API makes it. The messages around the session are in `runs/wire.rs`;
the session itself is the one of the section above, spoken by `run.rs: converse`. No heartbeat travels while the lists are prepared: the connection takes no run
until the last `prepared`._

The messages have a version (`wire.rs: PROTOCOL_VERSION`), which `enrol` and `hello` say. The
orchestrator refuses a runner of another version (`protocol_version`), so a runner and its server
are upgraded together. Version 2 added the files of a run after the test case file: a runner of
version 1 would have read them as bytes of the session. Version 3 gives each package of `start`
every hash of the allow list (`hashes` in the place of `sha256`), which a runner of version 2
cannot read. Version 4 adds `prepare` and `prepared`, and `browser_sandbox` in `hello`.

| Message | From | Holds |
| --- | --- | --- |
| `enrol` | runner | protocol version, the token of its token file, certificate request |
| `enrolled` | orchestrator | client certificate and its end |
| `refused` | orchestrator | code and message, then the connection is closed. To `enrol`, the code `enrolment_waiting` says to try again later (`runners.json` does not declare the token yet, the server has read no valid `runners.json` yet, or the tenant of the runner does not exist): the runner waits, at most 30 seconds, and enrols again. Every other code ends the runner |
| `hello` | runner | protocol version, versions of the executable and of the runtime, platform, capabilities (with `browser:<engine>` for each installed browser engine), `browser_sandbox` (`true`, `false`, or `null` when the browser does not start or there is no runtime) |
| `welcome` | orchestrator | name, slots, heartbeat |
| `prepare` | orchestrator | one package list: name, version and hashes of each package, as in `start` |
| `prepared` | runner | `code`: `null` when the list is installed, else `packages_unavailable`, `packages_hash_mismatch` or `packages_time_limit` |
| `ping` / `pong` | orchestrator / runner | a heartbeat; `pong` may hold a certificate request |
| `renewed` | orchestrator | the new client certificate |
| `start` | orchestrator | time limit, sizes, packages and file headers of a run; the files follow |
| `started` / `failed` | runner | the run started, or could not (code and message) |
| `send_report` | orchestrator | asks for the report file, which follows |

A message has a size limit for each direction (`wire.rs: Message`). A message of a runner is at
most 256 KiB: the orchestrator reads `enrol` before it knows who sent it. A message of the
orchestrator is at most 16 MiB: the largest `start`, with 500 packages of 256 hashes and 100
files, is under 9 MiB, and a runner reads only from the server that it verified.

### The declared runners

The runner endpoint accepts only the runners of `runners.json`, a file of the configuration
folder next to `config.json` (`Paths::runners_file`). Only the Administrators or root can change
it; the orchestrator gives the web server read access at every start, as to `config.json`. The
web server writes the table `alpha.runners`, so the table is not what decides: the declared list
in the memory of the orchestrator is.

```json
{
  "runners": [
    { "name": "rome-1", "tenant": "rome", "location": "rome", "slots": 2, "token_sha256": "<64 hexadecimal characters>" }
  ]
}
```

`declared.rs: read` checks the file when it is read: unknown keys are refused, `name` and
`location` have 1 to 64 letters, digits, `.`, `_` or `-` (they are written in logs, in the
start-up report and in the tags of the telemetry), `location` is `default` and `slots` is 1 when
they are missing, `slots` is 1 to 64, `tenant` is the name of a tenant and not empty,
`token_sha256` is 64 hexadecimal characters, and a name and a `token_sha256` come once (with one
token for two runners, the runner of one tenant could enrol as the other). A file that breaks a rule is
refused whole, and the message names the entry (`runner 2 ("rome-1")`). A missing file declares
no runner.

`Declarations` (only with `alpha.enabled` and `alpha.runner.listen`) reads the file when the
orchestrator starts, before the endpoint takes callers, and then every 15 seconds. A file that is
not valid is written in the log once, and the last valid list stays; before a first valid list the
endpoint accepts no runner. Each pass makes the table match the list, and logs each change once:

| The table has | The pass does |
| --- | --- |
| No tenant with the name of the entry | Nothing in the table. The runner is not accepted, and waits; a warning says so |
| No row with the name | A row for the tenant, with the hash of the token (`declare`) |
| A row with the name for another tenant | Nothing: the row is not accepted, and an error says so. A key never passes from one tenant to another |
| A row whose hash is not the declared one | The new hash, as unused, and the row is no longer revoked (`new_token`). Its certificate keeps working: a runner that lost its state folder enrols again with the new token |
| A revoked row with the declared hash and a certificate | The row is no longer revoked (`restore`): a runner declared again connects with its certificate |
| A revoked row with the declared hash and no certificate | Nothing: it stays revoked, and a warning says to make a new token. So a `DELETE` holds until the administrator gives a new token |
| A row whose location or slots differ | The new values (`change`), and its connections are closed |
| A row that is not revoked and whose name is not declared | The row is revoked (`revoke`), it keeps its certificate, and its connections are closed. The log says how to bring it back |

Then the pass gives the endpoint the declared list with the tenant of each name
(`Endpoint::accept`) and closes the connections of the runners that changed or are no longer
accepted (`Endpoint::disconnect`). The endpoint decides by that list alone:

- **An enrolment** needs a token whose SHA-256 is declared, for a tenant that exists; then the row
  of that name and tenant, with that hash, unused and not revoked, is signed
  (`repositories/runners.rs: enrol`). A token that is not declared yet, or whose runner waits for its
  tenant, gets `enrolment_waiting`; a used token gets `enrolment_refused`.
- **A connection with a certificate** needs a row with that fingerprint, not revoked, with a
  declared name, and whose `tenant_id` is the tenant of the declaration (`Endpoint::accepts`, at
  `hello`, when a connection becomes a slot, and at every heartbeat). The tenant of the place in
  the pool is the one of the declaration.

**A runner serves one tenant, and nothing gives it another one**: the code of a run can read the
key of the runner (see "Limits and open items" of `SECURITY.md`), so a key must never pass from a
tenant to another. A machine that changes tenant is declared again under a new name, with a new
token and an empty state folder, which gives it a new key. No runner serves every tenant.

### The registry in the API

Administrators only (`src/alpha/api/runners.rs`). An unknown runner is 404; the errors have the
body of [Errors of `/alpha/v1`](#errors-of-alphav1). The API makes and changes no runner: that is
`runners.json`.

| Route | Does |
| --- | --- |
| `GET /alpha/v1/super-admin/runners` | Every runner, revoked ones too, by name: id, name, `tenant_id`, location, slots, `enrolled`, `certificate_expires_at`, the versions, capabilities and `browser_sandbox` it said at its last connection, `last_seen_at`, `revoked_at`, and `open_connections` now (`null` when the orchestrator could not be asked). Never a token or a hash. |
| `DELETE /alpha/v1/super-admin/runners/{runner_id}` | Revokes the runner, forgets its certificate and marks its token as used (`retire`), then closes its open connections; the answer has the same fields of the runner, without `open_connections`. While it stays in `runners.json` it comes back only with a new token there. Sent again, it closes the connections again. |

**Closing the connections.** The registry is changed first. Then the web server asks the
orchestrator, through the internal endpoint, to close the connections of the runner
(`POST /web/v1/alpha/runners/{id}/disconnect`, `Endpoint::disconnect`). A revoked runner is then
refused at its next connection. **A run in progress on the runner ends too**, as `runner_lost`.
A change of `runners.json` closes the connections from the orchestrator itself, the same way.

```mermaid
sequenceDiagram
    participant A as Administrator
    participant W as Web server (api/runners.rs: revoke_runner)
    participant D as Database (alpha.runners)
    participant O as Orchestrator (orchestrator/endpoint.rs: disconnect_runner)
    participant E as Runner endpoint (runs/endpoint.rs: Endpoint)
    participant R as Runner
    A->>W: DELETE /alpha/v1/super-admin/runners/{runner_id}
    W->>D: repositories/runners.rs: retire (revoked_at, token used, no certificate)
    W->>O: OrchestratorClient::disconnect_runner, loopback HTTPS
    O->>E: Endpoint::disconnect(runner_id)
    E-xR: the token of the runner is cancelled: every connection closes, a run in progress ends as runner_lost
    O-->>W: success
    W-->>A: RunnerChanged (connections_closed: true)
    R->>E: dials again with its certificate
    E->>D: repositories/runners.rs: with_certificate finds no runner that is not revoked
    E-xR: closed, nothing is read
```

_Revoking a runner, from the route to the closed connection. A change of `runners.json` closes the
connections from `Declarations::pass` with the same `Endpoint::disconnect`; a changed runner is
then found again at its next connection and gets the new values in `welcome`._

When the orchestrator cannot be reached, the revocation still holds: the answer is 200
with `connections_closed: false` and a `warning` that says to send the request again or to restart
the orchestrator. The details are in the log of the web server.

The message is not the only guard. The endpoint reads the registry again when a connection
becomes a slot, and at every heartbeat of an idle connection (`Endpoint::registered`): a revoked
runner, one that the declared list no longer accepts, or one whose tenant, location or slots
changed, loses its idle connections within one
heartbeat even when the message was lost. Only a run that was in progress at that moment goes on
to its end, and its connection closes after it.

### What the endpoint lets in

The runner endpoint is the only listener of the new test cases that other machines reach. It is
off while `alpha.runner.listen` is empty.

```mermaid
flowchart TB
    caller["A caller dials alpha.runner.listen"]
    handshake{"TLS 1.3 handshake"}
    certificate{"Client certificate?"}
    registry{"Fingerprint in alpha.runners, not revoked, declared name and tenant"}
    enrol["One message is read: enrol with a token"]
    declared{"SHA-256 of the token in the declared list, tenant exists"}
    hello{"hello: same protocol version, a slot of the runner left"}
    closed["Closed, nothing is read"]
    refused["refused (code and message), closed"]
    signed["enrolled: the certificate, closed"]
    prepare["welcome, then prepare and prepared for each package list: the slot is reserved, no run"]
    idle["A free slot of the RunnerPool, with a heartbeat"]

    caller --> handshake
    handshake -->|"a certificate of another authority, or an older TLS"| closed
    handshake -->|"passed"| certificate
    certificate -->|"none"| enrol
    certificate -->|"of the internal authority"| registry
    waiting["refused enrolment_waiting: the runner tries again"]
    enrol --> declared
    declared -->|"no valid runners.json yet, or the tenant does not exist"| waiting
    declared -->|"not declared"| refused
    declared -->|"declared: the row of that name and tenant"| row{"Row unused and not revoked"}
    row -->|"no: used, or revoked"| refused
    row -->|"yes: the token is used up, then the request is signed"| signed
    registry -->|"unknown, revoked, or not declared for its tenant"| closed
    registry -->|"known"| hello
    hello -->|"no"| refused
    hello -->|"yes: RunnerPool::reserve"| prepare
    prepare -->|"no answer in time, or revoked"| closed
    prepare -->|"every list answered: Reserved::ready"| idle
```

_`Endpoint::serve`, `Endpoint::caller` and `Endpoint::prepare`. Everything up to `hello` must
happen in ten seconds, and at most 64 callers can be in that part at the same time, 16 of
them from one address.
The preparation has no such limit: each list may take the time limit of an installation (31
minutes) and ten seconds more._

- **A runner is known by the fingerprint of its certificate**, which the registry keeps. The name
  in the certificate (`alyvix-runner-<id>`) is for people. The tenant of a runner is a column of
  the registry, not a part of the certificate.
- **Only the public key of a certificate request is used**, after the check that the runner holds
  the private half. The name, the life time and the allowed use of the certificate are decided by
  the orchestrator (`pki.rs: InternalCa::sign_runner`). The certificate is a client certificate:
  a runner cannot stand in for the orchestrator.
- **The runner knows the orchestrator** by the certificate of the internal authority and the fixed
  name `alyvix-orchestrator`, whatever address it dials.
- **A token works once.** It is stored as a hash, lasts one hour, and is used up before the
  certificate is made.
- **Renewal.** When its certificate has less than ten days left, the runner asks a new one with
  the answer to a heartbeat. The registry keeps the new fingerprint next to the old one, and the
  old certificate works until the runner connects with the new one: an answer that got lost does
  not lock the runner out.
- **Revoking** a runner (`repositories/runners.rs: revoke`, then `Endpoint::disconnect`) closes its
  connections at once, also during a run, and its certificate is refused from then on (see
  [The registry in the API](#the-registry-in-the-api)).
- **A runner cannot give itself work.** It may keep as many connections as its slots in the
  registry. What it sends while it has no run ends the connection. During a run only the session
  of that run is read: a result for another run id is refused (`report_invalid`), and a report
  larger than the limit is not asked for.
- **Two timers.** The runner kills a run at its time limit and says so (`run_time_limit`). The
  orchestrator has a second timer, thirty seconds later, for a runner that does not answer
  (`runner_lost`): no bytes travel while a run waits, so a runner whose machine is gone is noticed
  only then.
- **A runner that goes away during a run** gives a run that failed with `runner_lost`. The run is
  not repeated.
- **The state of the browser sandbox.** A runner checks once, when it starts, whether the browser
  of the test cases starts with its sandbox (`alyvix browsers check`), and says it in every
  `hello`. The orchestrator stores it in `runners.browser_sandbox` with the versions, and writes a
  warning when a runner says `false`: its runs start the browser without the sandbox, so a page
  that takes the browser over reaches the account of the runner. For a container this means a
  missing system call filter (see
  [docs/containers.md](containers.md#the-browser-sandbox-and-the-system-call-filter)). On Linux
  with `kernel.apparmor_restrict_unprivileged_userns` = 1 it means a browser without an AppArmor
  profile that allows user namespaces: the warning of the runner then names that setting
  (`runner.rs: no_sandbox_remedy`), and the profile is
  [apparmor.d/alyvix-browsers](../packaging/linux/apparmor.d/alyvix-browsers).
- **The callers that are turned away are counted.** A caller that fails the TLS handshake, has a
  certificate that no runner has, uses a wrong token or opens too many connections is a line of
  the log at the level `debug` only, so that many callers cannot fill the log. At the default
  level `error` the log gets one line every ten minutes in which a caller was turned away, with
  their count (`Endpoint::refusals_summary`): `The runner endpoint turned away 42 callers in the
  last 10 minutes.`

### On the machine of the runner

`runner.rs` uses `local.rs` for the folder, the process and the report (`start`, `open_report`,
`remove_folder`), and copies the bytes of the session both ways
instead of speaking it. The files of a run come after the test case file; the runner checks
their count and sizes against the limits of a run before it reads them (at most 100, each at most
10 MiB, 64 MiB together), and ends the connection otherwise, as for a test case file that is too
large (see [Files of a tenant](#files-of-a-tenant)). When it starts it removes the folders of runs
that a runner which was stopped left behind, and runs `python -I -m alyvix browsers check` once
in a folder like the one of a run, with its environment and its limits (`runner.rs:
check_browser`): exit code 0 says that the browser starts with its sandbox, 3 that it starts only
without it, 1 that it does not start. For 3 and 1 the runner writes a warning, and `hello` says
`false` or `null`. Then it runs `python -I -m alyvix browsers installed <engine>` the same way for
`chromium`, `firefox` and `webkit` (`runner.rs: installed_engines`, at most 90 seconds each): exit
code 0 says that the engine is installed, 1 that it is not. `hello` states `browser`, `network`,
`filesystem` and `browser:<engine>` for each installed engine. When one answer is anything else,
or does not come in time, the runner writes a warning and states no engine, so the orchestrator
does not count it as lacking one. A runner without the runtime asks nothing. The role runs on
Windows and on Linux, as the process of a run.

Its settings are the file `runner.json` of the configuration folder, and variables
`ALYVIX_RUNNER_<KEY>` over it (for example `ALYVIX_RUNNER_ORCHESTRATOR`):

| Key | Default | Meaning |
| --- | --- | --- |
| `orchestrator` | required | The runner endpoint of the server, `host:port` |
| `authority_file` | required | The certificate of the internal authority of the server (`certs/internal/ca.crt` of the server), copied to the runner |
| `token_file` | none | The file with the enrolment token, made by `alyvix-server --new-runner-token`. It is read only while the runner has no certificate |
| `state_dir` | required | Where the runner keeps its key and certificate (`identity.json`), and the Python packages of the test cases (`packages`). Only the account of the runner may read it |
| `runtime_home` | required | Folder of the Python executable of the runtime |
| `browsers` | required | Folder of the browsers of the runtime |
| `work_dir` | required | Where the folder of each run is made. Nothing else is kept there |
| `max_processes` | 200 | Processes of one run at the same time |
| `max_memory_mb` | 2048 | Memory of all the processes of one run |
| `max_report_mb` | 64 | A larger report is not sent |

If the state folder is lost, the runner is enrolled again with a new token: a new token file and
its new `token_sha256` in `runners.json`.

The runner image has these settings in its own `runner.json`, and takes only
`ALYVIX_RUNNER_ORCHESTRATOR` from the environment (see
[docs/containers.md](containers.md#configuration)).

### A runner on a host

On a machine that is not a container, a runner is a service that starts with the machine:
`AlyvixRunner` on Windows, `alyvix-runner.service` on Linux. The runner starts the programs of the
folder that its settings name (`runtime_home`), so **it never runs as LocalSystem or root**, and
only an administrator can change `runner.json`. The orchestrator of the server is not involved:
it never starts a program from a path that a configuration value chooses.

```mermaid
flowchart LR
    admin["Administrator / root"]
    subgraph windows ["Windows"]
        scm["Service Control Manager"]
        wrunner["Runner role: service/windows.rs run_runner<br/>NT SERVICE\AlyvixRunner, only SeChangeNotifyPrivilege"]
        wsettings["%ProgramData%\Alyvix\runner.json<br/>changed only by Administrators and SYSTEM"]
        wfolders["state_dir, work_dir, logs\runner<br/>AlyvixRunner, Administrators, SYSTEM"]
        wruntime["python of runtime_home: browsers check,<br/>package installer, runs (job object)"]
    end
    subgraph linux ["Linux"]
        systemd["systemd: alyvix-runner.service"]
        lrunner["Runner role: alyvix-server --runner<br/>user alyvix-runner, no capability, NoNewPrivileges"]
        lsettings["/etc/alyvix/runner.json<br/>root"]
        lfolders["/var/lib/alyvix-runner<br/>alyvix-runner 0700, the only writable folder"]
        lruntime["python of runtime_home: browsers check,<br/>package installer, runs (process group)"]
    end
    admin -->|"--install-runner-service: checks runner.json, protects the folders, registers the service"| scm
    admin -->|"systemctl enable --now alyvix-runner"| systemd
    scm -->|"starts alyvix-server.exe; the service name says the role"| wrunner
    systemd -->|"starts the executable as alyvix-runner"| lrunner
    wrunner -->|"reads"| wsettings
    wrunner -->|"identity.json, packages, run folders, log files"| wfolders
    wrunner -->|"starts with its own account"| wruntime
    lrunner -->|"reads"| lsettings
    lrunner -->|"identity.json, packages, run folders"| lfolders
    lrunner -->|"starts with its own account"| lruntime
```

_Who starts what, and under which account. Each program that the runner starts has the account
of the runner; nothing runs with the rights of the administrator who installed it._

**Windows**, from an elevated prompt:

1. Install the executable in a folder that only administrators can change (for example
   `C:\Program Files\Alyvix\server`), and the runtime with its browsers in such a folder too,
   from an elevated prompt: whoever can add or change a file there runs code with the account
   of the runner.
2. Copy the certificate of the internal authority of the server (`certs\internal\ca.crt`) to
   `%ProgramData%\Alyvix\ca.crt`.
3. Write `%ProgramData%\Alyvix\runner.json` with absolute folders, for example:

   ```json
   {
     "orchestrator": "alyvix.example.com:7444",
     "authority_file": "C:\\ProgramData\\Alyvix\\ca.crt",
     "token_file": "C:\\ProgramData\\AlyvixRunner\\state\\token.txt",
     "state_dir": "C:\\ProgramData\\AlyvixRunner\\state",
     "work_dir": "C:\\ProgramData\\AlyvixRunner\\work",
     "runtime_home": "C:\\Program Files\\Alyvix\\runtime\\Scripts",
     "browsers": "C:\\Program Files\\Alyvix\\runtime\\browsers"
   }
   ```

   The file must be owned by the Administrators and changed only by them and SYSTEM:

   ```powershell
   $settings = "$env:ProgramData\Alyvix\runner.json"
   icacls $settings /setowner '*S-1-5-32-544'
   icacls $settings /inheritance:r /grant:r '*S-1-5-18:(F)' '*S-1-5-32-544:(F)' '*S-1-5-32-545:(R)'
   ```

4. `& "C:\Program Files\Alyvix\server\alyvix-server.exe" --install-runner-service`
5. Make the token in the file of `token_file`, inside `state_dir`, which the installation has
   just closed to everybody but the runner, the Administrators and SYSTEM:
   `alyvix-server.exe --new-runner-token C:\ProgramData\AlyvixRunner\state\token.txt`. Put the
   line that it prints into the entry of the runner in `runners.json` of the server.
6. `Start-Service AlyvixRunner`. The registry of the runners shows it, with `browser_sandbox`.

What `--install-runner-service` does (`commands.rs: install_runner_service`):

- It refuses a `runner.json` that is missing, cannot be read or is not the settings of a runner;
  one whose `state_dir` or `work_dir` is not absolute (the service does not start in the folder
  of the prompt) or holds the file; and one that an account other than the Administrators and
  SYSTEM can change: its owner, who may always change the permissions, and every entry that lets
  an account write the file, delete it or change its permissions (`acl.rs: writers`).
- It refuses in the same way, and names the path and the accounts, when somebody else can
  change what the file names: the certificate of `authority_file`, which says which orchestrator
  the runner trusts, and the folders `runtime_home` and `browsers`, whose programs the runner
  starts (in a folder, adding a file counts). Only the folder itself is read, not every file
  under it: keep the whole installation of the runtime as its folder is. The installer of
  Windows (`TrustedInstaller`), which owns what is under `Program Files`, is accepted.
- It creates `state_dir`, `work_dir` and `%ProgramData%\Alyvix\logs\runner` when they are
  missing, and gives each one a protected permission list: the account of the service may
  modify, the Administrators and SYSTEM have full control, the owner is the Administrators,
  and what is inside is reset to inherit this list (`acl.rs: tenant_folder`).
- It registers `AlyvixRunner` ("Alyvix Runner") with the virtual account
  `NT SERVICE\AlyvixRunner`: no password exists, and the account has a service SID of its own
  (`S-1-5-80-...`, computed from the name) and no privilege but `SeChangeNotifyPrivilege`, as the
  web server. Automatic start, a restart 60 seconds after a crash. The service is not started,
  and `--install-service` does not install it: a server has no runner unless one is asked for.
  Run again, it sets everything again.
- `--uninstall-runner-service` stops and removes the service and keeps its folders, which hold
  the key and the certificate of the runner.

The service reads the same `runner.json` as `--runner` in a terminal, and the variables
`ALYVIX_RUNNER_<KEY>` of the machine, not of a user. It logs the events that a terminal shows
into `%ProgramData%\Alyvix\logs\runner\YYYYMMDD_AlyvixService.log`; when it cannot start, the
reason goes to the Application log of Windows with the source `AlyvixRunner`, as for the other
two services. A stop from the Service Control Manager ends the runner as Ctrl+C does: a run that
is going is killed with every process of its job, and the server stores it as `runner_lost`.
A runner dials again, with a pause of 30 seconds at most, until the orchestrator answers,
also when it has no certificate yet and must enrol: a machine may start before its server.
It ends with an error only when it cannot work at all, for example when the orchestrator
refuses its token as not declared or used. While its tenant does not exist it waits.

**Linux**, as root:

1. Install the executable as `/usr/lib/alyvix/server/alyvix-server`,
   [alyvix-runner.service](../packaging/linux/alyvix-runner.service) in
   `/etc/systemd/system`, and [sysusers.d/alyvix.conf](../packaging/linux/sysusers.d/alyvix.conf)
   in `/etc/sysusers.d` (make the folder when it is missing, as on Ubuntu 24.04), then `systemd-sysusers` (it creates the user `alyvix-runner`).
2. Install the runtime with its browsers in a folder that only root can change, for example
   `/opt/alyvix-runtime`.
3. Write `/etc/alyvix/runner.json` (owner root, not writable by others) and `/etc/alyvix/ca.crt`,
   with `state_dir` `/var/lib/alyvix-runner` and `work_dir` `/var/lib/alyvix-runner/work`:
   the unit lets the runner write nowhere else.
   When `kernel.apparmor_restrict_unprivileged_userns` is 1 (Ubuntu 23.10 and later), install the
   AppArmor profile [apparmor.d/alyvix-browsers](../packaging/linux/apparmor.d/alyvix-browsers)
   with the folder `browsers` of `runner.json` in it: without it the browser gets no user
   namespace and starts only without its sandbox; the runner then reports `browser_sandbox`
   `false` and its log names the setting (wiki page "Add a runner", "The sandbox of the browser
   on Linux").
4. Make the token: `install -d -o alyvix-runner -g alyvix-runner -m 0700 /var/lib/alyvix-runner`,
   then, as the runner account,
   `runuser -u alyvix-runner -- alyvix-server --new-runner-token /var/lib/alyvix-runner/token`
   (owner `alyvix-runner`, mode `0600`). Put the line that it prints into the entry of the
   runner in `runners.json` of the server.
5. `systemctl enable --now alyvix-runner`; its log is `journalctl -u alyvix-runner`.

The unit runs `alyvix-server --runner` as the system user `alyvix-runner`, with no capability
(`CapabilityBoundingSet=` empty), `NoNewPrivileges`, a `/tmp` of its own (`PrivateTmp`), a
system that is read-only (`ProtectSystem=strict`) except `/var/lib/alyvix-runner`
(`StateDirectory`, mode `0700`), that private `/tmp` and `/dev/shm`, and `UMask=0077`. The homes
are invisible (`ProtectHome`), `/dev` holds only the pseudo devices (`PrivateDevices`), the
processes of other users are invisible (`ProtectProc=invisible`), and the kernel is out of reach
as far as the browser allows: `ProtectKernelTunables`, `ProtectKernelModules`,
`ProtectKernelLogs`, `ProtectControlGroups`, `ProtectClock`, `RestrictSUIDSGID`,
`LockPersonality`, `RestrictRealtime`, `SystemCallArchitectures=native`. It is restarted 5 seconds after a failure.
`RestrictNamespaces` and a system call
filter are not set: the sandbox of the browser is built with user namespaces. A run on Linux is
a process group without limits of its own (see "Limits and open items" of `SECURITY.md`); the
unit limits the whole service, all its runs together: `TasksMax=2048`, `MemoryMax=4G`,
`MemorySwapMax=0`, and `OOMPolicy=continue`, so that a process that the kernel ends for memory
fails its run and not the runner. Count about 1 GiB for each slot; raise the limits in a drop-in
(`systemctl edit alyvix-runner`).

**Checked by the workflow `Alpha`** (job `runner-service`, on hosted machines). The server is
installed on the same machine as the wiki says (PostgreSQL with TLS, the orchestrator and the web
server as services, `config.json` written by `--configure`), with the license of the container
check; the runtime with Chromium is installed from an elevated prompt or as root;
[tools/check_service_runner.sh](../tools/check_service_runner.sh) does the steps of the
administrator in the API.

- Windows: a `runner.json` that the users can change, and then a `runtime_home` that they can
  change, are refused by name and leave no service; the
  installation; the owner and the entries of the three folders; the privileges and the SID type
  of the service; the service running under `NT SERVICE\AlyvixRunner` with automatic start; its
  log file; a stop with exit code 0 within 60 seconds; the removal.
- Linux: `systemd-analyze verify` on the unit; the AppArmor profile `alyvix-browsers` installed and
  loaded with the commands of the wiki (Ubuntu 24.04 restricts user namespaces); the unit running
  as `alyvix-runner` with no effective capability and `NoNewPrivs`; the browser check of the
  runtime under the unit, and again with each protection of the unit turned off in turn, printed
  so that a protection that takes the sandbox away is named; its limits (`TasksMax`,
  `MemoryMax`, `MemorySwapMax`) as the unit sets them; a stop with the result
  `success` and no restart.
- Both: the token is made with `--new-runner-token` in the file of the runner (on Linux as the
  runner account: owner `alyvix-runner`, mode `0600`, 64 characters), the printed line goes into
  `runners.json` of the server, the server registers the runner by itself with one slot and not
  enrolled, and the runner enrols with that token, connects,
  and reports its runtime, Chromium and `browser_sandbox`; one run of a test case that opens a
  page of a site on the machine and fills a field with a secret is asked with "run now", happens
  on that runner with Chromium and ends well; the job fails unless the runner reports a browser
  that starts with its sandbox.

**Not checked:** a stop during a run; the options of the unit with a browser other than Chromium;
a run that reaches a limit of the unit.

### Python packages on a runner

A run installs nothing: the runner installs the Python packages of a test case with the runtime,
and checks every file against the SHA-256 values of its package in the allow list of the tenant.
It installs the lists that the schedules of its tenant need when it connects, and a list that it
does not have yet before the run that needs it.

```mermaid
sequenceDiagram
    participant O as Orchestrator (runs/endpoint.rs, scheduler.rs, runs/remote.rs)
    participant R as Runner (runner.rs: Runner)
    participant I as Installer (python -I -m alyvix packages install --hashes)
    participant X as Package index of the runner
    participant C as Runtime of the run (alyvix session --stdio)
    O->>O: Endpoint::prepare, scheduler.rs: package_lists, the lists of the enabled schedules of the tenant, checked as Scheduler::admit checks a run
    loop each list, before the connection takes a run
        O->>R: prepare (packages with name, version, hashes)
        R->>R: packages_ready, one installation for each list, the same as for a run
        R-->>O: prepared (null, or the code of the failure)
    end
    O->>O: Scheduler::admit, the packages of the revision with every SHA-256 of the allow list
    O->>R: start (time limit, packages with name, version, hashes), then the test case file
    R->>R: packages_ready, other runs and preparations with that list wait for its installation
    R->>I: Process::spawn in a job, hashes.json in a folder of the runner, ALYVIX_PACKAGES_DIR set to the folder of the list with its hashes in state_dir/packages
    I->>X: pip install in hash-checking mode, without dependencies, built packages only, unless the folder is there
    X-->>I: the package files, each one checked against the SHA-256 values of its package
    I-->>R: exit code, 0 installed, 1 not installed, 3 none of the hashes, 4 time limit
    alt the folder of the list is there
        R->>C: new folder of the run, ALYVIX_PACKAGES_DIR in its environment
        R-->>O: started, then the session of the run as in the diagram above
    else the installation failed
        R-->>O: failed with packages_unavailable, packages_hash_mismatch or packages_time_limit
    end
```

_The packages on a runner: prepared when it connects, and checked again before each run with
packages. The installer is `install_in` of `runner.rs`; the folder of a list is
`alyvix.packages.folder` of the runtime, the same for the installer and for the run._

- **The lists are prepared when a runner connects** (`Endpoint::prepare`). After `welcome`, and
  before the connection takes a run, the orchestrator sends one `prepare` for each package list
  that the tenant needs now: for each enabled schedule the `requirements.txt` of the revision that
  it runs (its fixed revision, or the head of its test case), checked against the allow list with
  `packages.rs: check`, as `Scheduler::admit` checks a run (`scheduler.rs: package_lists`). A list
  that the allow list refuses is left out, equal lists are sent once, in the order of the
  schedules, and a tenant without such a list gets no `prepare`. Every connection gets the lists;
  only the first installs, the others find the folder.
- **The orchestrator waits** for each `prepared` as long as an installation may take (31 minutes)
  and ten seconds more; a runner that does not answer is disconnected. A list that could not be
  installed is one warning with the name of the runner and the packages, and the connection goes
  on: a run of that list tries again and fails with its code. The connection counts against the
  slots of the runner meanwhile (`RunnerPool::reserve`), so one connection more than the slots is
  still refused at once, and a run that the runner could take waits.
- **The packages travel with `start`** too (`wire.rs: Package`): a name, a version and 1 to 256
  SHA-256 values (`hashes`), checked when they are read. A run without packages sends no field,
  and the runner starts no installer.
- **The installer is the runtime of the runner** (`runtime_home`), never a program that a
  message names. The runner writes `hashes.json` (`{"name==version": ["sha256", ...]}`) into a
  new folder of `work_dir`, starts `python -I -m alyvix packages install --hashes hashes.json`
  with its own account, as it starts the process of a run, and removes the folder after it. The
  runtime installs the packages that the file names, into the folder that a run of a test case
  with the same list looks for.
- **The package index is the one of the runner.** The installer has the environment of the
  runner, so `pip` takes the index, the proxy and the certificates that the account of the
  runner is set up with (`pip.ini` or `pip.conf`, `PIP_INDEX_URL`, `PIP_EXTRA_INDEX_URL`). No
  address of an index comes from the server.
- **Checked by hash.** `pip` runs in its hash-checking mode (`--require-hashes`) with
  `--no-deps` and built packages only: it takes the file of the index that has one of the hashes
  of its package, a file with another hash is not installed, and nothing outside the list is.
  `packages_hash_mismatch` means that no hash of the list fits the file. `--target` does not weaken the check: `pip` checks each file when it
  gets it, whatever the target, and with `--target` it ignores the packages of the environment
  of the runtime, so every listed package is fetched and checked.
- **The folder** is `state_dir/packages/<hash of the list with its SHA-256 values>/<hash of the
  list and of the interpreter>`. The runner makes the first name from the names, the versions
  and the hashes that came with `prepare` or `start` (`runner.rs: with_packages`), and gives that folder to the
  installer and to the run as `ALYVIX_PACKAGES_DIR`: a run never uses files that were installed
  for other hashes, and when the allow list gets another hash for a package the next run
  installs again. The runtime makes the second name, and gives it only when the installer ended
  well, so a run never finds half a list. The other per-user folders of a run stay inside the
  folder of the run.
- **One installation for each list at a time.** A run waits for it at most its time limit, a
  preparation at most the time limit of an installation; the installation goes on after that for
  the next run, for 30 minutes at most (the limit of the runtime, and a second timer of the runner
  a minute later). The time of an installation before a run is part of the time of the run: the
  run gets what is left.
- **A failure** ends the run before it starts, with a code of the table in
  [The folder, the process and the report of a run](#the-folder-the-process-and-the-report-of-a-run) and a message that
  says which of the three it was. What `pip` said is in the log of the runner only.
- **Limits.**
  - A folder that is there is used as it is: its files are not checked again. Old folders are
    not removed.
  - The runs have the account of the runner, so the code of a run can change the folder of the
    packages for the runs after it, which are runs of the same tenant. For
    the same reason the code of a run can read the key of the runner: see "Limits and open
    items" of `SECURITY.md` for what follows from it and what to do until each tenant has an
    account of its own.
  - A schedule, a revision or an allow list that changes while a runner is connected is
    prepared at the first run that needs it, not at once (marked as a shortcut in
    `Endpoint::prepare`).

### Tests that need a database and the runtime

```sh
ALYVIX_TEST_DATABASE_URL=postgres://postgres:secret@127.0.0.1:5432/postgres \
ALYVIX_TEST_RUNTIME_HOME=/opt/alyvix-runtime/bin \
cargo test -- --ignored alpha::runner alpha::repositories::runners alpha::api::runners alpha::runs::declared
```

The tests of `alpha::runs::declared` read `runners.json` files (every rule of an entry, a missing
file, a file that is not a list) and, with the database, make each line of the table of
[The declared runners](#the-declared-runners) happen and check the table and the declared list
after each pass, and that a file that is not valid keeps the last valid list.
The tests of `alpha::runner` start the endpoint on a free port of the loopback address and a real
runner in the same process, declared in a `runners.json` that the test writes: enrolment, a run
with a browser, a run with the file of a file parameter that the test case gives to a page, the
time limit, a runner left out of the file (revoked and disconnected, back when it is declared
again; after a `DELETE` back only with a new token), a runner whose tenant is created after it
starts (it waits and enrols by itself), a
changed runner that connects again with its new values, a runner that is killed during a run, the
renewal of a certificate, callers that are not runners, the state of the browser sandbox that a
runner says and the routes show, and the packages: a runner that connects installs the list of a
schedule of its tenant from a folder of built packages made by the test (`PIP_NO_INDEX`,
`PIP_FIND_LINKS`: no network) by the second of its two hashes before the connection takes a run,
warns about a list that the folder does not have and still takes runs, and the run of the first
list finds it installed (its file is taken from the folder first); then a file of another hash
and a package that the folder does not have. The time limit of an installation, and two runs that wait for the same installation,
are not tried. The callers that are not runners include a token that the table has and the file
does not, a certificate of a row that the file does not declare, and a row whose tenant was
changed in the table. The tests of `alpha::api::runners`
need the database only: they check that a `DELETE` revokes the runner and forgets its certificate
and its token, without the web server and the orchestrator.

A runner in its own container, declared in `runners.json` and given a scheduled run, is checked by
the workflow `containers.yml` (see [docs/containers.md](containers.md#what-the-workflow-checks)).
