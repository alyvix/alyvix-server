# API, JWT, and authentication

The public API is served by the **Alyvix Web Server** only. The router is `src/api/mod.rs`. Each group of routes lives in its own file and delegates to a service. Shared state (`db`, the client of the orchestrator, the client of the agents, …) is `AppState` in `src/state.rs`.

One URL family, plus a few unversioned endpoints.

| Family | Prefix | Who calls it | Route file |
| --- | --- | --- | --- |
| Public | `/v4/...`, `/v5/...`, `/v6/...` | UI and external integrations, with a JWT | `admin.rs`, `sessions.rs`, `testcases.rs`, `catalog.rs`, composed in `versions/` |
| Other | `/`, `/api_versions`, `/static`, `/v6/apidocs` | Browser, UI shell | `misc.rs`, `mod.rs` |

The agents no longer call the web server: `/internal/...` is gone (404). They talk to the orchestrator's internal endpoint on `127.0.0.1` (`/agent/v1/...`), where the OS identifies them; see [SECURITY.md](../SECURITY.md#5-the-orchestrators-internal-endpoint).

## Versions

The route files declare their paths without the version prefix. `src/api/versions/` mounts them under `/v4`, `/v5` and `/v6`: v4 is the base, and each later version extends the routes of the previous one. The handlers are the same for every version, so the JSON contract of an endpoint does not change between versions.

| Version | Routes |
| --- | --- |
| v4 (`versions/v4.rs`) | `super-admin` settings, tenants, license, license_status, nats-influxdb, log; tenant sessions, testcases, measures, runs, testcase-filenames, tags, timeperiods, settings |
| v5 (`versions/v5.rs`) | v4 + `super-admin/otel` |
| v6 (`versions/v6.rs`) | v5 + `super-admin/sessions` (with the password field, masked) + `{tenant_name}/sessions/{session_id}/screenshot-grab` |

A route missing from a version answers 404, the same as any unknown path. To add a version, create `versions/vN.rs` starting from the previous version's router, mount it in `versions/mod.rs`, and add it to `API_SUPPORTED` and `API_ACTIVE` in `src/version.rs`.

`/v0` through `/v3` (`API_DEPRECATED` in `src/version.rs`) answer **500** with `{"result":"API VERSION DEPRECATED"}`. The check is `deprecated_versions` in `src/api/middleware.rs`.

Swagger documents only v6: the paths of `VersionedApi` in `src/api/mod.rs` are nested under `/v6`.

Body limit: 64 MiB.

## Secret fields are write-only

The request bodies are unchanged, but these fields are never stored in the database and never
returned: the web server forwards them to the orchestrator's secrets store, inside the database
transaction (a new row is committed only when the value was stored).

| API | Fields | What a GET shows |
| --- | --- | --- |
| sessions (`password`) | create, update (admin only) | `/super-admin/sessions`: `"********"` when stored, `null` when not; the other lists have no password field |
| `/super-admin/settings` (`private_key`, the generic test case key) | PUT | `"********"` or `null` |
| `/super-admin/otel` (`authorization_header`, `tenant_secret`, `ca_certificate`) | POST, PUT. A PUT that changes `endpoint` or `ca_certificate` must carry `authorization_header` and `tenant_secret` again when the channel has them (`422` otherwise): the stored ones are sent only to the endpoint that they were given for | `authorization_header`: `"********"` or `null` |
| `/super-admin/nats-influxdb` (`nats_ca`, `nats_cert`, `nats_key`) | POST, PUT | not returned (as before) |

The mask is always the same eight asterisks, whatever the length of the value. In an update, an
empty or `null` secret field is ignored for the channels; for a session `password`, `null` or an
empty string deletes the stored password.

## Public, by file

The paths below use the `/v6` prefix; the routes shared with v4 and v5 behave the same way under `/v4` and `/v5`.

The types of the JSON contract (field names, 422, error bodies) live in `src/schemas/`. OpenAPI is generated from the `utoipa` attributes on the functions.

### `src/api/admin.rs` — admin only

Prefix `/v6/super-admin`. Extractor `RequireAdmin`.

