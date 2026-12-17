# Static AuthN Plugin

> **Temporary plugin** — this is a development/testing stub that will be replaced by a production-ready AuthN plugin (e.g., OIDC/JWT-based) in a future release.

Static token-to-identity mapping for the AuthN Resolver gateway.

## Purpose

Provides a simple, config-driven authentication mechanism so that the platform can run end-to-end without an external identity provider. Useful for:

- Local development (`make quickstart`, `make example`)
- E2E / integration tests that need distinct user identities
- Demos and prototyping

**Do not use in production.**

## Modes

| Mode | Description |
|------|-------------|
| `accept_all` | Accepts any non-empty `Bearer` token and returns a configured default identity. |
| `static_tokens` | Maps specific tokens to specific identities. Useful for E2E tests with multiple distinct users. |

`mode` is required and has no default: a missing plugin section or `mode` fails
startup, so an unconfigured plugin never accepts every token.

Startup rejects duplicate `tokens[].token` values or duplicate `s2s_credentials[].client_id`
values after variable expansion. Diagnostics identify the two entries by index.

Each `s2s_credentials` entry requires a nonempty `bearer_token` with no whitespace. The plugin
checks this at startup after environment expansion. Matching credentials return that exact string
as `access_token` with `NoStore`. The plugin cannot rotate it on a replacement request.

A receiving plugin in `static_tokens` mode also needs a `tokens` entry for the same bearer
and identity. In `accept_all` mode every nonempty bearer maps to `default_identity`.

## Configuration

```yaml
gears:
  static-authn-plugin:
    config:
      vendor: "constructorfabric"
      priority: 100
      mode: accept_all               # required: or "static_tokens"
      default_identity:
        subject_id: "11111111-6a88-4768-9dfc-6bcd5187d9ed"
        subject_tenant_id: "00000000-df51-5b42-9538-d2b56b7ee953"
        token_scopes: ["*"]
      tokens: []                      # populated in static_tokens mode
```

### Secrets from the environment

`tokens[].token`, `s2s_credentials[].client_secret` and
`s2s_credentials[].bearer_token` expand `${NAME}` and `${NAME:-default}` from the
environment when the plugin starts, as other plugins' secret fields do (static
credstore, Keycloak). An unset variable without a default fails startup.

A literal value is therefore read as a placeholder when it contains `${` followed
by a variable name and `}`. There is no escape syntax: to use such a value
literally, put it in an environment variable and reference that. An expanded
value is never expanded again.

```yaml
      tokens:
        - token: "${E2E_ADMIN_TOKEN}"
          identity: { subject_id: "...", subject_tenant_id: "...", token_scopes: ["*"] }
        - token: "${WORKER_BEARER}"
          identity: {}
      s2s_credentials:
        - client_id: "worker"
          client_secret: "${WORKER_SECRET}"
          bearer_token: "${WORKER_BEARER}"
```

## Feature Flag

The server binary includes this plugin only when built with the `static-authn` feature:

```bash
cargo build --bin cf-gears-server --features static-authn
```

The `make example` target enables this feature automatically.
