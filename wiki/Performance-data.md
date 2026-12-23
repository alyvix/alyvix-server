<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Performance data

This page explains where the measures of a test case go: who sends them, from whom they come, to
whom they are sent, what is inside, and what never leaves the server.

## In short

- **The orchestrator is always the sender.** No agent and no runner talks to your monitoring.
- It receives the measures from the **agent** (Alyvix 3 test cases) or inside the **report** that a
  **runner** sends back (new test cases).
- It stores them in PostgreSQL first, then sends them to every **channel of the tenant**:
  - **NATS**, with messages in the InfluxDB line protocol;
  - **OpenTelemetry**, with OTLP over HTTPS (traces, and for the new test cases also a gauge).
- A tenant may have several channels of each kind, or none. Without a channel the measures are
  only stored.

```mermaid
flowchart LR
    subgraph sources["Where the measures come from"]
        agent["Agent in a desktop session<br/>(Alyvix 3 test case)"]
        runner["Runner<br/>(new test case)"]
    end
    subgraph server["Orchestrator"]
        endpoint["127.0.0.1:7443<br/>/agent/v1/performances"]
        runnerend["Runner endpoint<br/>report file"]
        store[("PostgreSQL")]
        pub["Publication"]
    end
    subgraph channels["Channels of the tenant"]
        nats["NATS server<br/>tls://address:port"]
        otel["OpenTelemetry collector<br/>https://.../v1/traces, /v1/metrics"]
    end
    agent -->|"HTTPS, JSON measures of one run"| endpoint
    runner -->|"TLS 1.3, report of one run"| runnerend
    endpoint -->|"store, unless outside the time period"| store
    runnerend -->|"read the report, store the run"| store
    store -->|"the stored run"| pub
    pub -->|"line protocol v1 on the subject (old)<br/>line protocol v2 on subject.v2 (new)"| nats
    pub -->|"OTLP over HTTPS: traces (old and new), gauge (new)"| otel
```

_The way of the measures. The arrows into PostgreSQL come first: a measure is sent only after it
is stored, and a channel that fails does not lose the stored data._

## Where the channels are configured

Channels belong to a tenant. An administrator manages them in the API (see
[APIs and sign-in](APIs-and-sign-in)):

| Channel | Routes | Fields |
| --- | --- | --- |
| NATS | `GET`, `POST /v6/super-admin/nats-influxdb`; `GET`, `PUT`, `DELETE /v6/super-admin/nats-influxdb/{row_id}` (also under `/v4` and `/v5`) | `tenant_name`, `nats_ip_port` (`host:port`), `nats_subject_name`, `nats_influxdb_version` (default and only known value: `1`), `nats_ca`, `nats_cert`, `nats_key` (PEM text) |
| OpenTelemetry | `GET`, `POST /v6/super-admin/otel`; `GET`, `PUT`, `DELETE /v6/super-admin/otel/{row_id}` (also under `/v5`) | `tenant_name`, `endpoint` (the base address, for example `https://collector.example.com:4318`), `ca_certificate` (PEM), `authorization_header` (the whole value of the header), `service_name`, `deployment_environment`, `tenant_secret` |

- The certificates, the key, the authorization header and `tenant_secret` go into the secrets
  store of the orchestrator, never into the database. The API never shows them again.
- **NATS:** the server connects to `tls://<nats_ip_port>`, requires TLS, checks the NATS server
  with `nats_ca`, and shows its client certificate `nats_cert` with `nats_key`. It allows 10
  seconds to connect and 10 seconds to send; the lines of a new run have 20 seconds in all.
- **OpenTelemetry:** the server sends OTLP over HTTP with protobuf to `<endpoint>/v1/traces` and
  `<endpoint>/v1/metrics`, with the header `Authorization: <authorization_header>`, and checks the
  collector with `ca_certificate`. Each request has 10 seconds.
- **Changing the `endpoint` or the `ca_certificate` of an OpenTelemetry channel** needs its
  `authorization_header` and its `tenant_secret` in the same request, when the channel has
  them: the stored ones are sent only to the endpoint that they were given for, and the API
  answers `422` otherwise. The other fields change alone.
- The publication of a new run, the reading of the database included, ends within 60 seconds.

Example, an OpenTelemetry channel for the tenant `demo`:

```bash
jq --null-input --rawfile ca collector-ca.crt '{
    tenant_name: "demo", endpoint: "https://collector.example.com:4318", ca_certificate: $ca,
    authorization_header: "Bearer <token of the collector>", service_name: "alyvix",
    deployment_environment: "production", tenant_secret: "<value agreed with the receiver>"
}' | curl --silent --show-error --cacert web.crt --header "Authorization: Bearer $TOKEN" \
    --header "Content-Type: application/json" --data @- https://alyvix.example.com/v6/super-admin/otel
```

## Alyvix 3 test cases

```mermaid
sequenceDiagram
    participant A as Agent (desktop session)
    participant O as Orchestrator
    participant D as PostgreSQL
    participant N as NATS
    participant T as OpenTelemetry collector
    O->>A: run the test case (HTTPS, port 5000 and up)
    A->>A: Alyvix 3 runs the test case
    A->>O: POST /agent/v1/performances/<id> (the measures of every transaction)
    O->>O: replace domain, user and tenant with the account that the system names
    O->>D: store, unless the time period of the test case says outside
    O->>N: one line for each transaction, on the subject of the channel (version 1)
    O->>T: one trace: a span for the test case, a child span for each transaction with a time
```

_One run of an Alyvix 3 test case. The orchestrator does not trust the identity in the message:
it uses the account of the process that sent it._

**NATS line, version 1.** One line for each transaction, on the subject `nats_subject_name`,
only when `nats_influxdb_version` is `1`:

