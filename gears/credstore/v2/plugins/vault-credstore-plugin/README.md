Created:  2026-09-23 by Constructor Tech
Updated:  2026-10-06 by Constructor Tech

# Vault `CredStore` Plugin

A `CredStorePluginClientV2` backend that stores secret bytes in a
[HashiCorp Vault](https://www.vaultproject.io/) or
[`OpenBao`](https://openbao.org/) KV v2 secrets engine, over Vault's HTTP API.
It is the reference implementation of the backend contract of
[ADR-0006](../../../docs/ADR/0006-cpt-cf-credstore-adr-immutable-value-versions.md):
every `put` creates a new immutable KV v2 version, `get` reads exactly one
version, `delete_key` removes a key with all its versions, and `destroy`
removes older or single versions.

Documentation: [PRD](docs/PRD.md), [DESIGN](docs/DESIGN.md) (the KV v2
mapping, authentication, mount requirements, ACL policy, configuration
reference, failure modes) and [TESTING](docs/TESTING.md).

## Backend key shape

All versions of a record live under one KV v2 path:

```text
{mount}/data/{path_prefix}/{tenant_id}/{record_id}
```

| Operation | Vault call | Notes |
|-----------|------------|-------|
| `put` | `POST /v1/{mount}/metadata/...` `{"max_versions":100}`, then `POST /v1/{mount}/data/...` `{"data":{"value":"<base64>"}}` | The first call sets the key's own `max_versions` (idempotent, allowed before the first write); if it fails, the `put` fails and nothing is written. No `cas`. Returns `data.version`. |
| `get(version)` | `GET /v1/{mount}/data/...?version=N` | `404` (absent, soft-deleted, destroyed or evicted) is `None`. |
| `delete_key` | `DELETE /v1/{mount}/metadata/...` | Removes all versions. `404` is success. |
| `destroy(Exactly(N))` | `POST /v1/{mount}/destroy/...` `{"versions":[N]}` | |
| `destroy(Below(N))` | `GET /v1/{mount}/metadata/...`, then `POST /v1/{mount}/destroy/...` | Destroys the versions below `N` that are not destroyed yet; no call when there are none. |

Nothing is retried: every request is sent once and every answer or transport
error is classified at once (the one repeat left is the HTTP client's own, for
a request that never left over a pooled connection that turned out to be
closed). A `3xx` from Vault (a standby node without request forwarding answers
`307`) is "unavailable" and is never followed. `Retry-After` is not parsed or
passed on.

## Authentication

A Vault token from the `token` key only. `${VAR}` is expanded, and in
production the value comes from a Kubernetes Secret through an environment
variable: `token: "${VAULT_TOKEN}"`. Never put the token as a literal into a
configmap. The plugin does not read a token from a file and does not re-read,
renew or replace it. A token is replaced, before it expires or when it is
compromised, by putting a new one into the Secret, running a rolling restart of
the pods and revoking the old token. A `403` is
"credentials rejected" at once (the gear answers 503 and logs an error), and an
expired token does the same for every secret operation until the pods restart
with a new one. There is no login method, no renewal loop and no background
task. The token is never logged and never appears in `Debug` output or error
messages.

## Mount requirements

The plugin does not check the mount, at startup or later. The operator
provides a **KV v2** mount with:

- `delete_version_after = 0s` (versions never expire by age);
- `cas_required = false` (the plugin writes without `cas`; the gear's
  `PostgreSQL` compare-and-set decides the winner).

The mount's `max_versions` is not an operator obligation: before every `put`
the plugin sets the key's own `max_versions` to 100. Vault keeps the larger of
the mount's and the key's limit (`OpenBao` lets a non-zero key value win; 10 when both are `0` or unset; `0` is not
unlimited) and counts destroyed versions, so a lower value on the mount is
harmless. Superseded versions are destroyed after each commit, so a key
normally holds one or two. If more than 100 versions pile up above a record's
pointer (orphans of failed or ambiguous writes, versions of CAS losers,
destroyed or not), Vault drops the oldest, possibly the one a record points
at, and that record answers an internal error (500) until it is rewritten.
The 100 is a constant of the plugin and is never lowered: the next write to
every existing key would remove the versions beyond the new window.

The token needs only this policy (replace `secret` and `credstore` with the
configured `mount` and `path_prefix`); `create` and `update` on the metadata
path are for the `max_versions` call of `put`:

```hcl
path "secret/data/credstore/*"     { capabilities = ["create", "update", "read"] }
path "secret/metadata/credstore/*" { capabilities = ["create", "update", "read", "delete"] }
path "secret/destroy/credstore/*"  { capabilities = ["update"] }
```

See [docs/DESIGN.md](docs/DESIGN.md) for the details.

## Deployment requirements

The plugin checks none of these; they are the operator's (details in
[DESIGN §4.2](docs/DESIGN.md#42-mount-and-deployment-requirements)):

- **Token.** From a Kubernetes Secret through an environment variable,
  `token: "${VAULT_TOKEN}"`, never a literal in a configmap; an orphan token
  (`vault token create -orphan ...`), so that it is not revoked together with
  the operator's token; issued with a long lifetime. Replacement before expiry or on compromise: new
  token, Secret, rolling restart, revoke the old token. An expired token gives 503 on every secret operation.
- **HA Vault and `OpenBao`: reads only through the active node.** `OpenBao` 2.5 and
  later serves reads on standby nodes by default (eventual consistency), so a
  read right after a write may find no version and the gear answers 500: set
  `disable_standby_reads = true` (for 2.7 and later
  `consistency_missing_header_forward = true` is an alternative). For Vault
  Enterprise with performance standbys, `address` must lead to the active node
  only. In every case `address` must lead to a service that serves only the
  active, unsealed node, for example by the health check `/v1/sys/health`.
- **Proxies.** The idle timeout of every hop between the plugin and Vault
  must be greater than 90 s (the idle time of a pooled connection in
  `toolkit-http`): any proxy or load balancer, and the `http_idle_timeout` of
  the Vault listener itself if it was lowered. No hop may close a connection
  by its age (maximum connection lifetime) while it is in use. Otherwise a
  rare connection drop at the moment of sending gives a 503.
- **Rate-limit quotas.** Do not enable one on the credstore mount, or size it
  for the peak request rate of all `CredStore` replicas together. Every page of
  a listing of secrets reads up to `list.max_limit` values (200 by default),
  and every `put` makes two requests; over the quota the clients get 503.
- **Listings of secrets.** A listing with `secret` selected reads every value
  of its page and fails as a whole on the first failed read, and no read is
  repeated. Any of the 503 causes above therefore fails a whole page, more
  often the larger the page. Clients that list secrets should use a small
  `limit` and repeat a failed page.
- **Planned Vault leader change.** During the election the clients get 503 and
  repeat the request themselves.

## Configuration

```yaml
gears:
  vault-credstore-plugin-v2:
    config:
      vendor: "openbao"           # default; selects this plugin as the credstore backend
      priority: 100               # default
      address: "https://vault.internal:8200"
      token: "${VAULT_TOKEN}"    # required; ${VAR} is expanded, filled from a Kubernetes Secret
      mount: "secret"             # default; a KV v2 mount
      path_prefix: "credstore"    # default
      namespace: null             # optional; sent as X-Vault-Namespace when set
      timeout_secs: 5             # default; per request
      # tls:                      # optional, for an https:// address
      #   ca_file: "/etc/vault/ca.pem"             # trusted in addition to the platform roots
      #   client_cert_file: "/etc/vault/client.pem" # mutual TLS, together with client_key_file
      #   client_key_file: "/etc/vault/client.key"
```

Unknown keys are rejected (so are `token_file`, `token_env` and `retry`). `https://` is accepted for any host; `http://` only
for a loopback host (`localhost`, `127.0.0.0/8`, `::1`), for example a local
proxy on the same machine or a dev server, and any other `http://` address is a
configuration error. The address must not carry user info (`user:password@`). The `tls` section is for an `https://` address: `ca_file`
adds a CA bundle (PEM) to the platform's trust roots, and `client_cert_file`
with `client_key_file` (both or neither) enables mutual TLS. The files are
read when the plugin starts, and an unreadable one stops the start. Redirects
are not followed, and the `HTTP_PROXY` / `HTTPS_PROXY` variables are not used.
A response body larger than 10 MiB is rejected.

`credstore` discovers exactly one backend plugin by `vendor`, so this plugin
and `static-credstore-plugin-v2` cannot back the same `credstore` instance at
once.

## Using the plugin outside the gear

A binary that is not a gear and has no `ClientHub` (a value-migration tool
that writes into this plugin, a diagnostic) builds the client with
`client_from_config`, a small and stable constructor re-exported at the crate
root:

```rust,no_run
use std::sync::Arc;

use credstore_sdk::CredStorePluginClientV2;
use vault_credstore_plugin_v2::client_from_config;
use vault_credstore_plugin_v2::config::VaultCredStorePluginConfig;

fn build_new_store() -> anyhow::Result<Arc<dyn CredStorePluginClientV2>> {
    // The SAME values as the running gear's `config` block (see above).
    let cfg = VaultCredStorePluginConfig {
        address: "https://vault.internal:8200".to_owned(),
        token: Some(secrecy::SecretString::from(std::env::var("VAULT_TOKEN")?)),
        mount: "secret".to_owned(),
        path_prefix: "credstore".to_owned(),
        ..VaultCredStorePluginConfig::default()
    };
    client_from_config(&cfg)
}
```

It validates the configuration exactly as the gear does at startup
(`VaultCredStorePluginConfig::validate`: a non-empty token, a well-formed
address, mount and prefix, a positive timeout) and returns the very
client the gear registers, with the same transport and token handling, and the same
single attempt per request. It makes no request to Vault, publishes no GTS instance
and starts no gear. The configuration is used as given: `${VAR}` placeholders are
not expanded here (the gear expands them while loading its `config` block), so
expand them first or build the struct in code. Use the same `address`, `mount`,
`path_prefix`, `namespace` and token as the gear: a different mount or prefix
writes versions the gear cannot read.

## Trying it locally

The plugin is not wired into the example server yet: v2 is connected to the
server at the switch (step S1 of `gears/credstore/v2/plan.md`). Until then its
behaviour is checked by the integration tests (see [Tests](#tests) and
[docs/TESTING.md](docs/TESTING.md)), which start their own Vault or `OpenBao`
dev server in Docker.

To poke at a server by hand, a dev-mode server is enough (it is **not** a
production setup: in-memory storage, a known root token):

```bash
docker run -d --name credstore-vault -p 8200:8200 \
  -e VAULT_DEV_ROOT_TOKEN_ID=root -e VAULT_DEV_LISTEN_ADDRESS=0.0.0.0:8200 \
  --cap-add=IPC_LOCK hashicorp/vault:2.1.1 server -dev
```

(`openbao/openbao` works the same way with `BAO_DEV_ROOT_TOKEN_ID` and
`BAO_DEV_LISTEN_ADDRESS`.) The dev server mounts a KV v2 engine at `secret/`.
Check that it answers:

```bash
curl -s -H "X-Vault-Token: root" "http://127.0.0.1:8200/v1/sys/health"
```

## Tests

Unit tests run with a plain `cargo test -p cf-gears-vault-credstore-plugin-v2`.
The integration tests start a `hashicorp/vault` dev server in Docker (or
`OpenBao`, see below), run the SDK conformance suite and check the Vault-specific
behaviour. They are ignored by default because they need Docker; the CI lane
`credstore-vault` runs them:

```bash
make test-integration LANE=credstore-vault
# or by hand
cargo test -p cf-gears-vault-credstore-plugin-v2 -- --ignored
```

To run them against `OpenBao`, override the image and tag:

```bash
GEARS_TEST_VAULT_IMAGE=openbao/openbao GEARS_TEST_VAULT_TAG=2.7.3 \
  cargo test -p cf-gears-vault-credstore-plugin-v2 -- --ignored
```

See [docs/TESTING.md](docs/TESTING.md).
