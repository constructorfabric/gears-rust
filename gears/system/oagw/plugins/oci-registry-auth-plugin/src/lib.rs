//! OAGW auth plugin for OCI registries (ADR-0024).
//!
//! A registry that uses token authentication, as Docker Hub, GHCR, GitLab
//! and Harbor do, does not take a user name and a password on its own API. The
//! client exchanges them at a token endpoint for a short-lived token that is
//! good for one repository. This gear gives OAGW an auth plugin that does so
//! for each proxied request.
//!
//! The token endpoint comes from the upstream's `auth.config` and must be on
//! the operator's allowlist. The plugin never takes it from a registry's
//! `WWW-Authenticate` challenge: whoever controls that answer would receive
//! the password.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

pub mod config;
mod domain;
pub mod gear;
mod infra;

pub use gear::{INSTANCE_ID, OciRegistryAuthPlugin};
