-- SPDX-FileCopyrightText: 2026 Alan Pipitone
-- SPDX-License-Identifier: AGPL-3.0-or-later

-- The bytes of a picture, so that the count of what a tenant stores does not read the pictures.
-- The database computes it from `data`, for the pictures that exist too.
ALTER TABLE alpha.blobs ADD COLUMN IF NOT EXISTS size_bytes bigint GENERATED ALWAYS AS (octet_length(data)) STORED;
