-- SPDX-FileCopyrightText: 2026 Alan Pipitone
-- SPDX-License-Identifier: AGPL-3.0-or-later

-- The schema `alpha` exists already: the server creates it before it runs the migrations.
-- Every name is written with its schema, so nothing here depends on the search path.

CREATE TYPE alpha.revision_origin AS ENUM ('editor', 'run', 'sync', 'import');
CREATE TYPE alpha.token_role AS ENUM ('admin', 'editor', 'viewer', 'uploader');
CREATE TYPE alpha.blob_kind AS ENUM ('key_frame', 'delta_frame', 'annotation');
CREATE TYPE alpha.blob_codec AS ENUM ('webp_lossless', 'png', 'webp_lossy');
CREATE TYPE alpha.run_trigger AS ENUM ('schedule', 'manual', 'upload');
CREATE TYPE alpha.run_exit AS ENUM ('ok', 'warning', 'critical', 'failed');
CREATE TYPE alpha.platform AS ENUM ('windows', 'linux', 'macos');
CREATE TYPE alpha.browser_engine AS ENUM ('chromium', 'firefox', 'webkit');
CREATE TYPE alpha.span_kind AS ENUM ('run', 'graph', 'function_call', 'group', 'node', 'detail');
CREATE TYPE alpha.span_status AS ENUM ('ok', 'warning', 'critical', 'failed', 'timed_out', 'not_executed');
CREATE TYPE alpha.timing_source AS ENUM ('browser', 'wall');
CREATE TYPE alpha.value_kind AS ENUM ('variable', 'output', 'text', 'console');
CREATE TYPE alpha.screenshot_role AS ENUM ('success', 'failure', 'annotation');
CREATE TYPE alpha.artifact_kind AS ENUM ('video', 'network_log', 'diagnostic_trace');

-- Definitions ---------------------------------------------------------------------------------

CREATE TABLE alpha.testcases (
    id uuid PRIMARY KEY,
    tenant_id integer NOT NULL REFERENCES public.tenants (id) ON DELETE RESTRICT,
    name text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 100),
    head_revision_id uuid,
    created_at timestamptz NOT NULL DEFAULT now(),
    deleted_at timestamptz
);
-- The name of a deleted test case is free again.
CREATE UNIQUE INDEX testcases_tenant_id_name_key ON alpha.testcases (tenant_id, name) WHERE deleted_at IS NULL;

CREATE TABLE alpha.testcase_revisions (
    id uuid PRIMARY KEY,
    testcase_id uuid NOT NULL REFERENCES alpha.testcases (id) ON DELETE CASCADE,
    parent_revision_id uuid REFERENCES alpha.testcase_revisions (id),
    logic_sha256 bytea NOT NULL CHECK (octet_length(logic_sha256) = 32),
    content_sha256 bytea NOT NULL CHECK (octet_length(content_sha256) = 32),
    archive bytea NOT NULL,
    graph jsonb NOT NULL,
    required_capabilities text[] NOT NULL DEFAULT '{}',
    size_bytes bigint NOT NULL CHECK (size_bytes >= 0),
    origin alpha.revision_origin NOT NULL,
    created_by text,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (testcase_id, content_sha256)
);
CREATE INDEX testcase_revisions_logic_idx ON alpha.testcase_revisions (testcase_id, logic_sha256);
ALTER TABLE alpha.testcases
    ADD CONSTRAINT testcases_head_revision_id_fkey FOREIGN KEY (head_revision_id) REFERENCES alpha.testcase_revisions (id);

CREATE TABLE alpha.schedules (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id integer NOT NULL REFERENCES public.tenants (id) ON DELETE RESTRICT,
    testcase_id uuid NOT NULL REFERENCES alpha.testcases (id) ON DELETE CASCADE,
    -- Null: the head revision of the test case.
    revision_id uuid REFERENCES alpha.testcase_revisions (id),
    interval_minutes integer NOT NULL CHECK (interval_minutes > 0),
    timeperiod_id integer REFERENCES public.timeperiods (id) ON DELETE SET NULL,
    -- Null: any place.
    location text,
    enabled boolean NOT NULL DEFAULT true,
    parameters jsonb NOT NULL DEFAULT '{}',
    last_run_at timestamptz,
    next_run_at timestamptz
);
CREATE INDEX schedules_due_idx ON alpha.schedules (enabled, next_run_at);

CREATE TABLE alpha.edit_leases (
    testcase_id uuid PRIMARY KEY REFERENCES alpha.testcases (id) ON DELETE CASCADE,
    holder text NOT NULL,
    client_id text NOT NULL,
    expires_at timestamptz NOT NULL
);

-- Access and places ---------------------------------------------------------------------------

CREATE TABLE alpha.access_tokens (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    -- Null: every tenant.
    tenant_id integer REFERENCES public.tenants (id) ON DELETE CASCADE,
    role alpha.token_role NOT NULL,
    name text NOT NULL,
    token_sha256 bytea NOT NULL UNIQUE CHECK (octet_length(token_sha256) = 32),
    created_by text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL,
    last_used_at timestamptz,
    revoked_at timestamptz
);

