-- SPDX-FileCopyrightText: 2026 Alan Pipitone
-- SPDX-License-Identifier: AGPL-3.0-or-later

-- The values of the parameters of the test cases of a tenant that are not secret, by name. The
-- parameters of a schedule are over them. The secret ones are in the secrets store.
CREATE TABLE alpha.tenant_parameters (
    tenant_id integer PRIMARY KEY REFERENCES public.tenants (id) ON DELETE CASCADE,
    parameters jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(parameters) = 'object')
);

-- The text of requirements.txt of a revision, so that the scheduler checks the packages of a run
-- against the allow list of its tenant without unpacking the archive. Null: the test case has no
-- requirements.txt, or the revision was stored before this column.
ALTER TABLE alpha.testcase_revisions ADD COLUMN requirements text;
