//! Which GitHub credential a sync reads with, and the repository's binding
//! to it (gears-rust#5970).
//!
//! A sync request may name a secret in the credential store. The secret is
//! read as the caller when the sync is requested, so the credential store's
//! own rules decide whether the caller may use it, and the sync reads GitHub
//! with that token only: a token that cannot read the repository fails the
//! sync, and no other token is tried.
//!
//! A credential a request names is kept on the sync's session
//! (`gm_sync_sessions.credential_key`) as a candidate
//! (`credential_key_is_candidate`). Discovery binds it, clearing the flag,
//! once it has read the repository with it, before any later phase runs; a
//! binding that cannot be written fails the sync. The repository is bound to
//! the key of its newest session that is not a candidate. A sync that took its credential from the binding writes
//! nothing. A later sync that names no credential keeps using the bound one,
//! so a repository a tenant bound to its own credential is never read without
//! it, and one not bound syncs without a token, so a secret GitHub refused is
//! not tried again. A resume names the credential of the session it resumes,
//! so a sync stopped before Discovery resumes with the credential it named,
//! a switch to a new one included (gears-rust#6210).

use std::sync::Arc;

use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::{EnqueueScopes, Service, actions};
use crate::domain::error::DomainError;
use crate::domain::ports::github::GithubPort;
use crate::domain::sync::mirror_worker::JobSession;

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

    /// The key of the credential a sync of `repo_full_name` reads with: the
    /// one the request names; else the one the repository is bound to; else
    /// none, for no token.
    ///
    /// # Errors
    /// `Forbidden` and `Database` as the session table answers.
    pub(super) async fn sync_credential_key(
        &self,
        scopes: &EnqueueScopes,
        repo_full_name: &str,
        requested: Option<String>,
    ) -> Result<Option<String>, DomainError> {
        if requested.is_some() {
            return Ok(requested);
        }
        Ok(self
            .sync_sessions
            .find_latest_bound(&scopes.session, repo_full_name)
            .await?
            .and_then(|session| session.credential_key))
    }

    /// The client that reads GitHub with the secret stored under
    /// `credential_key`, read from the store now; `None`, the service's own
    /// client, for no key.
    ///
    /// # Errors
    /// `Validation` when the key names a secret the caller cannot read, or
    /// when this gear has no credential store; `Forbidden` and
    /// `Unavailable` as the store answers.
    pub(super) async fn credential_client(
        &self,
        ctx: &SecurityContext,
        credential_key: Option<&str>,
    ) -> Result<Option<Arc<dyn GithubPort>>, DomainError> {
        let Some(credential_key) = credential_key else {
            return Ok(None);
        };
        let Some(credentials) = self.credentials.as_ref() else {
            return Err(DomainError::Validation {
                field: "credential_key".to_owned(),
                message:
                    "this github-mirror has no credential store to read a named credential from"
                        .to_owned(),
            });
        };
        Ok(Some(credentials.client_for(ctx, credential_key).await?))
    }

    /// The client a sync reads GitHub with.
    pub(super) fn github_for(&self, github: Option<&Arc<dyn GithubPort>>) -> Arc<dyn GithubPort> {
        github.map_or_else(|| Arc::clone(&self.github), Arc::clone)
    }

    /// The session Discovery writes once it has read the repository: the
    /// repository id, and the binding of a candidate key, so later syncs keep
    /// using it; `None` without a session. Written in the session scope, the
    /// one `start_session` wrote the same row in.
    ///
    /// # Errors
    /// `Forbidden` and the like when the caller may not write the session.
    pub(super) async fn job_session(
        &self,
        ctx: &SecurityContext,
        session_id: Option<Uuid>,
        credential_key_is_candidate: bool,
    ) -> Result<Option<JobSession>, DomainError> {
        let Some(session_id) = session_id else {
            return Ok(None);
        };
        Ok(Some(JobSession {
            sync_sessions: Arc::clone(&self.sync_sessions),
            scope: self.session_scope(ctx, actions::UPSERT).await?,
            session_id,
            binds_credential: credential_key_is_candidate,
        }))
    }
}
