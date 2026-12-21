<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Running new test cases

The new test cases run on **runners**, without a desktop. This page explains what an
administrator sets up for them: runners and locations, test cases and schedules, parameters,
secrets and files, Python packages, the limits of a run, and the reports.

All routes are under `/alpha/v1` and exist only with `alpha.enabled` set to `true`. The full
list is on the documentation page of the server, `https://<server>/v6/apidocs`.

## From a schedule to a stored run

```mermaid
flowchart LR
    tc["Test case<br/>POST /alpha/v1/{tenant}/testcases"]
    sch["Schedule<br/>POST /alpha/v1/{tenant}/schedules"]
    queue["Scheduler of the orchestrator<br/>(every 5 seconds)"]
    seat{"A free seat of the license<br/>and a free slot?"}
    runner["Runner of the tenant<br/>at the location asked"]
    store[("PostgreSQL<br/>schema alpha")]
    chan["Channels of the tenant"]
    tc -->|"head revision, or a fixed revision"| sch
    sch -->|"due every interval_minutes, inside its time period"| queue
    queue -->|"waits for"| seat
    seat -->|"yes: start, test case file, files, parameters, secrets"| runner
    runner -->|"report file, through the runner endpoint of the orchestrator"| store
    store -->|"published after storing"| chan
```

_A run goes from a schedule to a runner of the same tenant, and comes back as a report. A run
that waits more than 60 seconds for a seat or a slot is written in the log._

## Runners and locations

- A runner serves **one tenant** and has a number of **slots** (1 to 64): runs at the same time.
- A runner has a **location**, a label of your choice (default `default`). A schedule may ask for a
  location; then only runners with that label run it. `GET /alpha/v1/{tenant_name}/locations`
  lists the labels that a tenant can use.
- The server machine itself runs no new test case: every run goes to a runner.
- How to add a runner: [Add a runner](Add-a-runner).

## Seats of the license

Each run in progress holds one seat of the license. The agents of the Alyvix 4 test cases hold
their seats first. So the runs that can go at the same time are:

```text
the seats of the license - the agents (up to the seats), and never more than the slots of all runners
```

When the license limits the runs, the orchestrator writes a warning with the numbers. With an
invalid license no run starts. See [License](License).

## Test cases and schedules

Send a test case file made with the Alyvix tools, then schedule it:

```bash
curl --silent --show-error --cacert web.crt --header "Authorization: Bearer $TOKEN" \
    --header "Content-Type: application/vnd.alyvix.testcase+zip" --data-binary @login.alyvix \
    "https://alyvix.example.com/alpha/v1/demo/testcases?name=login"

curl --silent --show-error --cacert web.crt --header "Authorization: Bearer $TOKEN" \
    --header "Content-Type: application/json" \
    --data '{"testcase_id": "<id of the test case>", "interval_minutes": 5, "location": "rome"}' \
    https://alyvix.example.com/alpha/v1/demo/schedules
```

| Field of a schedule | Meaning |
| --- | --- |
| `testcase_id` | A test case of the tenant |
| `revision_id` | A fixed revision; `null` (default): the head revision when the schedule is due |
| `interval_minutes` | How often it runs. A new schedule is due at once |
| `timeperiod_id` | A time period of the tenant (`/v6/{tenant_name}/timeperiods`); `null`: always |
| `location` | Only runners with this label; `null`: any runner of the tenant |
| `enabled` | Default `true` |
| `parameters` | Values of the parameters of the test case that are not secret |

`POST /alpha/v1/{tenant_name}/schedules/{schedule_id}/run-now` runs it once at once.
`POST /alpha/v1/{tenant_name}/testcases/{testcase_id}/run-now` runs the head revision of any test
case once, with or without a schedule (body `{}`, or `{"location": "<label>"}`). Both answer 202
`{"request_id": "..."}`, and `GET /alpha/v1/{tenant_name}/run-requests/{request_id}` says where that
run is: `queued`, `running`, `finished` (with its `run_id`), `not_started` (with the `reason`) or
`not_stored`. The server forgets a request one hour after its run ended, and when it restarts.

