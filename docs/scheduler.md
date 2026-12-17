# Agent scheduler

Three pieces, all under `src/jobs/`:

| Piece | File | One sentence |
| --- | --- | --- |
| Supervisor | `supervisor.rs` | Decides, for each session, whether a monitor exists and whether a worker exists. |
| Monitor | `monitor.rs` | Asks the agent whether it is busy and writes `agents.status`. |
| Worker | `worker.rs` | Sends the enabled test cases to the agent, one after another. |

The supervisor is the only piece that creates and destroys the other two. All three run in the orchestrator. The web server does not talk to the tasks: it posts `/web/v1/agents-changed` to the orchestrator, which wakes the supervisor (`wake`) and, when `control` changed, tells the worker (`notify_control`). The handle is `SupervisorHandle` in `src/jobs/supervisor.rs`, kept by the orchestrator (`src/orchestrator/mod.rs`).

```mermaid
sequenceDiagram
    participant API as Web server API
    participant Orch as Orchestrator endpoint
    participant Sup as Supervisor
    participant Mon as Monitor
    participant Wrk as Worker
    participant Agent

    API->>Orch: POST /web/v1/agents-changed (create, update, delete)
    Orch->>Sup: wake (also after a handshake or a license upload)
    Sup->>Mon: spawn when the session has a port
    Sup->>Wrk: spawn only when the id is among the first N of the license
    loop each enabled test case
        Wrk->>Mon: wait_idle (agent free)
        Wrk->>Agent: POST run_api
        Wrk->>Mon: poll_now, remember the generation
        Mon->>Agent: GET is_busy_api
        Mon-->>Wrk: snapshot with a higher generation and busy=false
    end
    Orch->>Wrk: notify_control (play / stop / break / manual)
    API->>Agent: stop_api or break_api when control is stop or break
```

## Supervisor

`AgentSupervisor::run` calls `reconcile` immediately, then again whenever someone calls `wake()`, or every **2 seconds** (`RECONCILE_INTERVAL`).

Inside one transaction it reads:

