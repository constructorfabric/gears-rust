# Identity Resolver

Gives information about users and user groups to the other gears. The information comes from a plugin, so a deployment
can keep its users and groups anywhere.

Why this is a gear with plugins, and why it has two contracts:
[ADR-0001](docs/ADR/0001-cpt-cf-identity-resolver-adr-resolver-gear.md). Requirements: [docs/PRD.md](docs/PRD.md).
Design: [docs/DESIGN.md](docs/DESIGN.md). It explains the words that are used here, for example *host*, *root gear*
and *service directory*, in [section 1.1](docs/DESIGN.md#11-architectural-vision).

## Crates

| Crate | What it holds |
|---|---|
| [`identity-resolver-sdk`](identity-resolver-sdk/) | The contracts `IdentityResolverApi` and `IdentityDirectoryApi` for consumers, one for the plugins of each, the ids and models, the REST clients, the mocks and the conformance suites. |
| [`identity-resolver`](identity-resolver/) | The gear: plugin selection, checked answers, the clients in process, and for each contract the internal REST routes, off by default. |
| [`plugins/static-identity-plugin`](plugins/static-identity-plugin/) | Users and groups with their names from the configuration, for development and tests. |

## Which contract

| | `IdentityResolverApi` | `IdentityDirectoryApi` |
|---|---|---|
| Data | Complete facts, not filtered | What one viewer may see |
| For | Services of the platform | Whoever shows records to a person |
| Context | `PlatformSecurityContext`: a service calls, and no user | `SecurityContext` of the viewer |

In both an answer is complete, or it is an error. An error means "not known". Nothing is cached: an answer is true
at the moment of the call.

## Complete facts

- `get_direct_group_ids(ctx, GetDirectGroupIdsRequest)`: all groups that the user is a direct member of, at most 10
  000. A user whom the provider does not know has none. If the provider nests groups, a group is not in the answer
  only because it is the parent of another one.
- `get_group_state(ctx, GetGroupStateRequest)`: whether a group is `absent`, `active` or `deleting`, and whether the
  provider has marked the group as role-assignable. A role is a named set of permissions, and some providers can
  give one to a group.

The answers are not filtered: they have groups that the user, or whoever looks at a page, may not see. The gear has no
route for them that takes the token of a user.

## What a viewer sees

- `get_users(ctx, GetUsersRequest)` and `get_groups(ctx, GetGroupsRequest)`: the records with their names, for up to
  100 ids of one tenant. A record that is missing and one that the viewer may not see are both left out.
- `is_user_in_tenant(ctx, IsUserInTenantRequest)`: whether a user belongs to a tenant. It says whether a person
  exists, so it needs a permission of its own at the provider.
- `get_user` and `get_group` (`IdentityDirectoryApiExt`): the same for one id. A record that is missing or hidden is
  `NotFound`.

The tenant is always given: the home tenant of the users, or the owner of the groups. Nobody guesses it.

## Where it runs

- **Embedded**: in the process of its consumers, with a plugin that can read the users and groups from there.
- **Hosted**: in the service that owns users and groups. It serves the complete facts with `rest.enabled: true`, and
  what a viewer sees with `rest.directory_enabled: true`. Neither needs the other, so a service that has only names
  can serve only these. An out-of-process host lists only its root gear in the service directory, and that is the
  gear of the service and not the resolver. So each consumer needs a configured endpoint:
  `gears.<consumer>.clients.consumes.identity-resolver.endpoint`. The in-process host lists the resolver.
- **Split**: the complete facts come from a plugin in the process, and what a viewer sees from a hosted resolver.
  See the [README of the gear](identity-resolver/README.md#identitydirectoryapi-from-another-process).

**Where `IdentityDirectoryApi` is served.** The gears in the process of a resolver get it from its plugin, or from a
hosted resolver with the wiring above. Other processes get it only from a resolver with
`rest.directory_enabled: true`, which is off by default. On a host with an API gateway everybody with a user token can
then call these routes. Read [DESIGN 4.2](docs/DESIGN.md#42-plane-and-trust) first.

[DESIGN 3.8](docs/DESIGN.md#38-deployment-topology) compares the variants, also for a provider that is down.
