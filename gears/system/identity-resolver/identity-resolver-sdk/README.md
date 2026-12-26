# Identity Resolver SDK

The contracts of the [Identity Resolver](../README.md), a gear that gives information about users and user groups. A
plugin reads them from their provider. This page is all that a consumer needs.

| Word | Meaning here |
|---|---|
| Provider | The system that owns the users and groups, for example the directory of a company |
| Tenant | A customer or an organization. A user has one home tenant, and a group belongs to one tenant |
| Service account | An identity of a program. It is no user |
| Role | A named set of permissions. Some providers can give one to a group |
| Viewer | The user or service that looks at records |
| Platform plane | Calls between services of the platform. The caller has a credential of its process, the workload credential |
| Tenant plane | Calls for a user. The call has the token of that user, the bearer |
| Service directory | Where the platform keeps the addresses of its running services |
| Plugin | A gear that reads the users and groups of one provider, in the process of the resolver |
| Host | The program that runs one or more gears in a process. It runs `init` of all gears, then `post_init` of all gears, then `start` |
| ClientHub | Where a gear gets the client of a contract, in each process one |
| GTS | The ids of types and of their instances. Only a plugin needs them |

## What it contains

- `IdentityResolverApi`: complete facts, not filtered. Which groups a user is in, and the state of a group. For
  services of the platform.
- `IdentityDirectoryApi`: what one viewer may see. Users and groups with their names. For whoever shows records to a
  person. `IdentityDirectoryApiExt` adds the lookup of one record.
- `IdentityResolverPluginBackend` and `IdentityDirectoryPluginBackend`: what a plugin implements. The same operations.
- `TenantId`, `UserId`, `UserGroupId`, `UserRef`: ids that cannot stand in for each other. `TenantId` is the
  type of the Tenant Resolver SDK. The `Debug` form of a `UserId` hides the id.
- `UserInfo`, `GroupInfo`: a user and a group with their names. Their `Debug` form shows no name.
- `IdentityResolverPluginSpecV1`, `IdentityDirectoryPluginSpecV1`: the GTS types of the plugins.

| Feature | What it adds |
|---|---|
| `rest-client` | For each contract a client that asks the service directory and one for a fixed endpoint |
| `otel` | The metric `http.client.request.duration` for the calls of the REST clients |
| `rest-server` | Registration of the routes, for the resolver |
| `test-util` | `testing`: a mock and a conformance suite for each contract. Only for a dev-dependency |

## Read complete facts

Declare the contract on your gear, and enable the feature `rest-client`:

```rust,ignore
#[toolkit::consumes(contract = identity_resolver_sdk::IdentityResolverApi, from = "identity-resolver")]
#[toolkit::gear(name = "my-gear")]
pub struct MyGear;
```

```rust,ignore
use identity_resolver_sdk::{
    GetDirectGroupIdsRequest, GetGroupStateRequest, IdentityResolverApi, TenantId, UserGroupId,
    UserGroupState, UserId, UserRef,
};
use toolkit_security::PlatformSecurityContext;

// In `post_init`: get the client and keep it. With a resolver in this process it is
// the local client, otherwise a REST client. Do not call it here.
let identities = ctx.client_hub().get::<dyn IdentityResolverApi>()?;
```

```rust,ignore
// From `start` on, and in the handlers of your routes.
let ctx = PlatformSecurityContext::outbound_marker();
let user = UserRef::new(TenantId(home_tenant_of_the_user), UserId(user_id));
let groups = identities
    .get_direct_group_ids(ctx.clone(), GetDirectGroupIdsRequest::new(user))
    .await? // an error: the groups are not known
    .group_ids;

let request = GetGroupStateRequest::new(TenantId(tenant_id), UserGroupId(group_id));
let group = identities.get_group_state(ctx, request).await?;
match group.state {
    UserGroupState::Absent => { /* the tenant has no such group */ }
    UserGroupState::Active => { /* the group exists */ }
    UserGroupState::Deleting => { /* its deletion runs, and its members are still members */ }
    // Needed by the compiler. A state that this version does not know is an error.
    _ => {}
}
```

