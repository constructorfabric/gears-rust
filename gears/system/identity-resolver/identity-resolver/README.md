# Identity Resolver gear

Selects the identity plugin of the deployment and answers `IdentityResolverApi` with it: the records of users that
one viewer may see, and whether a user belongs to a tenant. Overview: [Identity Resolver](../README.md). How to call
it: [SDK README](../identity-resolver-sdk/README.md). The words that are used here:
[DESIGN 1.1](../docs/DESIGN.md#11-architectural-vision).

## Configuration

```yaml
gears:
  identity-resolver:
    config:
      vendor: constructorfabric   # the plugin of this vendor with the lowest priority value
      plugin_timeout_ms: 5000     # limit for one call of the plugin; 100 to 25000
      rest:
        enabled: false            # true: serve `IdentityResolverApi` to other processes, see below
        max_body_bytes: 65536     # limit for a request; 5120 to 1048576
```

`vendor` and `plugin_timeout_ms` are not used when the contract is wired to a REST endpoint, see
[The contract from another process](#the-contract-from-another-process). Nothing warns about it.

The answers come from a plugin of that vendor in the same process. Without one each call is `ServiceUnavailable`.
The gear finds a plugin through the types registry: the gear where each plugin publishes that it exists, with its
vendor and priority. It can be in this process or in another one.

The gear answers nothing before its own `post_init`: each call is `ServiceUnavailable`. Plugins bind their clients
in `init`, and an earlier selection could miss the best one. A consumer gets its client in `post_init` and calls it
from `start` on, see the [SDK README](../identity-resolver-sdk/README.md#read-what-a-viewer-sees).

The first call after that selects the plugin. The gear waits for no other service in its start-up, and it does not
need the plugin there. So a **wrong vendor does not stop the start-up**: each call is `ServiceUnavailable`, and the
warning has the reason `plugin_not_found`, see [Operation](#operation). While the types registry is down each call is
`ServiceUnavailable` too, with the reason `registry_unavailable`. The next call tries again.

After a rollout make a first call to each new resolver, or look at the outcome `no_plugin`: a resolver with a wrong
vendor is listed and takes its share of the calls, and it gives no warning before its first one.

The selection takes 10 s at most, and it ends when its caller gives up. If all callers have a shorter timeout than the
types registry needs, no plugin is selected, and there is no warning.
[DESIGN 4.7](../docs/DESIGN.md#47-known-limitations) says what to do.

The gears of the process always get the contract. Other processes get it with `rest.enabled: true`.

- **With `rest.enabled: true`** the gear serves `IdentityResolverApi`, for the viewer whose token is in the
  request. The host must check the tokens of users: link the AuthN Resolver, the gear of the platform that does it. An
  out-of-process host does not start without this check. The routes are there, and the host can list the gear in the
  service directory, before a plugin is selected.
- **Without `rest.enabled`** the gear has no route and is not in the service directory.

**With `auth_disabled`**, for development, a host with an API gateway checks no token of a user. An out-of-process
host then starts without the AuthN Resolver too, and checks none either. If the AuthN Resolver is linked into an
out-of-process host, the setting changes nothing there: a request without a valid bearer is `401`, and the user of the
bearer is the viewer.

On a host without the check the routes answer everybody, also without a token, and the default subject of the
platform is the viewer. This viewer has no bearer. So a plugin that needs one refuses, and in a process that takes
[the contract from another process](#the-contract-from-another-process) each call is `Unauthenticated`.

**Before you switch `rest.enabled` on.** On a host with an API gateway everybody with a valid user token
can call the routes, also from outside. The gateway serves every route of its process on one
listener. A user gains nothing beyond what the plugin shows them, but can ask for it directly and often. The gears
in this process need no route: leave the setting off for them. If other processes need the routes, run the resolver
on an out-of-process host. [DESIGN 4.2](../docs/DESIGN.md#42-plane-and-trust) compares the hosts. A second, internal
listener of the gateway could close this later (see also
[#6522](https://github.com/constructorfabric/gears-rust/issues/6522)).

**In the process of another gear.** An out-of-process host lists only its root gear and system gears in the service
directory. The root gear is the gear that the service is made for. If the resolver runs in the service of the
provider, it serves its routes, but no consumer finds it. Give each consumer the address:

```yaml
gears:
  my-gear:
    clients:
      consumes:
        identity-resolver:
          endpoint: "https://users.example:8443"
```

### The contract from another process

A process can have the gear and no plugin that reaches the provider from there. Then let its gears take
`IdentityResolverApi` from the resolver in the service that owns the users. That one needs `rest.enabled`:

```yaml
gears:
  identity-resolver:
    clients:
      provides:
        identity_resolver_api:
          transport: rest
          endpoint: "https://users.example:8443"
          timeout: 2s                 # default 30s
```

The gears here get `IdentityResolverApi` from ClientHub as before. The client sends the bearer of the viewer, so a
context without one is `Unauthenticated`. An `http` endpoint stops the start-up, unless `require_tls: false` allows
it.

- **Not together with `rest.enabled`** in this process: the start-up fails.
- **No metric and no warning for these calls in this process.** The client goes straight to the other process. The
  resolver there counts the calls that reach it. A call that does not is only an error for its caller.
- **`vendor` and `plugin_timeout_ms` are not used**, and nothing warns when they are set. The `timeout` of the
  wiring bounds a call.
- **Without this wiring** a resolver in the process has only its own plugin. A gear beside it does not look for
  another resolver.

## REST surface

Internal: no route is marked as exposed. The routes are there with `rest.enabled`. The settings here do not
configure the check of a credential. That is the AuthN Resolver of the host, for the token of a user.

| Route under `/identity-resolver/v1` | Credential | Body | Answer |
|---|---|---|---|
| `POST /users/lookup` | Bearer of the viewer | `{"tenant_id", "user_ids": [...]}` | `{"users": [...]}` |
| `POST /user-in-tenant/lookup` | Bearer of the viewer | `{"tenant_id", "user_id"}` | `{"in_tenant": true}` |

A workload credential in place of the bearer, or both together, is `401`. The exception is a host that does not
check the bearer because of `auth_disabled`: there the routes serve a request with only a workload credential, or
with none, as the default subject ([DESIGN 4.2](../docs/DESIGN.md#42-plane-and-trust)).

Errors are problems without text of the plugin: `400`, `401`, `403` (the viewer may not), `413`, `415`, `422` (also
for a field that this version does not know), `503` (no plugin, or the plugin is unavailable or too slow) and `500`.
A `401` can also come from the plugin: the provider does not accept the credential of the viewer.

Each answer that comes from the routes of this gear is `no-store`. A `401` of the host for a missing or wrong
credential comes from outside the gear: it has no such header, and no data either. Use the clients of the SDK: they
never read a `404` or an error page as an answer.

In the OpenAPI document each schema of the gear has the prefix `IdentityResolver`.

## Operation

| Signal | Meaning |
|---|---|
| Metric `identity_resolver_operation` (`operation`, `outcome`) | Finished calls. `operation` is `get_users` or `is_user_in_tenant`. Alert on `no_plugin`, `plugin_unavailable`, `plugin_timeout`, `plugin_error`, `plugin_panic` and `invalid_answer`: these calls have no answer because of the plugin or of its selection |
| Metric `identity_resolver_duration_ms` (`operation`) | Time of a call including the plugin and, for a call that selects the plugin or waits for that, the selection |
| Warning "a call has no answer" (`operation`, `outcome`, `reason`) | See below. At most once in 10 seconds for each outcome |

| `outcome` | What to look at |
|---|---|
| `denied` | Nothing, for a single one. The plugin said that the viewer may not use the operation. There is no warning |
| `viewer_unauthenticated` | Nothing, for a single one: a token has expired. **A high rate over all viewers points to the plugin**: to its credential, or to what its provider trusts (issuer, audience, keys). There is no warning |
| `no_plugin` | `reason` tells a wrong vendor (`plugin_not_found`) from an outage of the registry (`registry_unavailable`) and from a call during the start-up (`starting_up`) |
| `plugin_unavailable` | An outage of the provider, reported by the plugin |
| `plugin_timeout` | The plugin did not answer within `plugin_timeout_ms` |
| `plugin_error` | A defect. `reason` is the category of the plugin. Its text is not logged |
| `plugin_panic` | A defect. The panic hook of the process logs the place |
| `invalid_answer` | A defect of the plugin: `record_of_another_tenant`, `record_not_asked_for` or `repeated_record` |

No log line of the gear has the id of a user, a name or an address. The host logs the viewer of each request with a
bearer at the level `DEBUG`, as for every gear.

## Testing

```bash
cargo test -p cf-gears-identity-resolver
```

## License

Apache-2.0