```text
<test case alias or name>,domain=<domain>,username=<user>,host=<host>,transaction_name=<name>[,transaction_group=<group>],state=<transaction exit> warning_threshold=<ms>,critical_threshold=<ms>,timeout_threshold=<ms>,performance=<ms>,accuracy=<ms>,cumulative=<ms>,error_level=<transaction state>,run_code="<execution code>",records="<extracted text>" <time in ns>
```

| Part | Content |
| --- | --- |
| Measurement | The alias of the test case, or its name |
| Tags | `domain`, `username`, `host`, `transaction_name`, `transaction_group` (when set), `state` (the exit of the transaction) |
| Fields | `warning_threshold`, `critical_threshold` (when set), `timeout_threshold`, `performance` (the timeout when the transaction failed), `accuracy` (when known), `cumulative` (the sum of the performances so far), `error_level`, `run_code`, `records` (the text that the transaction extracted from the screen, when any) |
| Time | When the transaction started, in nanoseconds; the time of sending for a test case that was not executed |

**OpenTelemetry trace.** One trace for each run, sent to `/v1/traces`:

| Span | Name | Attributes | Error status |
| --- | --- | --- | --- |
| Root, kind `Server` | The name of the test case | `username` (`domain\user`), `test_case_execution_code`, `test_case_exit` | When `test_case_exit` is `false` |
| One child for each transaction with a performance | The name of the transaction | `username`, `test_case_execution_code`, `transaction_exit`, `transaction_timeout_ms`, `transaction_warning_ms`, `transaction_critical_ms` | When `transaction_exit` is `fail` |

## New test cases

```mermaid
sequenceDiagram
    participant R as Runner
    participant O as Orchestrator
    participant D as PostgreSQL
    participant N as NATS
    participant T as OpenTelemetry collector
    O->>R: start the run
    R->>O: the report file of the run
    O->>D: read the report, store the run, its spans and measures (one transaction)
    O->>D: read the stored run back
    O->>N: one line for each measure, on <subject>.v2 (version 2)
    O->>T: one trace (root span and a span for each executed span)
    O->>T: one point of the gauge alyvix.measure.duration for each executed measure
```

_One run of a new test case. What is sent is read back from the database, so a run that failed
before it had a report is sent in the same way._

**NATS line, version 2.** One line for each measure (a span of the run with an item), on the
subject `<nats_subject_name>.v2`, whatever the version of the channel:

```text
alyvix_measure,host=<host>,item_ref=<item>,iteration=<i/j>,kind=<kind>,location=<location>,measure=<name>,server_id=<id>,status=<status>,testcase=<name>,testcase_id=<uuid> duration_us=<us>i,wall_us=<us>i,warning_ms=<ms>,critical_ms=<ms>,timeout_ms=<ms>,metric.<name>=<number>,run_id="<uuid>" <time in ns>
```

| Part | Content |
| --- | --- |
| Measurement | Always `alyvix_measure` |
| Tags | `host`, `item_ref`, `iteration`, `kind`, `location`, `measure`, `server_id`, `status`, `testcase`, `testcase_id`. An empty tag is left out |
| Fields | `duration_us` and `wall_us` (integers, only for a measure that was executed), `warning_ms`, `critical_ms`, `timeout_ms` (when set), `metric.<name>` for each number of the span, and `run_id`, which every line has |
| Time | When the measure started, in nanoseconds; the start of the run for a measure that was not executed |

**OpenTelemetry trace**, to `/v1/traces`:

| Span | Name | Attributes | Error status |
| --- | --- | --- | --- |
| Root | The name of the test case | `testcase`, `testcase_id`, `tenant`, `run_id`, `run_path` (the run in the API), `server_id`, `host`, `trigger`, `exit`, `state`, `location`, `error_code` | When the exit of the run is `failed` |
| One for each executed span, under its real parent | The name of the span | `kind`, `item_ref`, `status`, `iteration`, `duration_us`, `wall_us`, `warning_ms`, `critical_ms`, `timeout_ms`, `timing_source`, `error_code`, `metric.<name>` | When the span failed or timed out |

**OpenTelemetry gauge**, to `/v1/metrics`: `alyvix.measure.duration`, in milliseconds, one point
for each executed measure at the time it started, with the attributes `measure`, `item_ref`,
`testcase`, `testcase_id`, `tenant`, `status`, `location` and `iteration`.

## Every OpenTelemetry message

The resource of every span and every point of a channel says who sent it:

| Attribute | Value |
| --- | --- |
| `service.name` | `service_name` of the channel |
| `service.version` | The version of the server |
| `host.name` | The name of the server machine |
| `deployment.environment` | `deployment_environment` of the channel |
| `tenant_secret` | `tenant_secret` of the channel. It is sent with every message, so that the receiver can check the tenant: treat it as known to the receiver |

## What is never sent

- **Screenshots**, and the annotation and definition of an Alyvix 3 test case. They stay in the
  database.
- For the new test cases: the **arguments** of a run, the **values** of a run, the **text
  attributes** of a span, the screenshots and the **artifacts** (video, network log, trace). Only
  numbers and the words of the server leave, with the names of the test case and of its spans.
- Measures of an Alyvix 3 test case that arrive **outside its time period**: they are discarded,
  neither stored nor sent.
- Measures of an agent **without a tenant**: they are stored, not sent.
- Anything to a tenant without a channel.

Note that `records` of the version 1 line carries the text that an Alyvix 3 transaction extracted
from the screen, when the test case extracts one.

## When a channel fails

A channel that cannot be reached, or refuses a message, is written in the log of the server with
the id of the channel (and of the run, for a new run). The measures stay in the database; they are not sent again later. See
[Troubleshooting](Troubleshooting).