A test case file is untrusted: the server checks it (at most 64 MiB, 4096 entries) and refuses a
file that breaks a rule.

## Parameters, secrets and files of a tenant

| What | Routes | Kept in |
| --- | --- | --- |
| Parameters (not secret) | `GET`, `PUT /alpha/v1/{tenant_name}/parameters` | The database |
| Secrets | `GET /alpha/v1/{tenant_name}/secrets` (names only), `PUT`, `DELETE .../secrets/{name}` | The secrets store of the orchestrator. Only a run receives a value |
| Files | `GET /alpha/v1/{tenant_name}/files`, `PUT`, `DELETE .../files/{name}` | The database. At most 100 files, each at most 10 MiB, 64 MiB together |

The values and the files go to the runner with each run that needs them, over its TLS connection.

## Python packages

The code steps of a test case may import Python packages. A runner installs only the packages of
the **allow list** of the tenant, each file checked by its SHA-256 hash, and only built files
(wheels).

- Make the list with `pip-compile --generate-hashes` or `uv pip compile --generate-hashes`, for the
  Python version of your runners.
- Send it: `PUT /alpha/v1/super-admin/tenants/{tenant_id}/packages` with
  `Content-Type: text/plain`. It replaces the whole list. `GET` reads it back.
- Limits: at most 500 packages, one version of each, 1 to 256 hashes for a package, no options
  (`--index-url` and the like). Each runner takes its package index from its own settings (the
  `pip.conf` or `pip.ini` of its account, or `PIP_INDEX_URL`), never from the server.
- A runner installs the lists of the enabled schedules of its tenant when it connects, and a new
  list at the first run that needs it. The packages are kept in `packages` of its `state_dir`.

The detailed guide, with every error code, is `docs/packages.md` in the repository.

## Limits of a run

| Limit | Value | Where it is set |
| --- | --- | --- |
| Time of one run | 30 minutes | `alpha.run_time_limit_minutes` of the server. After it the run is killed and stored as failed |
| Processes of one run | 200 | `max_processes` of the runner (Windows) |
| Memory of one run | 2048 MB | `max_memory_mb` of the runner (Windows) |
| Report file | 64 MB | `max_report_mb` of the runner; the server takes at most 64 MiB |
| Files given to a run | 100 files, 10 MiB each, 64 MiB together | Fixed |

On Linux the runner sets no limit of processes or memory for one run: the unit and the container
limit the whole runner, by default to 4 GiB and 2048 processes for all its slots together (see
[Add a runner](Add-a-runner#the-settings-of-a-runner)).

## Reports and runs

A run ends with a report file (`.report.alyvix`). The runner sends it to the orchestrator, which
checks it (it is untrusted), stores the run in one transaction, and then sends the measures to the
channels (see [Performance data](Performance-data)).

| Task | Route |
| --- | --- |
| List the runs of a tenant | `GET /alpha/v1/{tenant_name}/runs` |
| One run, its spans and artifacts | `GET /alpha/v1/{tenant_name}/runs/{run_id}` |
| A screenshot of a span | `GET .../runs/{run_id}/screenshots/{span_id}/{role}` |
| An artifact (video, network log, trace, way of the run, log); `?number=<n>` for the video of a later page, as the run lists it | `GET .../runs/{run_id}/artifacts/{kind}` |
| The run as one report file, to open in Alyvix Studio or with `alyvix report show` | `GET .../runs/{run_id}/report` |
| The trend and summary of the measures | `GET /alpha/v1/{tenant_name}/testcases/{testcase_id}/measures`, `.../measures/summary` |
| Upload a report of a run made elsewhere | `POST /alpha/v1/{tenant_name}/runs` (role `editor` or `uploader`) |

A failed run has a stable `error_code` and a message, for example `runner_lost` (the runner
stopped during the run) or `package_not_allowed`. The runs are deleted after the retention periods
of the server (see [Database](Database#size-and-retention)).

## The state of the server

`GET /alpha/v1/server` gives the version, what this machine can do (`desktop_sessions`,
`local_runs`, each with the reason when it is not available), the slots of the runners, and the
runs that wait.
