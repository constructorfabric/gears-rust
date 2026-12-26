# Identity Resolver gear

Selects the identity plugins of the deployment and answers `IdentityResolverApi` and `IdentityDirectoryApi` with
them. `IdentityResolverApi` gives complete facts to services of the platform, and `IdentityDirectoryApi` what one
viewer may see. Overview: [Identity Resolver](../README.md). How to call them:
[SDK README](../identity-resolver-sdk/README.md). The words that are used here:
[DESIGN 1.1](../docs/DESIGN.md#11-architectural-vision).

## Configuration

```yaml
gears:
  identity-resolver:
    config:
      vendor: constructorfabric   # the plugin of this vendor with the lowest priority value
      plugin_timeout_ms: 5000     # limit for one call of the plugin; 100 to 25000
      directory:
        vendor: constructorfabric # the plugin of `IdentityDirectoryApi`; without it the same as `vendor`
      rest:
        enabled: false            # true: serve `IdentityResolverApi` to other processes, see below
        directory_enabled: false  # true: serve `IdentityDirectoryApi` to other processes, see below
        max_body_bytes: 65536     # limit for a request; 1024 to 1048576, with `directory_enabled` from 5120
```

The answers come from a plugin of that vendor in the same process. A plugin can supply `IdentityResolverApi`, or
`IdentityDirectoryApi`, or both. Without a plugin for one contract each call of it is `ServiceUnavailable`, and the
other contract works. The gear finds a plugin through the types registry: the gear where each plugin publishes that it
exists, with its vendor and priority. It can be in this process or in another one.

The gear answers nothing before its own `post_init`: each call is `ServiceUnavailable`. Plugins bind their clients
in `init`, and an earlier selection could miss the best one. A consumer gets its client in `post_init` and calls it
from `start` on, see the [SDK README](../identity-resolver-sdk/README.md#read-complete-facts).

The gears of the process always get both contracts. Each contract has a switch of its own for other processes. Neither
switch needs the other, nor the plugin of the other contract.

- **`rest.enabled: true`**: the gear serves `IdentityResolverApi`, for a caller with a workload token.
- **`rest.directory_enabled: true`**: the gear serves `IdentityDirectoryApi`, for the viewer whose token is in the
  request. The host must check the tokens of users: link the AuthN Resolver, the gear of the platform that does it. An
  out-of-process host does not start without this check.
- **A contract that is served**: the gear selects its plugin at start-up, before the routes are there and before the
  service directory lists the gear. Without a usable plugin the start-up fails. While the types registry is down the
  whole process waits, with the routes of all its gears.
- **A contract that is not served**: the gear selects its plugin with the first call from its own process. Without a
  plugin each call is `ServiceUnavailable`, and the start-up does not fail.
- **The service directory** lists the gear when it serves at least one contract. It does not say which. Another
  process that calls the other one gets an error and never an empty answer
  ([DESIGN 3.8](../docs/DESIGN.md#38-deployment-topology)).

**With `auth_disabled`**, for development, a host with an API gateway checks no token of a user. An out-of-process
host then starts without the AuthN Resolver too, and checks none either. If the AuthN Resolver is linked into an
out-of-process host, the setting changes nothing there: a request without a valid bearer is `401`, and the user of the
bearer is the viewer.

On a host without the check the routes under `/directory` answer everybody, also without a token, and the default
subject of the platform is the viewer. This viewer has no bearer. So a plugin that needs one refuses, and in a process
that takes [`IdentityDirectoryApi` from another process](#identitydirectoryapi-from-another-process) each call is
`Unauthenticated`. The routes of the complete facts still want the workload token.

**Before you switch `rest.directory_enabled` on.** On a host with an API gateway everybody with a valid user token
can call the routes under `/directory`, also from outside. The gateway serves every route of its process on one
listener. A user gains nothing beyond what the plugin shows them, but can ask for it directly and often. The gears
in this process need no route: leave the setting off for them. If other processes need the routes, run the resolver
on an out-of-process host. [DESIGN 4.2](../docs/DESIGN.md#42-plane-and-trust) compares the hosts. A second, internal
listener of the gateway could close this later (see also
[#6522](https://github.com/constructorfabric/gears-rust/issues/6522)).

**In the process of another gear.** An out-of-process host lists only its root gear in the service directory: the
gear that the service is made for. If the resolver runs in the service of the provider, it serves its routes, but no
consumer finds it. Give each consumer the address:

```yaml
gears:
  my-gear:
    clients:
      consumes:
        identity-resolver:
          endpoint: "https://users-and-groups.example:8443"
```

### `IdentityDirectoryApi` from another process

A process can have a plugin for the complete facts only. Then let its gears take `IdentityDirectoryApi` from the
resolver in the service that owns the users. That one needs `rest.directory_enabled`:

```yaml
gears:
  identity-resolver:
    config:
      vendor: constructorfabric       # the plugin for the complete facts, in this process
    clients:
      provides:
        identity_directory_api:       # what a viewer sees, from the other process
          transport: rest
          endpoint: "https://users-and-groups.example:8443"
          timeout: 2s                 # default 30s
```

The gears here get `IdentityDirectoryApi` from ClientHub as before. The client sends the bearer of the viewer, so a
context without one is `Unauthenticated`. An `http` endpoint stops the start-up, unless `require_tls: false` allows
it.

- **Not together with `rest.directory_enabled`** in this process: the start-up fails.
- **Not for the complete facts.** The gear always answers `IdentityResolverApi` itself. A REST wiring of
  `identity_resolver_api` is refused at start-up.
- **No metric and no warning for these calls in this process.** The client goes straight to the other process. The
  resolver there counts the calls that reach it. A call that does not is only an error for its caller.
- **`directory.vendor` is ignored.** If it is set, a warning at start-up says so.
- **Without this wiring** a resolver in the process has only its own plugin. A gear beside it does not look for
  another resolver.

## REST surface

Internal: no route is marked as exposed. The first two routes are there with `rest.enabled`, and those under
`/directory` with `rest.directory_enabled`. The settings here do not configure the check of a credential. That is the
`internal_auth` of the host for a workload token, and its AuthN Resolver for the token of a user.

| Route under `/identity-resolver/v1` | Credential | Body | Answer |
|---|---|---|---|
| `POST /direct-groups/lookup` | `X-ToolKit-Internal-Token` | `{"user": {"tenant_id", "user_id"}}` | `{"group_ids": [...]}` |
| `POST /group-state/lookup` | `X-ToolKit-Internal-Token` | `{"tenant_id", "group_id"}` | `{"state": "active", "role_assignable": true}` |
| `POST /directory/users/lookup` | Bearer of the viewer | `{"tenant_id", "user_ids": [...]}` | `{"users": [...]}` |
| `POST /directory/groups/lookup` | Bearer of the viewer | `{"tenant_id", "group_ids": [...]}` | `{"groups": [...]}` |
| `POST /directory/user-in-tenant/lookup` | Bearer of the viewer | `{"user": {"tenant_id", "user_id"}}` | `{"in_tenant": true}` |

The credential of the other plane, or both together, is `401`. The exception is a host that does not check the bearer
because of `auth_disabled`: there the routes under `/directory` serve a request with only a workload token, or with
none, as the default subject
([DESIGN 4.2](../docs/DESIGN.md#42-plane-and-trust)).

Errors are problems without text of the plugin: `400`, `401`, `403` (under `/directory`: the viewer may not), `413`,
`415`, `422` (also for a field that this version does not know), `503` (no plugin, or the plugin is unavailable or
too slow) and `500`. Under `/directory` a `401` can also come from the plugin: the provider does not accept the
credential of the viewer.

Each answer that comes from the routes of this gear is `no-store`. A `401` of the host for a missing or wrong
credential comes from outside the gear: it has no such header, and no data either. Use the clients of the SDK: they
never read a `404` or an error page as an answer.

In the OpenAPI document each schema of the gear has the prefix `IdentityResolver`.

## Operation

| Signal | Meaning |
|---|---|
| Metric `identity_resolver_operation` (`operation`, `outcome`) | Finished calls. Alert on `no_plugin`, `plugin_unavailable`, `plugin_timeout`, `plugin_error`, `plugin_panic` and `invalid_answer`: these calls have no answer because of the plugin or of its selection |
| Metric `identity_resolver_duration_ms` (`operation`) | Time of a call including the plugin |
| Warning "a call has no answer" (`operation`, `outcome`, `reason`) | See below. At most once in 10 seconds for each contract and outcome |

| `outcome` | What to look at |
|---|---|
| `denied` | Nothing, for a single one. The plugin said that the viewer may not use the operation. There is no warning |
| `viewer_unauthenticated` | Nothing, for a single one: a token has expired. **A high rate over all viewers points to the plugin**: to its credential, or to what its provider trusts (issuer, audience, keys). There is no warning |
| `no_plugin` | `reason` tells a wrong vendor (`plugin_not_found`) from an outage of the registry (`registry_unavailable`) and from a call during the start-up (`starting_up`) |
| `plugin_unavailable` | An outage of the provider, reported by the plugin |
| `plugin_timeout` | The plugin did not answer within `plugin_timeout_ms` |
| `plugin_error` | A defect. `reason` is the category of the plugin. Its text is not logged |
| `plugin_panic` | A defect. The panic hook of the process logs the place |
| `invalid_answer` | A defect of the plugin: `too_many_groups`, `nil_group`, `repeated_group`, `absent_and_role_assignable`, `record_of_another_tenant`, `record_not_asked_for` or `repeated_record` |

No log line of the gear has the id of a user, a name or an address. The host logs the viewer of each request with a
bearer at the level `DEBUG`, as for every gear.

## Testing

```bash
cargo test -p cf-gears-identity-resolver
```

## License

Apache-2.0