CREATE TABLE alpha.tenant_packages (
    tenant_id integer NOT NULL REFERENCES public.tenants (id) ON DELETE CASCADE,
    name text NOT NULL,
    version text NOT NULL,
    sha256 bytea NOT NULL CHECK (octet_length(sha256) = 32),
    PRIMARY KEY (tenant_id, name)
);

CREATE TABLE alpha.runners (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name text NOT NULL UNIQUE,
    -- Null: the shared pool.
    tenant_id integer REFERENCES public.tenants (id) ON DELETE RESTRICT,
    location text NOT NULL DEFAULT 'default',
    slots integer NOT NULL DEFAULT 1 CHECK (slots >= 0),
    enrolment_token_sha256 bytea CHECK (octet_length(enrolment_token_sha256) = 32),
    enrolment_expires_at timestamptz,
    enrolment_used_at timestamptz,
    certificate_sha256 bytea CHECK (octet_length(certificate_sha256) = 32),
    certificate_expires_at timestamptz,
    -- A renewed certificate, until the runner connects with it: an answer that got lost must not
    -- lock the runner out.
    next_certificate_sha256 bytea CHECK (octet_length(next_certificate_sha256) = 32),
    next_certificate_expires_at timestamptz,
    executable_version text,
    runtime_version text,
    capabilities text[] NOT NULL DEFAULT '{}',
    last_seen_at timestamptz,
    created_by text,
    created_at timestamptz NOT NULL DEFAULT now(),
    revoked_at timestamptz
);

CREATE TABLE alpha.sync_state (
    peer_server_id text NOT NULL,
    tenant_id integer NOT NULL REFERENCES public.tenants (id) ON DELETE CASCADE,
    cursor bigint NOT NULL DEFAULT 0,
    last_ok_at timestamptz,
    last_error text,
    PRIMARY KEY (peer_server_id, tenant_id)
);

-- Pictures ------------------------------------------------------------------------------------

CREATE TABLE alpha.blobs (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id integer NOT NULL REFERENCES public.tenants (id) ON DELETE RESTRICT,
    sha256 bytea NOT NULL CHECK (octet_length(sha256) = 32),
    kind alpha.blob_kind NOT NULL,
    -- The frame that a delta frame is the difference from.
    base_blob_id bigint REFERENCES alpha.blobs (id) ON DELETE RESTRICT,
    width integer NOT NULL CHECK (width > 0),
    height integer NOT NULL CHECK (height > 0),
    codec alpha.blob_codec NOT NULL,
    pixels_sha256 bytea NOT NULL CHECK (octet_length(pixels_sha256) = 32),
    data bytea NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (tenant_id, sha256)
);
CREATE INDEX blobs_base_blob_id_idx ON alpha.blobs (base_blob_id) WHERE base_blob_id IS NOT NULL;

-- Runs ----------------------------------------------------------------------------------------
-- Seven tables, each one partitioned by month on `started_at`, which every row copies from its
-- run. A month of runs is so dropped as seven partitions, with no row left behind. The server
-- makes the partitions; none is made here.

CREATE TABLE alpha.runs (
    id uuid NOT NULL,
    tenant_id integer NOT NULL REFERENCES public.tenants (id) ON DELETE RESTRICT,
    testcase_id uuid NOT NULL REFERENCES alpha.testcases (id),
    revision_id uuid NOT NULL REFERENCES alpha.testcase_revisions (id),
    schedule_id bigint REFERENCES alpha.schedules (id) ON DELETE SET NULL,
    trigger alpha.run_trigger NOT NULL,
    server_id text NOT NULL,
    hostname text NOT NULL,
    -- Null: a local run.
    runner_id bigint REFERENCES alpha.runners (id) ON DELETE SET NULL,
    location text,
    runner_identity text,
    started_at timestamptz NOT NULL,
    utc_offset_minutes smallint NOT NULL DEFAULT 0 CHECK (utc_offset_minutes BETWEEN -840 AND 840),
    duration_us bigint NOT NULL CHECK (duration_us >= 0),
    exit alpha.run_exit NOT NULL,
    state smallint NOT NULL CHECK (state BETWEEN 0 AND 3),
    error_code text,
    error_message text,
    -- The parameters by name; the value of a secret is "***".
    arguments jsonb NOT NULL DEFAULT '{}',
    -- The next columns are null for a run that was refused before it started.
    runtime_version text,
    platform alpha.platform,
    browser alpha.browser_engine,
    browser_version text,
    viewport_width integer,
    viewport_height integer,
    scale_factor real,
    PRIMARY KEY (id, started_at)
) PARTITION BY RANGE (started_at);
CREATE INDEX runs_testcase_id_idx ON alpha.runs (testcase_id, started_at DESC);
CREATE INDEX runs_tenant_id_idx ON alpha.runs (tenant_id, started_at DESC);
CREATE INDEX runs_not_ok_idx ON alpha.runs (tenant_id, started_at DESC) WHERE exit <> 'ok';

