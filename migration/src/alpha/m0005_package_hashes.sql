-- A package of an allow list may have several files, one for each kind of runner: it keeps the
-- SHA-256 of each of them, at most 256. The values of before are carried over. A check cannot look
-- inside an array, so the server checks that each value has 32 bytes.
ALTER TABLE alpha.tenant_packages ADD COLUMN hashes bytea[];
UPDATE alpha.tenant_packages SET hashes = ARRAY[sha256];
ALTER TABLE alpha.tenant_packages
    ALTER COLUMN hashes SET NOT NULL,
    ADD CONSTRAINT tenant_packages_hashes_check CHECK (array_ndims(hashes) = 1 AND cardinality(hashes) BETWEEN 1 AND 256),
    DROP COLUMN sha256;