1. Agents whose `port` is set (`repositories::agents::with_port`, with the pinned certificate). They are registered: an agent completed the handshake.
2. The licensed ids: the first `license.sessions_number` ids of `agents`, ordered by id (`licensed_ids`). An invalid license yields zero ids, so no worker.
3. Agents with no port: it sets them to `connected` when the desktop watcher sees an active OS desktop for the account, otherwise to `disconnected` (always `disconnected` when the watcher does not run: in a container with `alpha.enabled` on), with empty details. Only rows whose status changes are written. See [desktop sessions](desktop.md#status-written-to-the-database).

Then it aligns the in-memory tasks:

- A **monitor** for every registered agent whose identity `(port, pinned certificate, domain, username)` still matches. When the port or the identity changed, or the monitor task ended, the runtime is stopped (monitor and worker) and, if the session is still registered, a new one starts.
- A **worker** only when the id is in the licensed set. When the session leaves the license the worker is aborted; the monitor stays, so the status keeps being updated.
- A port that does not fit in `u16` is dropped and logged: no runtime.

A worker that exits with `AgentGone` calls `wake()`, so the next reconcile removes the runtime. A database error is logged and the task ends; on the next pass (about 2 s) the supervisor starts another one if the session is still licensed.

Session create, update and delete notify the orchestrator (`POST /web/v1/agents-changed`); the handshake (`/agent/v1/handshake`) wakes it directly. The license upload wakes it too (`PUT /web/v1/license`), because the number of licensed sessions may have changed, and so do the tenant changes of `src/api/admin.rs`.

## Monitor

One task per registered session. Every **2 seconds** (`POLL_INTERVAL`), or immediately when the worker calls `poll_now()`, it does `GET https://127.0.0.1:<port>/is_busy_api`.

The client is `src/integrations/agent.rs`. Mutual TLS: it shows the orchestrator's client certificate and accepts only the certificate that the agent registered at its handshake. The timeout is `server.web_api.timeout_ext_to_int` (seconds, default 60).

Poll outcome:

| Response | Effect |
| --- | --- |
| JSON with an `is_busy` member | `reachable`. `is_busy` true → status `running`, otherwise `connected`. `status_details` receives `test_case_id` and `test_case_name`. |
| Timeout | The first 3 (`TIMEOUT_RETRIES`) keep the last snapshot. On the fourth the session becomes `disconnected`. |
| Any other network error, an error status or another answer | Immediately `disconnected`. A process that took the port has not the registered certificate, so its connection fails in the same way. |

When the desktop watcher runs (in the orchestrator, except in a container with `alpha.enabled` on), `connected` and `disconnected` come from the OS desktop of the account instead: the poll only turns an active desktop into `running` when the agent is busy. The table above is the rule when the watcher does not run. See [desktop sessions](desktop.md#status-written-to-the-database).

The status is written only when it differs from the last persisted one, so the row is not rewritten on every poll.

Every poll increments a `generation`. The snapshot is published on a `watch` channel. The worker, through `wait_idle(after_generation)`, waits for a poll **started after** that number, with the agent reachable and not busy. That avoids treating the idle state from before `run_api` as the end of the test case: the worker reads the generation only after `run_api` has answered, then asks for an immediate poll.

## Worker: sending test cases

`AgentWorker::run` is an infinite loop. Each pass is `cycle`.

### What it loads

When `system.test_case_path` is empty, the worker does not schedule: it sleeps 5 seconds (`IDLE_WAIT`) and tries again. Otherwise it reads the agent, the enabled test cases, and the `settings` row (id 1).

Enabled test cases are the `agent_testcases` rows of that agent, ordered by `testcases.order_id` (`enabled_testcases`). That is the execution order.

### For each test case (`run_testcase`)

Checks, in order. A failed check **does not stop the cycle**: it skips that test case (a short wait) and moves to the next one. The only case that cuts the list short is a pause discovered after the agent was free.

1. **Tenant.** The test case tenant must be the agent tenant (both may be missing). The timeperiod, when present and its id is not 0, must have the same tenant as the test case. Otherwise: log and skip after 2 s (`SKIP_WAIT`). `settings.disable_api_below_v3` no longer changes this: the check is always made.
2. **Timeperiod.** When the test case has one (id other than 0), `evaluate_now` (`src/integrations/timeperiods.rs`) evaluates it in-process with the `timeperiod` library. `Inside` → continue. `Outside` → skip after 2 s (`SKIP_WAIT`). An invalid timeperiod (ranges that are not an object of strings, an unknown day name, a malformed or reversed hour range) → log and skip after 5 s (`TIMEPERIOD_ERROR_WAIT`). The timeperiod is checked again when measures are ingested: a run that started inside the window can still be discarded if the measures arrive outside it. See [integrations](integrations.md).
3. **Tenant folder.** The path sent to the agent is the folder of the agent's tenant, `<test_case_path>/tenants/<folder name>` (`tenants/generic` without a tenant), as `TenantFolders` (`src/jobs/folders.rs`) last protected it. A folder that is not ready or not protected: log and skip after 2 s.
4. **Agent free.** `wait_idle` on the generation of the last `run_api` (0 on the first pass). When the agent is `gone`, the worker exits.
5. **Pause control.** When `control` is `stop`, `break`, or `manual` (`PAUSED_CONTROLS`), the worker waits until it becomes another value (usually `play`). The wait is interrupted by `notify_control` and, when no notification arrives, re-reads the database every 1 s (`CONTROL_POLL`). When it was paused, `run_testcase` returns `true`: the cycle **does not send** the remaining test cases and **does not** wait between cycles.
6. **`POST run_api`.** The body is in `worker.rs` (`payload`). Fields that matter: test case id and filename, domain, username, path, arguments, screenshot compression, the test case key of the agent's tenant (or the generic key, from the secrets store) as `private_key`, `all_annotation_images` from settings, the agent `testcase_waiting_period` converted to **seconds** (the column is minutes, × 60). `user_id` is the agent id, as a string. The call goes over mutual TLS to the certificate the agent registered. When the agent does not answer, the worker logs at debug and continues: the monitor will tell whether it actually started.

### Between cycles

After the list (also when a test case was skipped, but not when a pause cut the cycle short) the worker waits until the agent is idle again, then sleeps:

```text
max(0, agent_waiting_period - testcase_waiting_period) minutes
```

Both columns are minutes; the result is passed to `Duration` as seconds. During this wait, `stop` and `manual` (`CYCLE_INTERRUPTING_CONTROLS`) interrupt it. `break` does not: break stops the current run on the agent, but the wait between cycles stays. The control is re-checked at most every 2 seconds (`SKIP_WAIT`), sooner when `notify_control` arrives.

An empty list of enabled test cases sleeps 5 seconds (`IDLE_WAIT`), then does the same `wait_idle` and the same workflow wait as a full cycle. It is not an early return. The early return, only the 5 seconds and then a new cycle, happens when the test case path is empty or the session cannot be loaded.

## The four control values

Defined in `src/schemas/sessions.rs` (`Control`). They are strings in `agents.control`.

| Value | Worker | Immediate call to the agent |
| --- | --- | --- |
| `play` | Sends the test cases. | None. |
| `stop` | Does not start, and also interrupts the wait between cycles. | `GET stop_api` at PUT time (`services/agents.rs`, `interrupt_agent`). |
| `break` | Does not start the next test case. The wait between cycles continues. | `GET break_api` at PUT time. |
| `manual` | Same as `stop` for the worker (pause, and it interrupts the wait). | None. The agent is not stopped on its own. |

The session PUT (`src/api/sessions.rs`) writes the value and, when the body contained `control`, sends `control_changed` with `/web/v1/agents-changed`; the orchestrator calls `notify_control`. The worker therefore does not wait for the 1 second poll: it wakes on the broadcast. `stop` and `break` call the agent **before** the new control is committed, in the same transaction that reads the port. When the agent does not answer, the API still returns success: the failure is only a debug line.

Who may PUT is described in [API and authentication](api.md) (`TenantAccess::SessionUpdate`: a viewer of the tenant may not).

## License and the scheduler

A worker exists only for the first N sessions by id, with N = `sessions_number` of a valid license. A monitor exists for every session that completed the handshake, even past N: the status is visible, but no test case starts.

License details (files, expiration, request): [integrations](integrations.md#license).

## What the worker does not do

It does not write measures. At the end of a run the agent POSTs them to `/agent/v1/performances/{testcase_id}` of the orchestrator. It does not decide retention. It does not publish to NATS or OTEL: `MeasuresPublisher` does that after the insert. See [integrations](integrations.md).
