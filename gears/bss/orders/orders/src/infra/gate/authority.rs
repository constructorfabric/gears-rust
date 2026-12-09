//! The commercial service authority (D-194, DESIGN `#contract-08-commercial-service-authorization`;
//! Q13): the gate reads Pricing and Products as the Orders service principal configured for the
//! seller, never as the buyer. The principal comes from the platform `AuthN` S2S path,
//! `AuthNResolverApi::exchange_client_credentials`, the call mini-chat makes for its OAGW
//! provisioning context (`gears/mini-chat/mini-chat/src/gear.rs`): the context comes from the
//! issued `ClientCredentialsResult` (its identity, the issued token as its bearer), never a
//! hand-built one.
//!
//! The token inside the context is never logged or persisted: logs name the seller and the error
//! kind only.
use crate::config::CommercialIdentityConfig;
use async_trait::async_trait;
use authn_resolver_sdk::{
    AuthNResolverApi, ClientCredentialsOutcome, ClientCredentialsRequest, RejectionReason,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration as StdDuration;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use toolkit_security::SecurityContext;
use uuid::Uuid;

/// The platform service-subject type every commercial principal must carry (D-194 R08).
pub const SERVICE_SUBJECT_TYPE: &str = toolkit_gts::gts_id!("cf.core.security.subject_service.v1~");

/// The baseline deadline of the one `AuthN` exchange per `PricingCatalogReads::read_lines` call:
/// the baseline of a gate port (250 ms; D-231 item 5 is unratified), so a hung `IdP` cannot stall
/// an assessment (F03 §3.3). `gate.authority_exchange_deadline_ms` overrides it.
pub const AUTHORITY_EXCHANGE_DEADLINE: StdDuration = StdDuration::from_millis(250);

/// The most sellers a [`WarnOnce`] remembers; past it nothing more is inserted or warned.
const WARNED_CAP: usize = 10_000;

/// A once-per-seller-per-process warning gate with a bounded memory.
#[derive(Debug, Default)]
pub struct WarnOnce {
    seen: parking_lot::Mutex<BTreeSet<Uuid>>,
    exhausted: AtomicBool,
}

impl WarnOnce {
    /// Whether this is the first call for `seller` (the caller should warn). Once
    /// [`WARNED_CAP`] sellers are remembered it returns `false` for every new seller and logs
    /// once that suppression is exhausted.
    pub fn first(&self, seller: Uuid) -> bool {
        let mut seen = self.seen.lock();
        if seen.contains(&seller) {
            return false;
        }
        if seen.len() >= WARNED_CAP {
            drop(seen);
            if !self.exhausted.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    target: "orders.gate.authority",
                    cap = WARNED_CAP,
                    "authority warning suppression is exhausted; further sellers are not warned about"
                );
            }
            return false;
        }
        seen.insert(seller);
        true
    }
}

