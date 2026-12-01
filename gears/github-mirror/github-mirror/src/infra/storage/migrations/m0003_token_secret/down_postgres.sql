ALTER TABLE gm_active_syncs DROP COLUMN token_secret_key;

ALTER TABLE gm_active_syncs DROP COLUMN token_secret_tenant_id;

ALTER TABLE gm_repo_sync_status DROP COLUMN token_secret_key;

ALTER TABLE gm_repo_sync_status DROP COLUMN token_secret_tenant_id;
