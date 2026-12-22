-- SPDX-FileCopyrightText: 2026 Alan Pipitone
-- SPDX-License-Identifier: AGPL-3.0-or-later

-- The token of a runner is declared in runners.json and has no end: it works once.
ALTER TABLE alpha.runners DROP COLUMN IF EXISTS enrolment_expires_at;