- `settings` — the single `settings` row; `private_key` masked; the core version comes from the orchestrator (it reads the `METADATA` of the installed Alyvix package).
- `tenants` — CRUD. The orchestrator creates, renames and protects the folder `<test_case_path>/tenants/<folder name>` (notified after every change) and deletes it before the row is deleted. The name `generic` is refused (422): it is the folder of the agents without a tenant. A tenant that has test cases, runs or runners of the new test cases (schema `alpha`) is not deleted: 409 with a `message`, and its folder stays.
- `sessions` — read every session; the password field is masked.
- `license` and `license_status` — activation request and license file upload, done by the orchestrator.
- `nats-influxdb` and `otel` — channel CRUD. The certificates and credentials go to the orchestrator, which also drops the connection kept in memory.
- `log` — read by a `YYYYMMDDhhmmss` date range, and insert one row (admin only; the agents now log through the orchestrator).

When a settings PUT changes one of the three retention periods, the orchestrator runs its cleaner immediately and finishes with `VACUUM (FULL, ANALYZE)`. The periodic job does not vacuum.

### `src/api/sessions.rs`

`/v6/{tenant_name}/sessions`. List, read, create (admin), update, delete (admin), screenshot.

The create answers 422 when the account exists and is not the account of a user (a group, a
service of the system, root), and on Windows when it is an administrator or a backup operator
of the machine and `agents.allow_administrators` of `config.json` is not set: the orchestrator
never serves such an account. An account that the system does not know yet is accepted.

