# Outbound auth: Basic

## Upstream configuration

```json
{
  "alias": "legacy.example.com",
  "server": {
    "endpoints": [
      { "scheme": "https", "host": "legacy.example.com", "port": 443 }
    ]
  },
  "protocol": "gts.cf.core.oagw.protocol.v1~cf.core.oagw.http.v1",
  "auth": {
    "type": "gts.cf.core.oagw.auth_plugin.v1~cf.core.oagw.basic.v1",
    "config": {
      "username_ref": "cred://legacy-basic-username",
      "password_ref": "cred://legacy-basic-password"
    }
  }
}
```

## Inbound request

```http
GET /api/oagw/v1/proxy/legacy.example.com/health HTTP/1.1
Host: oagw.example.com
Authorization: Bearer <tenant-token>
```

## Expected outbound request

- `Authorization: Basic <base64(user:pass)>` (RFC 7617, UTF-8, padded standard base64) replaces the client's `Authorization`. A `:` in the password is allowed.
- No credentials appear in logs.

## Invalid configuration

Expected on create or update of the upstream, without the reference in the response:

- `username_ref` or `password_ref` missing: `400` `...invalid_argument...`, field `auth.config.<key>`, reason `REQUIRED`.
- A malformed reference (for example `cred://legacy/basic`), or one the credential store refuses (for example access denied): the same with reason `VALIDATION`.
- A reference the credential store does not find for the caller: `400` `...failed_precondition...`, violation `type` = `STATE`, `subject` = `auth.config.<key>`.

## Unusable credentials

What the secrets hold is checked at request time; the upstream receives nothing:

- A user name with a `:`, or a control character in either value: `500`, logged as a plugin misconfiguration naming `auth.config.<key>`.
- A value that is not UTF-8: `401`, `context.reason` = `AUTH_PLUGIN_INTERNAL`.
- A missing secret: `401`, `context.reason` = `AUTH_CREDENTIAL_NOT_FOUND`, as in [9.7](negative-9.7-secret-access-control-cred-store.md).
- An unavailable credential store: `503`, `context.reason` = `CREDENTIAL_STORE_UNAVAILABLE`.
