ALTER TABLE gm_repo_sync_status ADD COLUMN token_secret_tenant_id TEXT;

ALTER TABLE gm_repo_sync_status ADD COLUMN token_secret_key TEXT;

ALTER TABLE gm_active_syncs ADD COLUMN token_secret_tenant_id TEXT;

ALTER TABLE gm_active_syncs ADD COLUMN token_secret_key TEXT;