The update can change session fields, the list of enabled test cases (`test_case_list`), and `control`. Domain, username, and tenant cannot be changed. The password only when the caller is an admin. Control details: [scheduler](scheduler.md#the-four-control-values).

The screenshot (`screenshot-grab`) forwards the query to `take_screen_api` on the agent, over mutual TLS with the web server's client certificate and the certificate the agent registered. It refuses when the session has no registered agent.

### `src/api/testcases.rs`

`/v6/{tenant_name}/testcases` and:

- `.../measures` and `.../measures/{runcode}` — read measures, capped by `webapi_payload_MB` (default 10, in bytes × 1_000_000).
- `.../runs` — a page of executions; `pagelen` is at most 1000 (422 above it).
- `filename` of a test case is the name of one file of the tenant folder: a name with a path is 422.
- `/v6/{tenant_name}/testcase-filenames` — `.alyvix` files in the tenant folder, listed by the orchestrator (the web server cannot read tenant folders). Timestamped copies in the name (`name_YYYYMMDD_HHMMSS_UTC+N.alyvix`) are excluded.

### `src/api/catalog.rs`

Tags, timeperiods, and `GET`/`PUT /v6/{tenant_name}/settings`. A test case is linked only to tags of its own tenant: the other ids of its `tags` list are left out.

The tenant settings PUT writes the **same global row** as `/v6/super-admin/settings` (there is no per-tenant settings row). On read it also attaches that tenant's timeperiods. It is admin-only, like super-admin.

### `src/api/misc.rs`

`GET /` serves `templates/index.html`. `GET /api_versions` returns supported and active (`src/version.rs`: `v4`, `v5`, `v6`) and requires any role.

`/static` is a directory next to the executable (Windows) or `/usr/share/alyvix/static`, overridable with `ALYVIX_STATIC_DIR`. When the directory is missing, the route is not mounted.

## Middleware, from the outside toward the route

In Axum the last `.layer` is the first to see the request. The real order in `src/api/mod.rs`:

1. **CORS** — any `Origin` is echoed back, with credentials. The preflight rejects private-network access and headers outside the list. A preflight `OPTIONS` stops here.
2. **Body limit** of 64 MiB.
3. **Access log** — `tracing` target `alyvix_server::access`, header `x-request-id`. These lines do **not** go into the `log` table. The console prints them when `server.access_log` is `true`, or when `server.log_level` is `debug`.
4. **Non-preflight OPTIONS** — answers `{"SUCCESS": true}`.
5. **Deprecated versions** — the 500 for `/v0` through `/v3`, described above.
6. **Errors of `/alpha/v1`** — only with `alpha.enabled`: it gives the answers of those routes their error shape.
7. **Authentication** — inserts a `Principal` into the extensions, or answers 401/500.
8. **Large bodies** — a body over 1 MiB, or of a size the request does not state, waits for one of 8 turns; after 30 seconds without one the answer is 503 with `Retry-After: 30`.
9. The route. Authorization (role, tenant) is done by the extractors, not by the middleware.

Public without a token: `OPTIONS`, `/v6/apidocs`, any path ending in `/openapi.json`, `/static/...`, and `GET /alpha/v1/sign-in`.

## JWT

`src/auth/mod.rs`, loaded at startup from `<config>/certs/jwt/public.pem`.

- Algorithm **RS512**. The server only verifies; it does not issue tokens.
- The `exp` claim is required and checked with leeway 0: a token without `exp`, or with an `exp` in the past, gets 401 `token is invalid`. `nbf` and `aud` are not checked.
- The header must be `Authorization` with a second word after a space (`Bearer <jwt>`). Missing header → 401 `a valid token is missing`. Bad signature or format → 401 `token is invalid`. Missing or invalid PEM → 500 `the jwt public key was not found` (the load error is also in the log, at startup).
- The routes of the new test cases (`/alpha/v1`, behind `alpha.enabled`) also take personal access tokens and the tokens of an identity provider: see `docs/alpha.md`. The routes of this document do not.
- There is no trusted address and no other way in: every request needs a valid token, also from `127.0.0.1`. `server.jwt_bypass_address` is ignored (with a warning) when it is still in `config.json`.

Roles are not a fixed claim. `mapping.json` (`<config>/mapping.json`, `RoleMapping`) says how to pull them out of the claims with JSONPath:

- `role.admin`, `role.editor`, `role.viewer`, and `role.uploader` for the new test cases (see `docs/alpha.md`, "Uploading a report"): lists of groups. A group is an AND (every path must match). Groups are in OR. One fully satisfied group is enough.
- `tenants`: a path whose first result is an array of strings or one string. Those are the tenant names in the token.

A missing file or an invalid JSONPath: the mapping is not loaded, and routes that ask for a role answer 500 (the log says `role mapping not loaded`).

Example (it is also the test in `src/auth/mod.rs`): an admin is whoever has `permissions` containing `*`, or both `module/alyvix/*` and the `master` tenant.

## Who can do what

Functions in `src/auth/mod.rs`, applied by the extractors in `src/api/extract.rs` (`RequireAdmin`, `RequireAnyRole`, `Tenant<Read|Write|TagsRead|SessionUpdate|Upload>`, `AdminTenant`). The tenant in the path is the **name**, resolved against `tenants.name`.

| Access | Allowed |
| --- | --- |
| Admin (`authorize_admin`) | Admin role. Used by all of `/v6/super-admin` and by the admin writes on a tenant (session create/delete, settings). |
| Any role | Admin, editor, or viewer. Only `/api_versions`. |
| Read inside the tenant | Admin (even when the tenant is not in the token), or the tenant name is in the token and the role is editor or viewer. |
| Read tags | Admin, or in the tenant with the editor role. A viewer does not read tags. |
| Write inside the tenant | Admin, or in the tenant with the editor role. A viewer does not. |
| Session update | Admin, or in the tenant with the editor role, as a write. A viewer, an uploader and a caller that has the tenant but no role do not. The session must belong to the tenant of the address: for the session of another tenant the answer is 404 and nothing is written. |
| Upload (`/alpha/v1` only) | Admin, or in the tenant with the editor or the uploader role. An uploader has no other access. |

Outside one's own tenant, only an admin passes the first check. Everyone else receives 401 `{"result":"unauthorized"}`. On `/alpha/v1` a refusal of these checks is 403 `forbidden` instead: see [Errors of `/alpha/v1`](alpha.md#errors-of-alphav1).

The body extractors (`ValidJson`, `CreateJson`, `ValidQuery`, `ValidPath`) are in `src/api/extract.rs`. Malformed JSON or a wrong type becomes **422** with `detail[]`. The lenient conversions (an integer sent as a string, a bool as `"yes"`) are in `src/schemas/lax.rs`: see [data](data.md#laxrs).
