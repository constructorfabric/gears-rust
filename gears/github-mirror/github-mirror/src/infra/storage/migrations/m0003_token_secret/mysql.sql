ALTER TABLE gm_repo_sync_status ADD COLUMN token_secret_tenant_id BINARY(16);

ALTER TABLE gm_repo_sync_status ADD COLUMN token_secret_key VARCHAR(255);

ALTER TABLE gm_active_syncs ADD COLUMN token_secret_tenant_id BINARY(16);

ALTER TABLE gm_active_syncs ADD COLUMN token_secret_key VARCHAR(255);
