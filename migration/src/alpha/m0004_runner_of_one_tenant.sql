-- A runner serves one tenant, from its creation to its revocation. The runners that served every
-- tenant are taken away: each machine is registered again for one tenant and enrols with a new key.
DELETE FROM alpha.runners WHERE tenant_id IS NULL;
ALTER TABLE alpha.runners ALTER COLUMN tenant_id SET NOT NULL;