CREATE TABLE alpha.run_spans (
    run_id uuid NOT NULL,
    -- Number of the span inside the run, in creation order, from 1.
    span_id integer NOT NULL CHECK (span_id >= 1),
    parent_span_id integer,
    kind alpha.span_kind NOT NULL,
    graph_ref text,
    -- The item of the definition: the same across runs, also after a rename.
    item_ref text NOT NULL,
    name text NOT NULL,
    iteration text[] NOT NULL DEFAULT '{}',
    -- The four columns of the times are null for a span that was not executed.
    start_offset_us bigint,
    wall_us bigint,
    duration_us bigint,
    timing_source alpha.timing_source,
    status alpha.span_status NOT NULL,
    warning_ms double precision,
    critical_ms double precision,
    timeout_ms double precision,
    error_code text,
    error_message text,
    attributes jsonb,
    started_at timestamptz NOT NULL,
    PRIMARY KEY (run_id, span_id, started_at),
    FOREIGN KEY (run_id, started_at) REFERENCES alpha.runs (id, started_at) ON DELETE CASCADE
) PARTITION BY RANGE (started_at);
CREATE INDEX run_spans_item_ref_idx ON alpha.run_spans (item_ref, started_at);

CREATE TABLE alpha.run_span_metrics (
    run_id uuid NOT NULL,
    span_id integer NOT NULL,
    -- The runtime names the metrics, and some names hold a name of the user (`mark.<name>`).
    name text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 200),
    value double precision NOT NULL,
    started_at timestamptz NOT NULL,
    PRIMARY KEY (run_id, span_id, name, started_at),
    FOREIGN KEY (run_id, span_id, started_at) REFERENCES alpha.run_spans (run_id, span_id, started_at) ON DELETE CASCADE
) PARTITION BY RANGE (started_at);

CREATE TABLE alpha.run_values (
    run_id uuid NOT NULL,
    seq integer NOT NULL,
    span_id integer,
    kind alpha.value_kind NOT NULL,
    name text NOT NULL,
    -- A type of the type system of the test cases, for example `string` or `list<integer>`.
    data_type text NOT NULL,
    value jsonb NOT NULL,
    offset_us bigint NOT NULL CHECK (offset_us >= 0),
    truncated boolean NOT NULL DEFAULT false,
    started_at timestamptz NOT NULL,
    PRIMARY KEY (run_id, seq, started_at),
    FOREIGN KEY (run_id, started_at) REFERENCES alpha.runs (id, started_at) ON DELETE CASCADE
) PARTITION BY RANGE (started_at);

CREATE TABLE alpha.run_span_screenshots (
    run_id uuid NOT NULL,
    span_id integer NOT NULL,
    role alpha.screenshot_role NOT NULL,
    blob_id bigint NOT NULL REFERENCES alpha.blobs (id) ON DELETE RESTRICT,
    -- x, y, width, height of the control in the picture.
    control_rect integer[] CHECK (cardinality(control_rect) = 4),
    started_at timestamptz NOT NULL,
    PRIMARY KEY (run_id, span_id, role, started_at),
    FOREIGN KEY (run_id, span_id, started_at) REFERENCES alpha.run_spans (run_id, span_id, started_at) ON DELETE CASCADE
) PARTITION BY RANGE (started_at);
-- For the sweep that deletes the pictures no run shows any more.
CREATE INDEX run_span_screenshots_blob_id_idx ON alpha.run_span_screenshots (blob_id);

CREATE TABLE alpha.run_artifacts (
    id uuid NOT NULL,
    run_id uuid NOT NULL,
    kind alpha.artifact_kind NOT NULL,
    content_type text NOT NULL,
    size_bytes bigint NOT NULL CHECK (size_bytes >= 0),
    sha256 bytea NOT NULL CHECK (octet_length(sha256) = 32),
    started_at timestamptz NOT NULL,
    PRIMARY KEY (id, started_at),
    UNIQUE (run_id, kind, started_at),
    FOREIGN KEY (run_id, started_at) REFERENCES alpha.runs (id, started_at) ON DELETE CASCADE
) PARTITION BY RANGE (started_at);

CREATE TABLE alpha.run_artifact_chunks (
    artifact_id uuid NOT NULL,
    seq integer NOT NULL CHECK (seq >= 0),
    -- At most 4 MiB, so an artifact is streamed in and out and never held whole in memory.
    data bytea NOT NULL CHECK (octet_length(data) <= 4194304),
    started_at timestamptz NOT NULL,
    PRIMARY KEY (artifact_id, seq, started_at),
    FOREIGN KEY (artifact_id, started_at) REFERENCES alpha.run_artifacts (id, started_at) ON DELETE CASCADE
) PARTITION BY RANGE (started_at);
