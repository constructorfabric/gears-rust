//! Which GitHub credential a sync reads with, and the repository's binding
//! to it (gears-rust#5970).
//!
//! A sync request may name a secret in the credential store. The secret is
//! read as the caller when the sync is requested, so the credential store's
//! own rules decide whether the caller may use it, and the sync reads GitHub
//! with that token only: a token that cannot read the repository fails the
//! sync, and no other token is tried.
//!
//! A sync whose Discovery read the repository binds it to the credential its
//! request named (`gm_repo_sync_status.credential_key`) before any later phase
//! runs; a binding that cannot be written fails the sync. A sync that took its
//! credential from the binding writes nothing, so a run that started before a
//! newer binding cannot put the older one back. A later sync that names no
//! credential, a resume included, keeps using the bound one, so a repository
//! a tenant bound to its own credential is never read without it. A
//! repository not bound yet uses the credential the last accepted sync asked
//! for (`gm_repo_sync_status.credential_key_pending`), so a sync stopped
//! before Discovery resumes with it (gears-rust#6210), and binds it only
//! while no other sync has bound the repository meanwhile; one that never had
//! a credential syncs without a token.

use std::sync::Arc;

use github_mirror_sdk::CredentialRef;
use toolkit_macros::domain_model;
use toolkit_security::{AccessScope, SecurityContext};

use super::{EnqueueScopes, Service, actions};
use crate::domain::error::DomainError;
use crate::domain::ports::github::GithubPort;
use crate::domain::sync::mirror_worker::CredentialBinding;

/// The credential one sync reads GitHub with.
///
/// The default is no token: no reference, and the service's own client.
#[domain_model]
#[derive(Clone, Default)]
pub struct SyncCredential {
    /// The secret the sync was asked to use; `None` for no token.
    pub reference: Option<CredentialRef>,
    /// The client that reads with it; `None` for the service's own client.
    pub(crate) github: Option<Arc<dyn GithubPort>>,
    /// Whether a sync's request named it, this one's or that of a sync
    /// stopped before Discovery. A credential taken from the repository's
    /// binding is already saved and is not written again.
    pub(crate) named_by_request: bool,
    /// Whether it was taken from `credential_key_pending`: Discovery then
    /// binds it only while the repository is still unbound.
    pub(crate) from_pending_key: bool,
}

/// Only the reference is shown: the client holds the token.
impl std::fmt::Debug for SyncCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncCredential")
            .field("reference", &self.reference)
            .finish_non_exhaustive()
    }
}

impl SyncCredential {
    /// The key the repository is bound to once this credential has read it;
    /// `None` for no token.
    #[must_use]
    pub fn key(&self) -> Option<&str> {
        self.reference.as_ref().map(|r| r.key.as_str())
    }
}

/// The reference a request names, checked before the store is asked.
///
/// # Errors
/// `Validation` when it names another tenant than the caller's.
fn own_reference(
    ctx: &SecurityContext,
    reference: CredentialRef,
) -> Result<CredentialRef, DomainError> {
    if reference.tenant_id != ctx.subject_tenant_id() {
        return Err(DomainError::Validation {
            field: "credential_tenant_id".to_owned(),
            message: "a sync may name only a credential of the caller's own tenant".to_owned(),
        });
    }
    Ok(reference)
}

impl Service {
    /// Hand the service the clients a sync takes when its request names a
    /// credential. Without them such a request is refused.
    #[must_use]
    pub fn with_credentials(
        mut self,
        credentials: Arc<dyn crate::domain::ports::credentials::GithubCredentials>,
    ) -> Self {
        self.credentials = Some(credentials);
        self
    }

    /// The credential a sync of `repo_full_name` reads with: the one the
    /// request names, else the one the repository is bound to, else the one
    /// the last accepted sync asked for, else no token. A named or saved
    /// credential is read from the store now, once for this sync.
    ///
    /// # Errors
    /// `Validation` when the reference names another tenant or a secret the
    /// caller cannot read, or when this gear has no credential store;
    /// `Forbidden`, `Unavailable` and `Database` as the store and the
    /// run-status table answer.
    pub(super) async fn sync_credential(
        &self,
        ctx: &SecurityContext,
        scopes: &EnqueueScopes,
        repo_full_name: &str,
        requested: Option<CredentialRef>,
    ) -> Result<SyncCredential, DomainError> {
        if requested.is_some() {
            let mut credential = self.named_credential(ctx, requested).await?;
            credential.named_by_request = true;
            return Ok(credential);
        }
        let Some((key, from_pending_key)) = self
            .find_credential_key(&scopes.repo_status, repo_full_name)
            .await?
        else {
            return Ok(SyncCredential::default());
        };
        let reference = CredentialRef {
            tenant_id: ctx.subject_tenant_id(),
            key,
        };
        let mut credential = self.named_credential(ctx, Some(reference)).await?;
        credential.named_by_request = from_pending_key;
        credential.from_pending_key = from_pending_key;
        Ok(credential)
    }

