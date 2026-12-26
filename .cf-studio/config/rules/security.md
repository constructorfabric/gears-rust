---
cf: true
type: project-rule
topic: security
generated-by: auto-config
version: 1.0
---
# Security

<!-- toc -->

- [Security Baseline](#security-baseline)
- [FIPS and Secrets](#fips-and-secrets)

<!-- /toc -->

Use this when writing security-sensitive code, tenant-scoped data access, credentials, or FIPS behavior.

## Security Baseline
- Keep `unsafe_code = "forbid"` at workspace policy unless an explicit reviewed exception exists. Evidence: `Cargo.toml`, `[workspace.lints.rust]`
- Use Secure ORM patterns for tenant-scoped data access. Evidence: `docs/security/SECURITY.md#2-compile-time-tenant-scoping-secure-orm`
- Use `SecurityContext` as the request/operation security boundary. Evidence: `docs/security/SECURITY.md#securitycontext`
- Enforce dependency governance through `cargo deny` policy. Evidence: `deny.toml`

## FIPS and Secrets
- Preserve platform-specific FIPS dependency and runtime checks. Evidence: `docs/security/SECURITY.md#9-cryptographic-stack--fips-140-3`
- Keep credential handling isolated through credentials storage/plugin boundaries. Evidence: `docs/security/SECURITY.md#4-credentials-storage-architecture`
- Hold personal data as `PiiString` or `Pii<T>` and secrets as `SecretString` or `Secret<T>` from `toolkit-data-classification`, never as a plain type outside a SeaORM entity. Evidence: `docs/toolkit_unified_system/17_data_classification.md`