**An answer is not filtered.** It has groups that the user, or whoever looks at a page, may not see. What one viewer
may see is in [`IdentityDirectoryApi`](#read-what-a-viewer-sees). Services of the platform call this contract, and
the answer is the same for each of them. The gear has no route for it on the tenant plane.

**The context.** Always pass `PlatformSecurityContext::outbound_marker()`. Over the network the client sends the
workload credential of your process, the one of its setting `oop_http.internal_auth`. Without one it sends nothing.

**What the set of groups has.** Every group that the user is a direct member of, at most 10 000. If the provider
nests groups, a group is not in the set only because it is the parent of another one. A parent group that has the
user as a member itself is in the set. A group whose deletion has begun is in the set until it is gone. The two
operations are two reads: a group of the set can be `Absent` in a later call.

**What an empty set means.** The user has no groups, or the provider does not know the user. The resolver cannot
tell what kind of identity an id belongs to. For the id of a service account the set is empty too, and that says
nothing. A nil id is `InvalidArgument`: an anonymous identity has nil ids, and it is no user.

**What the state of a group means.** `Absent`: the tenant has no group with this id. A group of another tenant is
absent too, and so is every group of a tenant that the provider does not know. `Deleting`: the deletion has begun
and is not over. A provider that deletes a group at once never has this state.

**What `role_assignable` means.** `true` says that the provider has marked this group as one for roles. `false` says
that it has not, or that it has no such mark. A provider can mark each group on its own or all its groups at once.
The documentation of the plugin says what the mark means at its provider. It does not depend on the state, and for an
absent group it is `false`.

**What an error means.** The fact is not known. There is no partial answer, and no failure looks like an empty set
or an absent group.

| Error | Meaning |
|---|---|
| `ServiceUnavailable` | No plugin, no provider or no resolver now, or a plugin that is too slow. Or the workload credential of your process is not available now. Can have a hint when to retry |
| `DeadlineExceeded` | A remote resolver did not answer within the timeout of the client |
| `InvalidArgument` | A nil id, an input that an older resolver does not know, or the plugin refused the request |
| `Unauthenticated` | The workload credential of your process is wrong, or it has none. Or the resolver does not serve this contract, see [below](#over-the-network) |
| `PermissionDenied` | The host of the resolver refuses the workload credential of your process |
| `Internal` | Anything else, also an answer that breaks the contract, is only a part of one, or has a state that this version does not know |

**How old an answer is.** It is read from the provider for each call. Neither the SDK nor the resolver keeps it. An
answer has no time in it and does not say how old it is.

**How long a call takes.** The provider can be in another process. A call inside a database transaction holds the
transaction for as long as the provider needs.

**Get the client in `post_init`, and call it from `start` on.** A resolver in the same process answers only after
its own `post_init`. The host runs `post_init` for one gear after the other, and `#[toolkit::consumes]` gives them
no order. So a call in your `post_init` can be `ServiceUnavailable`. **Never wait there for an answer:** if the
resolver comes after your gear, the start-up hangs for ever. An entry in `deps` would give the order, but then your
gear starts only with a resolver in its own process. A gear with the capability `system`, one that the host starts
before all others, can use only a resolver in another process: with one in its own process the host does not start.

## Read what a viewer sees

```rust,ignore
#[toolkit::consumes(contract = identity_resolver_sdk::IdentityDirectoryApi, from = "identity-resolver")]
```

```rust,ignore
use identity_resolver_sdk::{GetUsersRequest, IdentityDirectoryApi, TenantId, UserId};

// In `post_init`: get the client and keep it, as above.
let directory = ctx.client_hub().get::<dyn IdentityDirectoryApi>()?;
```

```rust,ignore
// In a handler. `viewer` is the `SecurityContext` of the request that you serve.
// One call for each tenant on the page. It takes at most 100 different ids, so split a longer
// list.
let request = GetUsersRequest::new(TenantId(home_tenant_of_the_users), user_ids);
let users = directory
    .get_users(viewer.clone(), request)
    .await? // an error: the records are not known
    .users;
```

- **The viewer is the context of the request that you serve.** The provider checks by it what the viewer may see.
  Over the network the bearer in it travels, and a context without a bearer is `Unauthenticated`. With a resolver in
  the same process it depends on the plugin: a provider in another service can need the bearer too.
- **The tenant** is the home tenant of the users, or the owner of the groups. Nobody tries another one. The same
  user id in another tenant is another person, or nobody. An id of a user without the tenant names nobody.
- **An id that is not in the answer** is missing or hidden, and nothing tells which. `get_user` and `get_group` give
  the same `NotFound` for both.
- **A name is not an id.** Two users can have the same name, and a name can change. Each name in `UserInfo` is
  optional: the provider does not have it, or the viewer may not see it. `GroupInfo` always has the name of the group:
  a group whose name the viewer may not see is not in the answer.
- **An answer is for one viewer and one moment**: for this viewer, this tenant and these ids, at the moment of the
  call. Another viewer of the same tenant can get fewer records. Neither the SDK nor the resolver keeps a record.
  Nothing tells you when a viewer loses a permission, when a record becomes hidden, or when a person changes or
  removes a name.
- **The records are data of persons.** The `Debug` forms show no name, no address and no id of a user. `serde_json`
  does.

`is_user_in_tenant` asks the authority whether a user belongs to a tenant. It says whether a person exists, also one
whose record the viewer may not see. So the viewer needs a permission of its own for it, and gets `PermissionDenied`
without it. `in_tenant: false` means that the authority says so. An error does not mean it, and a record that is
left out does not either.

| Error | Meaning |
|---|---|
| `PermissionDenied` | The viewer may not use this operation in this tenant, or there is no such tenant |
| `Unauthenticated` | There is no viewer in the context, or the credential of the viewer is missing, wrong or expired |
| `InvalidArgument` | No ids, more than 100 different ones, a nil id, or an input that an older resolver does not know |
| `ServiceUnavailable`, `DeadlineExceeded`, `Internal` | As [above](#read-complete-facts): the records are not known now |

## Over the network

`#[toolkit::consumes]` builds the REST client when the process has no resolver. It finds a resolver in the service
directory. The client sends each call once and follows no redirect.

A resolver serves each contract on its own: `IdentityResolverApi` with `rest.enabled: true`, and
`IdentityDirectoryApi` with `rest.directory_enabled: true`. It is in the service directory when it serves at least
one, and the directory does not say which. If it does not serve the one that you call, you get an error and never an
empty answer: `ServiceUnavailable`, or `Unauthenticated` from a host that checks the tokens of users. Such a host
wants the token of a user before it says that it does not know a path.

You have one endpoint for both contracts. If you need both, you need a resolver that serves both, or a resolver in
your own process that takes the names from another one. If the service directory lists several resolvers, your calls
go to each of them in turn.

A service with several gears is in the service directory under the name of its main gear, its root gear. If the
resolver runs in the service of another gear, a lookup does not find it. Then set its `endpoint`.

The client wants an `https` endpoint. If the network between the services encrypts and authenticates each hop, allow
`http` for this dependency. Without it a call to an `http` endpoint is `ServiceUnavailable`, and a warning says
so:

```yaml
gears:
  my-gear:
    clients:
      consumes:
        identity-resolver:
          endpoint: "http://users-and-groups.example:8080"  # in place of the service directory
          require_tls: false                                 # allows `http`
          timeout: 2s                                        # default 30s, also for the lookup
```

## Write a plugin

1. Implement `IdentityResolverPluginBackend`, or `IdentityDirectoryPluginBackend`, or both. The rules are in their
   documentation and in [DESIGN 4.4](../docs/DESIGN.md#44-rules-for-plugins).
2. For each contract publish an instance of its plugin type (`IdentityResolverPluginSpecV1`,
   `IdentityDirectoryPluginSpecV1`) with your vendor and priority, and bind the client to it in `init`. The
   [static plugin](../plugins/static-identity-plugin/src/gear.rs) shows it for both.
3. Say in your documentation what the mark behind `role_assignable` means at your provider, or that there is none.
4. Run the conformance suite of each contract against your own storage:

```rust,ignore
use identity_resolver_sdk::testing::{conformance, directory_conformance};

#[tokio::test]
async fn complete_facts() {
    // What your source has: a mark for roles, and a deletion that can be seen while it
    // runs. Leave out what it does not have. If one setting marks all groups at once, take
    // `with_role_mark_for_every_group()`.
    let source = conformance::Source::new().with_role_mark().with_visible_deletion();
    conformance::run(source, |groups| async move {
        Arc::new(my_plugin_with(groups)) as Arc<dyn IdentityResolverPluginBackend>
    })
    .await;
}

#[tokio::test]
async fn what_a_viewer_sees() {
    directory_conformance::run(|directory| async move {
        // Hide each record from the viewers in its `hidden_from`, and from nobody else.
        // Give `directory.viewers` their permissions. If your provider has one permission for
        // all users of a tenant, take `run_without_hidden_users`.
        Arc::new(my_directory_plugin_with(directory)) as Arc<dyn IdentityDirectoryPluginBackend>
    })
    .await;
}
```

5. Test the rules that the suite cannot see: a change is visible at the next call, a source that fails is an
   error, a group is not in the answer only because it is the parent of another one, and no two groups have one
   id. For `IdentityDirectoryApi`: the permission to verify a user is checked before the user is looked up. If your
   source can fail for some of the records, set that up and run `directory_conformance::failing_source`.

The viewers of the directory suite have no bearer. If your plugin needs one, let the builder return a wrapper around
your plugin that adds the bearer of `ctx.subject_id()` to each context.

## Test a consumer

```rust,ignore
use identity_resolver_sdk::testing::{MockIdentityResolver, TestGroup};

let group = TestGroup::new(tenant, group, [user]).role_assignable();
let mock = Arc::new(MockIdentityResolver::new([group.clone()]));
hub.register::<dyn IdentityResolverApi>(mock.clone());
// ... the user has one group ...
mock.set_groups([group.deleting()]);
// ... its deletion has begun ...
mock.fail_with(CanonicalError::service_unavailable().create());
// ... and now nothing is known.
```

`MockIdentityDirectory` is the same for `IdentityDirectoryApi`. It can hide a record from one viewer:

```rust,ignore
use identity_resolver_sdk::UserInfo;
use identity_resolver_sdk::testing::{MockIdentityDirectory, TestDirectory, TestUser, TestViewer};

let viewer = TestViewer::new(subject, tenant);
let ann = UserInfo::new(ann, tenant).with_display_name("Ann");
let bob = TestUser::new(UserInfo::new(bob, tenant)).hidden_from([&viewer]);
let holds = TestDirectory::new().with_users([ann.into(), bob]);
let mock = Arc::new(MockIdentityDirectory::new(holds));
```