/// Why no service context exists for a seller.
#[derive(Debug, thiserror::Error)]
pub enum AuthorityError {
    /// No commercial identity is configured for the seller (`gate.commercial_identities`).
    #[error("no commercial identity is provisioned for the seller")]
    NotProvisioned,
    /// The exchange answered a principal that is not a service subject of the seller tenant
    /// (D-194 R08): the configured identity is misprovisioned.
    #[error("the exchanged principal is not a service subject of the seller tenant")]
    Misprovisioned,
    /// The identity provider rejected the configured credentials.
    #[error("the commercial identity's credentials were rejected")]
    Rejected(RejectionReason),
    /// The `AuthN` resolver failed the client-credentials exchange, or answered an unusable
    /// result.
    #[error("commercial identity exchange failed")]
    Exchange(#[source] CanonicalError),
    /// The `AuthN` resolver or the identity provider is unavailable.
    #[error("the AuthN resolver is unavailable")]
    Unavailable,
    /// The exchange did not answer within the gate's authority deadline
    /// (`gate.authority_exchange_deadline_ms`).
    #[error("the commercial identity exchange timed out")]
    Deadline,
}

/// The seller-scoped Orders service principal (D-194).
#[async_trait]
pub trait CommercialAuthority: Send + Sync {
    /// The authenticated Orders service principal configured for `seller_tenant_id`.
    ///
    /// # Errors
    /// [`AuthorityError::NotProvisioned`] when no identity is configured for the seller; the
    /// exchange failures otherwise.
    async fn service_context(
        &self,
        seller_tenant_id: Uuid,
    ) -> Result<SecurityContext, AuthorityError>;
}

/// Bounds every exchange of the wrapped authority by one deadline, so a hung `IdP` stalls no
/// caller: the catalog reads, the phase-A attempt freeze and the phase-B re-exchange all share
/// the one bound. Precedent: the per-port deadline of `Budget::bounded`; the platform has none
/// for `exchange_client_credentials` (mini-chat calls it on a startup path).
pub struct DeadlineAuthority {
    inner: Arc<dyn CommercialAuthority>,
    deadline: StdDuration,
}

impl DeadlineAuthority {
    /// `inner`, each exchange bounded by `deadline`.
    #[must_use]
    pub fn new(inner: Arc<dyn CommercialAuthority>, deadline: StdDuration) -> Self {
        Self { inner, deadline }
    }
}

#[async_trait]
impl CommercialAuthority for DeadlineAuthority {
    async fn service_context(&self, seller: Uuid) -> Result<SecurityContext, AuthorityError> {
        tokio::time::timeout(self.deadline, self.inner.service_context(seller))
            .await
            .map_err(|_elapsed| AuthorityError::Deadline)?
    }
}

/// The production authority until commercial grants exist: every seller is not provisioned.
#[derive(Debug, Clone, Copy, Default)]
pub struct NotProvisioned;

#[async_trait]
impl CommercialAuthority for NotProvisioned {
    async fn service_context(&self, _seller: Uuid) -> Result<SecurityContext, AuthorityError> {
        Err(AuthorityError::NotProvisioned)
    }
}

/// The `AuthN` client-credentials authority over `gate.commercial_identities`, keyed by seller.
/// Every call asks the contract; reuse of an issued token is the `AuthN` side's (the plugin's
/// S2S token cache, and the SDK cache when the resolver is remote), so this authority keeps no
/// context of its own. Each submit phase resolves its own context (D-194).
pub struct AuthnAuthority {
    resolver: Arc<dyn AuthNResolverApi>,
    identities: BTreeMap<Uuid, CommercialIdentityConfig>,
    /// Sellers already warned about a failed exchange (one warning per seller per process).
    warned: WarnOnce,
}

impl std::fmt::Debug for AuthnAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The secrets are never printed.
        f.debug_struct("AuthnAuthority")
            .field("sellers", &self.identities.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl AuthnAuthority {
    /// An authority presenting `identities` (one per seller; `GateConfig::validate` rejects a
    /// duplicate) through `resolver`.
    #[must_use]
    pub fn new(
        resolver: Arc<dyn AuthNResolverApi>,
        identities: &[CommercialIdentityConfig],
    ) -> Self {
        Self {
            resolver,
            identities: identities
                .iter()
                .map(|i| (i.seller_tenant_id, i.clone()))
                .collect(),
            warned: WarnOnce::default(),
        }
    }
}

#[async_trait]
impl CommercialAuthority for AuthnAuthority {
    async fn service_context(
        &self,
        seller_tenant_id: Uuid,
    ) -> Result<SecurityContext, AuthorityError> {
        let identity = self
            .identities
            .get(&seller_tenant_id)
            .ok_or(AuthorityError::NotProvisioned)?;
        let ctx = self.exchange(seller_tenant_id, identity).await?;
        // D-194 R08: the trusted result supplies the subject's tenant and type; the seller's
        // principal is a service subject homed in the seller tenant, as phase B compares
        // (`submit.rs` `commercial_subject`). Nothing of the context is logged but the seller.
        let wrong_tenant = ctx.subject_tenant_id() != seller_tenant_id;
        let wrong_type = ctx.subject_type() != Some(SERVICE_SUBJECT_TYPE);
        if wrong_tenant || wrong_type {
            // Which check failed, by ids and the expected type GTS id only; never the token nor
            // the exchanged subject's own claims.
            let mismatch = match (wrong_tenant, wrong_type) {
                (true, true) => "tenant-and-subject-type",
                (true, false) => "tenant",
                (false, _) => "subject-type",
            };
            if self.warned.first(seller_tenant_id) {
                tracing::warn!(
                    target: "orders.gate.authority",
                    seller_tenant_id = %seller_tenant_id,
                    mismatch,
                    expected_subject_type = SERVICE_SUBJECT_TYPE,
                    "the seller's commercial identity exchanged a principal that is not a \
                     service subject of the seller tenant; refused (D-194)"
                );
            }
            return Err(AuthorityError::Misprovisioned);
        }
        Ok(ctx)
    }
}

impl AuthnAuthority {
    /// One exchange for `identity`: the issued context, or why there is none. Only the failure's
    /// kind is logged, once per seller: the error text may echo identity-provider detail.
    async fn exchange(
        &self,
        seller_tenant_id: Uuid,
        identity: &CommercialIdentityConfig,
    ) -> Result<SecurityContext, AuthorityError> {
        // `GateConfig::validate` checked the scopes; a list it let through is valid here.
        let scopes = identity
            .scope_set()
            .map_err(|_| AuthorityError::Misprovisioned)?;
        let request = ClientCredentialsRequest::new(
            identity.client_id.clone(),
            identity.client_secret.clone(),
        )
        .with_scopes(scopes);
        let outcome = self
            .resolver
            .exchange_client_credentials(PlatformSecurityContext::outbound_marker(), request)
            .await;
        let failure = match outcome {
            Ok(ClientCredentialsOutcome::Issued(result)) => match result.security_context() {
                Ok(ctx) => return Ok(ctx),
                Err(unusable) => AuthorityError::Exchange(unusable),
            },
            Ok(ClientCredentialsOutcome::Rejected(rejection)) => {
                AuthorityError::Rejected(rejection.reason)
            }
            Ok(_) => AuthorityError::Exchange(
                CanonicalError::internal("unknown client-credentials outcome").create(),
            ),
            Err(
                CanonicalError::ServiceUnavailable { .. } | CanonicalError::DeadlineExceeded { .. },
            ) => AuthorityError::Unavailable,
            Err(other) => AuthorityError::Exchange(other),
        };
        if self.warned.first(seller_tenant_id) {
            tracing::warn!(
                target: "orders.gate.authority",
                seller_tenant_id = %seller_tenant_id,
                kind = failure_kind(&failure),
                "commercial identity exchange failed"
            );
        }
        Err(failure)
    }
}

fn failure_kind(failure: &AuthorityError) -> &'static str {
    match failure {
        AuthorityError::Rejected(reason) => reason.as_str(),
        AuthorityError::Exchange(error) => error.title(),
        AuthorityError::Unavailable => "service-unavailable",
        AuthorityError::NotProvisioned
        | AuthorityError::Misprovisioned
        | AuthorityError::Deadline => "other",
    }
}

/// The production authority for `identities`: [`NotProvisioned`] when the list is empty,
/// [`AuthnAuthority`] over `resolver` otherwise.
///
/// # Errors
/// Identities are configured but no `AuthNResolverApi` is published: a configured seller
/// would silently stay unprovisioned, so the gear refuses to start.
pub fn commercial_authority(
    resolver: Option<Arc<dyn AuthNResolverApi>>,
    identities: &[CommercialIdentityConfig],
) -> anyhow::Result<Arc<dyn CommercialAuthority>> {
    if identities.is_empty() {
        return Ok(Arc::new(NotProvisioned));
    }
    let resolver = resolver.ok_or_else(|| {
        anyhow::anyhow!(
            "bss-orders: gate.commercial_identities configured but no AuthNResolverApi is \
             published"
        )
    })?;
    Ok(Arc::new(AuthnAuthority::new(resolver, identities)))
}
