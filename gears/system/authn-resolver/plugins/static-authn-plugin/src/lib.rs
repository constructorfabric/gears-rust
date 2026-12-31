//! Static `AuthN` Resolver Plugin
//!
//! This plugin provides static token-to-identity mapping for development and testing.
//!
//! ## Modes
//!
//! - **`accept_all`**: Accepts any non-empty token, returns configured default identity. Never a
//!   default: `mode` must be set explicitly.
//!   Replaces the `auth_disabled` use case for scenarios that still need a `SecurityContext`.
//!
//! - **`static_tokens`**: Maps specific tokens to specific identities. Useful for E2E tests
//!   with distinct users.
//!
//! ## Configuration
//!
//! ```yaml
//! gears:
//!   static_authn_plugin:
//!     config:
//!       vendor: "constructorfabric"
//!       priority: 100
//!       mode: accept_all
//!       default_identity:
//!         subject_id: "11111111-6a88-4768-9dfc-6bcd5187d9ed"
//!         subject_tenant_id: "00000000-df51-5b42-9538-d2b56b7ee953"
//!         token_scopes: ["*"]
//!       tokens: []
//! ```
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

pub mod config;
pub mod domain;
pub mod gear;

pub use gear::StaticAuthNPlugin;
