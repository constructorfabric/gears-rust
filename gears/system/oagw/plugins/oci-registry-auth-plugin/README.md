# OCI Registry Auth Plugin

An auth plugin for OAGW that lets upstreams reach OCI registries with token authentication: Docker Hub, GHCR, GitLab,
Harbor, Quay and others that implement the [distribution token protocol](https://distribution.github.io/distribution/spec/auth/token/).

It is also the reference for supplying an OAGW auth plugin from another gear
([ADR-0024](../../docs/ADR/0024-external-auth-plugins.md)).

## Quick Reference

- For each proxied request, exchanges a stored user name and password for a short-lived token of the repository in the
  path, and sends that token to the registry. The registry never gets the password.
- Runs in OAGW's process and in OAGW's signing phase. A layer upload stays streamed.
- The token endpoint comes from the upstream's config and must be on the operator's allowlist. The plugin never follows
  the realm of a `WWW-Authenticate` challenge or a redirect: whoever controls it would receive the password.
- Keeps tokens in memory, per tenant, credentials and scope. The secrets are read on every request, so a caller who loses
  access to them, or a rotated password, takes effect at once.

## Gear configuration

```yaml
gears:
  oci-registry-auth-plugin:
    config:
      # Hosts upstreams may name in token_endpoint: `host` (port 443) or
      # `host:port`, no wildcards. Empty, the default, allows none.
      allowed_token_hosts: ["auth.docker.io", "ghcr.io"]
      # ca_file: "/etc/ssl/harbor-ca.pem"  # CAs to trust besides the default ones
      # token_timeout_secs: 10             # one exchange, retries included
      # cache_capacity: 10000              # tokens
      # cache_ttl_secs: 3600               # upper limit; a token leaves before it expires
```

The example server links the gear with the `oci-registry-auth` feature.

## Upstream configuration

```json
"auth": {
  "type": "gts.cf.core.oagw.auth_plugin.v1~cf.builtin.oci_registry.auth_plugin.v1",
  "config": {
    "token_endpoint": "https://auth.docker.io/token",
    "service": "registry.docker.io",
    "username_ref": "cred://docker-hub-username",
    "password_ref": "cred://docker-hub-token"
  }
}
```

| Key | Required | Meaning |
|---|---|---|
| `token_endpoint` | yes | HTTPS URL without user info, query or fragment, on an allowed host. |
| `service` | no | The `service` parameter of the token request. |
| `username_ref` | yes | Credential store reference of the user name. |
| `password_ref` | yes | Credential store reference of the password or access token. |

`token_endpoint` and `service` are the `realm` and `service` of the challenge the registry sends for `GET /v2/`:

| Registry | Upstream host | `token_endpoint` | `service` |
|---|---|---|---|
| Docker Hub | `registry-1.docker.io` | `https://auth.docker.io/token` | `registry.docker.io` |
| GHCR | `ghcr.io` | `https://ghcr.io/token` | `ghcr.io` |
| GitLab.com | `registry.gitlab.com` | `https://gitlab.com/jwt/auth` | `container_registry` |

## Scope

The scope is `repository:<name>:<actions>`, with the name from `/v2/<name>/` followed by `manifests`, `blobs`,
`blobs/uploads`, `tags/list` or `referrers`. `GET` and `HEAD` ask for `pull`, `POST`, `PUT` and `PATCH` for `pull,push`,
`DELETE` for `delete`. `/v2/` gets a token without a scope. Any other path, `/v2/_catalog` included, is refused with 400.

## Limits

- Mounting a blob from another repository (`?mount=…&from=…`) is not supported: the token gives access to the target only.
  The plugin takes the two parameters off, so the registry starts a normal upload instead, as the specification provides.
- Registries redirect blob downloads to their storage. OAGW passes the redirect to the caller.
- Requests that need a new token at the same time each make their own exchange.
- Anonymous pulls are not supported: both references are required.
- The token endpoint is always HTTPS. The registry itself may be plain HTTP when the operator sets OAGW's
  `allow_http_upstream`; the token then crosses that network in clear text, as credentials of OAGW's own plugins do.
