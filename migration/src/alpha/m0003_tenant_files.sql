-- SPDX-FileCopyrightText: 2026 Alan Pipitone
-- SPDX-License-Identifier: AGPL-3.0-or-later

-- The files that the file parameters of the test cases of a tenant get, by name. A run gets the
-- ones that its test case declares. No route of the API gives the content back.
CREATE TABLE alpha.tenant_files (
    tenant_id integer NOT NULL REFERENCES public.tenants (id) ON DELETE CASCADE,
    name text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 100),
    -- The name of the file on the machine of a run: never a path.
    file_name text NOT NULL CHECK (octet_length(file_name) BETWEEN 1 AND 255 AND file_name !~ '[/\\]' AND file_name NOT IN ('.', '..')),
    sha256 bytea NOT NULL CHECK (octet_length(sha256) = 32),
    size_bytes bigint NOT NULL CHECK (size_bytes BETWEEN 1 AND 10485760),
    content bytea NOT NULL CHECK (octet_length(content) = size_bytes),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, name)
);
