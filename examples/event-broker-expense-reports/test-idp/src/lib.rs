//! An `OpenID` provider over HTTPS for the expense-reports example's local
//! tests.
//!
//! The services authenticate callers through the shipped OIDC plugin in its
//! strict mode, which only talks to an HTTPS issuer. [`TestIdp`] is that
//! issuer on loopback: a private CA and a `localhost` certificate, the
//! discovery document, the JWKS, and a client-credentials token endpoint
//! (HTTP Basic client authentication) for the two worker clients. Its paths
//! are Keycloak's: `/realms/<realm>/protocol/openid-connect/{certs,token}`.
//!
//! [`TestClaims`] builds a token for a [`Persona`] and bends it for the
//! refusal cases: expired, another audience, no tenant, a non-UUID subject,
//! a key the JWKS does not hold.
//!
//! The only file it writes is the CA certificate, into the directory the
//! caller passes to [`TestIdp::write_ca_bundle`].

mod claims;
mod clients;
mod idp;
mod keys;
mod pki;
mod server;

pub use claims::{Persona, TestClaims};
pub use idp::TestIdp;
