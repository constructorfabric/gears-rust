//! Custom-metadata queries and the atomic patch operation.

use time::OffsetDateTime;
use toolkit_db::secure::TxConfig;
use toolkit_security::AccessScope;
use uuid::Uuid;

use file_storage_sdk::CustomMetadataEntry;
use file_storage_sdk::CustomMetadataPatch;

use crate::domain::audit::AuditEntry;
use crate::domain::error::DomainError;
use crate::infra::storage::store::Store;

impl Store {
    /// List custom-metadata entries of a file, ordered by key.
    pub async fn list_metadata(
        &self,
        file_id: Uuid,
    ) -> Result<Vec<CustomMetadataEntry>, DomainError> {
        let conn = self.db.conn()?;
        self.repos
            .metadata
            .list(&conn, &AccessScope::allow_all(), file_id)
            .await
    }

    /// Bump `meta_version` and apply a JSON-merge patch in a single transaction,
    /// writing the audit row in the same transaction.
    ///
    /// Returns `false` when `expected_meta_version` does not match the current row.
    pub async fn patch_metadata_atomic(
        &self,
        scope: &AccessScope,
        file_id: Uuid,
        expected_meta_version: Option<i64>,
        patch: CustomMetadataPatch,
        now: OffsetDateTime,
        audit: AuditEntry,
    ) -> Result<bool, DomainError> {
        self.db
            .transaction_with_config(TxConfig::read_write().with_retry(), async |tx| {
                let bumped = self
                    .repos
                    .files
                    .touch_meta(tx, scope, file_id, expected_meta_version, now)
                    .await?;
                if !bumped {
                    return Ok(false);
                }
                for (key, value) in &patch.entries {
                    match value {
                        Some(v) => {
                            self.repos
                                .metadata
                                .upsert(tx, &AccessScope::allow_all(), file_id, key, v, now)
                                .await?;
                        }
                        None => {
                            self.repos
                                .metadata
                                .delete_key(tx, &AccessScope::allow_all(), file_id, key)
                                .await?;
                        }
                    }
                }
                self.repos.audit.insert(tx, &audit).await?;
                Ok(true)
            })
            .await
    }
}
