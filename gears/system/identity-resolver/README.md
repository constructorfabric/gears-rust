# Identity Resolver

Gives information about users to the other gears: the records of users with their names, as far as one viewer may
see them, and whether a user belongs to a tenant. The information comes from a plugin, so a deployment can keep its
users anywhere.

Why this is a gear with plugins: [ADR-0001](docs/ADR/0001-cpt-cf-identity-resolver-adr-resolver-gear.md). Why the
plugin checks what a viewer may see:
[ADR-0002](docs/ADR/0002-cpt-cf-identity-resolver-adr-plugin-checks-viewer.md). Requirements:
[docs/PRD.md](docs/PRD.md). Design: [docs/DESIGN.md](docs/DESIGN.md). It explains the words that are used here, for
example *host*, *root gear* and *service directory*, in [section 1.1](docs/DESIGN.md#11-architectural-vision).

## Crates

| Crate | What it holds |
|---|---|
| [`identity-resolver-sdk`](identity-resolver-sdk/) | The contract `IdentityResolverApi` for consumers, `IdentityResolverPluginBackend` for plugins, the ids and models, the REST clients, the mock and the conformance suite. |
| [`identity-resolver`](identity-resolver/) | The gear: plugin selection, checked answers, the client in process, and the internal REST routes, off by default. |
| [`plugins/static-identity-plugin`](plugins/static-identity-plugin/) | Users with their names from the configuration, for development and tests. It is the only plugin in the repository. |

## The contract

`IdentityResolverApi` takes the `SecurityContext` of the viewer: the user or service that looks at records. The
provider knows what this viewer may see, and the plugin applies it.

- `get_users(ctx, GetUsersRequest)`: the records with their names, for up to 100 ids of one tenant. A record that is
  missing and one that the viewer may not see are both left out.
- `is_user_in_tenant(ctx, IsUserInTenantRequest)`: whether a user belongs to a tenant. It says whether a person
  exists, so it needs a permission of its own at the provider.
- `get_user(ctx, UserRef)` (`IdentityResolverApiExt`): one user. A user who is missing or hidden is `NotFound`.

The tenant is always given: the home tenant of the users. Nobody guesses it.

An answer is complete, or it is an error. An error means "not known". Nothing is cached: an answer is true at the
moment of the call.

## Where it runs

- **Embedded**: in the process of its consumers, with a plugin that can read the users from there.
- **Hosted**: in the service that owns the users, with `rest.enabled: true`. An out-of-process host lists only its
  root gear and system gears in the service directory, and the resolver is neither there. So each consumer
  needs a configured endpoint: `gears.<consumer>.clients.consumes.identity-resolver.endpoint`. The in-process host
  lists the resolver.
- **Without a plugin**: the gear is in the process, and its answers come from a hosted resolver. See the
  [README of the gear](identity-resolver/README.md#the-contract-from-another-process).

**Where the contract is served.** The gears in the process of a resolver get it from its plugin, or from a hosted
resolver (see **Without a plugin**). Other processes get it only from a resolver with `rest.enabled: true`, which is off
by default. On a host with an API gateway everybody with a user token can then call these routes. Read
[DESIGN 4.2](docs/DESIGN.md#42-plane-and-trust) first.

[DESIGN 3.8](docs/DESIGN.md#38-deployment-topology) compares the variants, also for a provider that is down.