    /// The credential `reference` names, read from the store now; the
    /// default, which reads GitHub without a token, when it names none.
    ///
    /// # Errors
    /// `Validation` when the reference names another tenant or a secret the
    /// caller cannot read, or when this gear has no credential store;
    /// `Forbidden` and `Unavailable` as the store answers.
    pub(super) async fn named_credential(
        &self,
        ctx: &SecurityContext,
        reference: Option<CredentialRef>,
    ) -> Result<SyncCredential, DomainError> {
        let Some(reference) = reference else {
            return Ok(SyncCredential::default());
        };
        let reference = own_reference(ctx, reference)?;
        let Some(credentials) = self.credentials.as_ref() else {
            return Err(DomainError::Validation {
                field: "credential_key".to_owned(),
                message:
                    "this github-mirror has no credential store to read a named credential from"
                        .to_owned(),
            });
        };
        let github = credentials.client_for(ctx, &reference).await?;
        Ok(SyncCredential {
            reference: Some(reference),
            github: Some(github),
            named_by_request: false,
            from_pending_key: false,
        })
    }

    /// The credential key saved for the repository in the caller's tenant:
    /// the bound one, else the one the last accepted sync asked for, which
    /// Discovery still has to bind (`true`).
    async fn find_credential_key(
        &self,
        scope: &AccessScope,
        repo_full_name: &str,
    ) -> Result<Option<(String, bool)>, DomainError> {
        let Some(status) = self.repo_sync_status.find(scope, repo_full_name).await? else {
            return Ok(None);
        };
        Ok(match status.credential_key {
            Some(bound) => Some((bound, false)),
            None => status
                .credential_key_pending
                .map(|requested| (requested, true)),
        })
    }

    /// The client a sync reads GitHub with.
    pub(super) fn github_for(&self, credential: Option<&SyncCredential>) -> Arc<dyn GithubPort> {
        credential
            .and_then(|credential| credential.github.clone())
            .unwrap_or_else(|| Arc::clone(&self.github))
    }

    /// What Discovery writes once `credential` has read the repository, so
    /// later syncs keep using it; `None` for no token, and for a credential
    /// the request did not name, which bind nothing.
    ///
    /// # Errors
    /// `Forbidden` and the like when the caller may not write the run status.
    pub(super) async fn credential_binding(
        &self,
        ctx: &SecurityContext,
        credential: Option<&SyncCredential>,
    ) -> Result<Option<CredentialBinding>, DomainError> {
        let Some(credential) = credential.filter(|credential| credential.named_by_request) else {
            return Ok(None);
        };
        let Some(key) = credential.key() else {
            return Ok(None);
        };
        Ok(Some(CredentialBinding {
            repo_sync_status: Arc::clone(&self.repo_sync_status),
            scope: self.repo_status_scope(ctx, actions::UPSERT).await?,
            key: key.to_owned(),
            only_if_empty: credential.from_pending_key,
        }))
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a panic in these tests is the failure report"
)]
mod tests {
    use uuid::Uuid;

    use super::*;

    fn caller(tenant: Uuid) -> SecurityContext {
        SecurityContext::builder()
            .subject_id(Uuid::new_v4())
            .subject_tenant_id(tenant)
            .build()
            .unwrap()
    }

    #[test]
    fn a_reference_to_another_tenant_is_refused() {
        let reference = CredentialRef {
            tenant_id: Uuid::new_v4(),
            key: "github".to_owned(),
        };

        let err = own_reference(&caller(Uuid::new_v4()), reference).unwrap_err();

        assert!(
            matches!(err, DomainError::Validation { ref field, .. } if field == "credential_tenant_id"),
            "{err:?}"
        );
    }

    #[test]
    fn a_reference_to_the_callers_tenant_passes() {
        let tenant = Uuid::new_v4();
        let reference = CredentialRef {
            tenant_id: tenant,
            key: "github".to_owned(),
        };

        assert_eq!(
            own_reference(&caller(tenant), reference.clone()).unwrap(),
            reference
        );
    }

    #[test]
    fn debug_shows_the_reference_and_not_the_client() {
        let credential = SyncCredential {
            reference: Some(CredentialRef {
                tenant_id: Uuid::nil(),
                key: "github".to_owned(),
            }),
            github: None,
            named_by_request: true,
            from_pending_key: false,
        };

        let shown = format!("{credential:?}");

        assert!(shown.contains("github"), "{shown}");
        assert!(!shown.contains("github:"), "{shown}");
    }
}
