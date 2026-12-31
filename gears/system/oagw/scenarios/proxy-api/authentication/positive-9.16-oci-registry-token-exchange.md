# Outbound auth: OCI registry token exchange

The auth plugin of the `oci-registry-auth-plugin` gear ([README](../../../plugins/oci-registry-auth-plugin/README.md)), which supplies it to OAGW from outside the `oagw` crate ([ADR-0024](../../../docs/ADR/0024-external-auth-plugins.md)).

## Gear configuration

```yaml
gears:
  oci-registry-auth-plugin:
    config:
      allowed_token_hosts: ["auth.docker.io"]
```

## Upstream configuration

```json
{
  "alias": "docker-hub",
  "server": {
    "endpoints": [
      { "scheme": "https", "host": "registry-1.docker.io", "port": 443 }
    ]
  },
  "protocol": "gts.cf.core.oagw.protocol.v1~cf.core.oagw.http.v1",
  "auth": {
    "type": "gts.cf.core.oagw.auth_plugin.v1~cf.builtin.oci_registry.auth_plugin.v1",
    "config": {
      "token_endpoint": "https://auth.docker.io/token",
      "service": "registry.docker.io",
      "username_ref": "cred://docker-hub-username",
      "password_ref": "cred://docker-hub-token"
    }
  }
}
```

## Inbound request

```http
GET /api/oagw/v1/proxy/docker-hub/v2/library/alpine/manifests/latest HTTP/1.1
Host: oagw.example.com
Authorization: Bearer <tenant-token>
```

## Expected token request

```http
GET /token?service=registry.docker.io&scope=repository%3Alibrary%2Falpine%3Apull HTTP/1.1
Host: auth.docker.io
Authorization: Basic <base64(user:password)>
```

- `GET` and `HEAD` ask for `pull`, `POST`, `PUT` and `PATCH` for `pull,push`, `DELETE` for `delete`.
- The next request of the same tenant for the same repository and actions uses the same token until shortly before it expires.

## Expected outbound request

- `Authorization: Bearer <token>` replaces the client's `Authorization`.
- Neither the credentials nor the token appear in logs or in what the caller receives.

## Requests that are not sent

- The token endpoint refuses the credentials: `401`, `context.reason` = `AUTH_PLUGIN_FAILED`.
- The token endpoint is down: `503`, `context.reason` = `IDENTITY_PROVIDER_UNAVAILABLE`.
- The token endpoint redirects or its answer has no token: `502`. The redirect is not followed.
- The path names no repository (`/v2/_catalog`, an invalid name): `400` `...invalid_argument...`, field `path`.

A `401` from the registry itself is passed to the caller. The realm in its `WWW-Authenticate` header gets no request.

## Invalid configuration

Expected on create or update of the upstream: `400` `...invalid_argument...`, field `auth.config.token_endpoint`, when the endpoint is missing, does not use HTTPS, or names a host and port that `allowed_token_hosts` does not list.
