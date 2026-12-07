//! The example's personas and the claims of a test token.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;
use toolkit_gts::gts_id;
use uuid::{Uuid, uuid};

/// The audience every example service expects.
const AUDIENCE: &str = "expense-reports";

/// How long a persona token stays valid unless a test bends it.
const DEFAULT_LIFETIME: Duration = Duration::from_secs(300);

const EMPLOYEE: &str = gts_id!("fabrikam.finance.reports.employee.v1~");
const WORKER: &str = gts_id!("fabrikam.finance.reports.worker.v1~");

/// A subject of the expense-reports example: three employees in two tenants
/// and one worker client per tenant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Persona {
    /// An employee of tenant A.
    Alice,
    /// An employee of tenant A.
    Bob,
    /// An employee of tenant B.
    Cara,
    /// The reports worker of tenant A (client `reports-worker-a`).
    WorkerA,
    /// The reports worker of tenant B (client `reports-worker-b`).
    WorkerB,
}

impl Persona {
    /// The `sub` claim.
    #[must_use]
    pub const fn subject_id(self) -> Uuid {
        match self {
            Self::Alice => uuid!("11000000-0000-4000-8000-000000000001"),
            Self::Bob => uuid!("11000000-0000-4000-8000-000000000002"),
            Self::Cara => uuid!("11000000-0000-4000-8000-000000000003"),
            Self::WorkerA => uuid!("22000000-0000-4000-8000-000000000001"),
            Self::WorkerB => uuid!("22000000-0000-4000-8000-000000000002"),
        }
    }

    /// The `tenant_id` claim.
    #[must_use]
    pub const fn tenant_id(self) -> Uuid {
        match self {
            Self::Alice | Self::Bob | Self::WorkerA => {
                uuid!("a0000000-0000-4000-8000-000000000001")
            }
            Self::Cara | Self::WorkerB => uuid!("b0000000-0000-4000-8000-000000000002"),
        }
    }

    /// The `sub_type` claim.
    #[must_use]
    pub const fn subject_type(self) -> &'static str {
        match self {
            Self::Alice | Self::Bob | Self::Cara => EMPLOYEE,
            Self::WorkerA | Self::WorkerB => WORKER,
        }
    }

    /// The `OAuth2` client id of a worker; `None` for an employee.
    #[must_use]
    pub const fn client_id(self) -> Option<&'static str> {
        match self {
            Self::WorkerA => Some("reports-worker-a"),
            Self::WorkerB => Some("reports-worker-b"),
            Self::Alice | Self::Bob | Self::Cara => None,
        }
    }

    /// The client secret the token endpoint accepts for a worker; `None` for
    /// an employee.
    #[must_use]
    pub const fn client_secret(self) -> Option<&'static str> {
        match self {
            Self::WorkerA => Some("wKa5Rt8pLx2qN7vZc4mH9sJd"),
            Self::WorkerB => Some("wKb3Yf6nQz9tM2xLp8cV5rGh"),
            Self::Alice | Self::Bob | Self::Cara => None,
        }
    }
}

/// Which key signs a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignedBy {
    /// The key the `IdP`'s JWKS publishes.
    Idp,
    /// A key whose `kid` the JWKS does not hold.
    UnknownKey,
}

/// What a test token says: a persona's claims, then bent for refusal cases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestClaims {
    subject: String,
    tenant_id: Option<Uuid>,
    subject_type: &'static str,
    audience: String,
    expires_at: SystemTime,
    signed_by: SignedBy,
}

impl TestClaims {
    /// The persona's `sub`, `tenant_id` and `sub_type`, audience
    /// `expense-reports`, expiring 300 s from now, signed by the `IdP`'s key.
    #[must_use]
    pub fn of(persona: Persona) -> Self {
        Self {
            subject: persona.subject_id().to_string(),
            tenant_id: Some(persona.tenant_id()),
            subject_type: persona.subject_type(),
            audience: AUDIENCE.to_owned(),
            expires_at: SystemTime::now() + DEFAULT_LIFETIME,
            signed_by: SignedBy::Idp,
        }
    }

    /// Set the `exp` claim.
    #[must_use]
    pub fn expires_at(mut self, exp: SystemTime) -> Self {
        self.expires_at = exp;
        self
    }

    /// Set the `aud` claim.
    #[must_use]
    pub fn audience(mut self, aud: &str) -> Self {
        aud.clone_into(&mut self.audience);
        self
    }

    /// Leave out the `tenant_id` claim.
    #[must_use]
    pub fn without_tenant(mut self) -> Self {
        self.tenant_id = None;
        self
    }

    /// Set the `tenant_id` claim.
    #[must_use]
    pub fn tenant(mut self, tenant_id: Uuid) -> Self {
        self.tenant_id = Some(tenant_id);
        self
    }

    /// Set a `sub` that need not be a UUID.
    #[must_use]
    pub fn subject_text(mut self, sub: &str) -> Self {
        sub.clone_into(&mut self.subject);
        self
    }

    /// Sign with a key whose `kid` the `IdP`'s JWKS does not hold.
    #[must_use]
    pub fn unknown_key(mut self) -> Self {
        self.signed_by = SignedBy::UnknownKey;
        self
    }

    /// The key that signs this token.
    pub(super) fn signed_by(&self) -> SignedBy {
        self.signed_by
    }

    /// The JWT payload, issued by `issuer` at `issued_at`.
    pub(super) fn into_payload(self, issuer: &str, issued_at: SystemTime) -> serde_json::Value {
        let mut payload = json!({
            "iss": issuer,
            "sub": self.subject,
            "sub_type": self.subject_type,
            "aud": self.audience,
            "iat": Self::unix_seconds(issued_at),
            "exp": Self::unix_seconds(self.expires_at),
        });
        if let Some(tenant_id) = self.tenant_id {
            payload["tenant_id"] = json!(tenant_id);
        }
        payload
    }

    /// Whole seconds since the Unix epoch; a time before it counts as 0.
    fn unix_seconds(time: SystemTime) -> u64 {
        time.duration_since(UNIX_EPOCH)
            .map_or(0, |since_epoch| since_epoch.as_secs())
    }
}
