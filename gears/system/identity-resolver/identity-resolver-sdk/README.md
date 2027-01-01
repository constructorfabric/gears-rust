# Identity Resolver SDK

The contract of the [Identity Resolver](../README.md), a gear that gives information about users: the records with
their names, as far as one viewer may see them, and whether a user belongs to a tenant. A plugin reads the users from
their provider. This page is all that a consumer needs.

| Word | Meaning here |
|---|---|
| Provider | The system that owns the users, for example the identity provider of a company |
| Tenant | A customer or an organization. A user has one home tenant |
| Viewer | The user or service that looks at records |
| Bearer | The token of a user in a request |
| Service directory | Where the platform keeps the addresses of its running services |
| Plugin | A gear that reads the users of one provider, in the process of the resolver |
| Host | The program that runs one or more gears in a process. It runs `init` of all gears, then `post_init` of all gears, then `start` |
| ClientHub | Where a gear gets the client of a contract, in each process one |
| GTS | The ids of types and of their instances. Only a plugin needs them |

## What it contains

- `IdentityResolverApi`: what one viewer may see. `get_users` gives users with their names, and
  `is_user_in_tenant` says whether a user belongs to a tenant. For whoever shows records to a person.
- `IdentityResolverApiExt`: `get_user`, the lookup of one user.
- `IdentityResolverPluginBackend`: what a plugin implements. The same two operations.
- `TenantId`, `UserId`, `UserRef`: ids that cannot stand in for each other. `TenantId` is the type of the Tenant
  Resolver SDK. A `UserRef` is a user id with the home tenant. The `Debug` form of a `UserId` hides the id.
- `UserInfo`: a user with their names. Its `Debug` form shows no name.
- `IdentityResolverPluginSpecV1`: the GTS type of the plugins.

| Feature | What it adds |
|---|---|
| `rest-client` | A client that asks the service directory and one for a fixed endpoint |
| `otel` | The metric `http.client.request.duration` for the calls of the REST clients |
| `rest-server` | Registration of the routes, for the resolver |
| `test-util` | `testing`: a mock and a conformance suite. Only for a dev-dependency |

## Read what a viewer sees

Declare the contract on your gear, and enable the feature `rest-client`:

```rust,ignore
#[toolkit::consumes(contract = identity_resolver_sdk::IdentityResolverApi, from = "identity-resolver")]
#[toolkit::gear(name = "my-gear")]
pub struct MyGear;
```

```rust,ignore
use identity_resolver_sdk::{
    GetUsersRequest, IdentityResolverApi, IdentityResolverApiExt as _, TenantId, UserId, UserRef,
};

// In `post_init`: get the client and keep it. With a resolver in this process it is
// the local client, otherwise a REST client. Do not call it here.
let identities = ctx.client_hub().get::<dyn IdentityResolverApi>()?;
```

```rust,ignore
// In a handler. `viewer` is the `SecurityContext` of the request that you serve.

// One record: who made this change?
let author = UserRef::new(TenantId(home_tenant_of_the_user), UserId(user_id));
let author = identities.get_user(viewer.clone(), author).await?; // `NotFound`: missing or hidden

// A page of records: one call for each tenant on the page. It takes at most 100 different
// ids, so split a longer list.
let request = GetUsersRequest::new(TenantId(home_tenant_of_the_users), user_ids);
let users = identities
    .get_users(viewer.clone(), request)
    .await? // an error: the records are not known
    .users;
```

- **The viewer is the context of the request that you serve.** The provider checks by it what the viewer may see.
  Over the network the bearer in it travels, and a context without a bearer is `Unauthenticated`. With a resolver in
  the same process it depends on the plugin: a provider in another service can need the bearer too.
- **The tenant** is the home tenant of the users. Nobody tries another one. The same user id in another tenant is
  another person, or nobody. An id of a user without the tenant names nobody.
- **An id that is not in the answer** is missing or hidden, and nothing tells which. `get_user` gives the same
  `NotFound` for both.
- **A name is not an id.** Two users can have the same name, and a name can change. Each name in `UserInfo` is
  optional: the provider does not have it, or the viewer may not see it.
- **An answer is for one viewer and one moment**: for this viewer, this tenant and these ids, at the moment of the
  call. Another viewer of the same tenant can get fewer records. Neither the SDK nor the resolver keeps a record.
  Nothing tells you when a viewer loses a permission, when a record becomes hidden, or when a person changes or
  removes a name.
- **The records are data of persons.** The `Debug` forms show no name, no address and no id of a user. `serde_json`
  does.

`is_user_in_tenant` asks the provider whether a user belongs to a tenant. It is for a gear that is about to store a
reference to a user, for example an owner or an assignee: the answer is a yes or a no, without the profile. It says
whether a person exists, also one whose record the viewer may not see. So the viewer needs a permission of its own
for it, and gets `PermissionDenied` without it. `in_tenant: false` means that the provider says so. An error does
not mean it, and a record that is left out does not either.

**What an error means.** The answer is not known. There is no partial answer, and no failure looks like a user who
is not there.

| Error | Meaning |
|---|---|
| `PermissionDenied` | The viewer may not use this operation in this tenant, or there is no such tenant |
| `Unauthenticated` | There is no viewer in the context, or the credential of the viewer is missing, wrong or expired |
| `InvalidArgument` | No ids, more than 100 different ones, a nil id, an input that an older resolver does not know, or the plugin refused the request |
| `ServiceUnavailable` | No plugin, no provider or no resolver now, or a plugin that is too slow. Over the network also: more calls at once than `max_concurrent_requests` of the client, 128 by default. Such a call is not sent. Can have a hint when to retry |
| `DeadlineExceeded` | A remote resolver did not answer within the timeout of the client |
| `Internal` | Anything else, also an answer that breaks the contract or is only a part of one |
| `NotFound` | Only from `get_user`: the user is missing or hidden |

**How old an answer is.** It is read from the provider for each call. An answer has no time in it and does not say
how old it is.

**How long a call takes.** The provider can be in another process. A call inside a database transaction holds the
transaction for as long as the provider needs.

**Get the client in `post_init`, and call it from `start` on.** A resolver in the same process answers only after
its own `post_init`. The host runs `post_init` for one gear after the other, and `#[toolkit::consumes]` gives them
no order. So a call in your `post_init` can be `ServiceUnavailable`. **Never wait there for an answer:** if the
resolver comes after your gear, the start-up hangs for ever. An entry in `deps` would give the order, but then your
gear starts only with a resolver in its own process. A gear with the capability `system`, one that the host starts
before all others, can use only a resolver in another process: with one in its own process the host does not start.

## Over the network

`#[toolkit::consumes]` builds the REST client when the process has no resolver. It finds a resolver in the service
directory. The client sends the bearer of the viewer and no other credential. It sends each call once and follows
no redirect.

A resolver serves the contract to other processes with `rest.enabled: true`, and only then it is in the service
directory. If the service directory lists several resolvers, your calls are spread over them. A resolver with a wrong
vendor in its configuration is listed too, and each call that reaches it is `ServiceUnavailable`.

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
          endpoint: "http://users.example:8080"  # in place of the service directory
          require_tls: false                     # allows `http`
          timeout: 2s                            # default 30s, also for the lookup
```

## Write a plugin

1. Implement `IdentityResolverPluginBackend`. The rules are in its documentation and in
   [DESIGN 4.4](../docs/DESIGN.md#44-rules-for-plugins).
2. Publish an instance of the plugin type `IdentityResolverPluginSpecV1` with your vendor and priority, and bind the
   client to it in `init`. The [static plugin](../plugins/static-identity-plugin/src/gear.rs) shows it.
3. Say in your documentation which permission or rule is behind each operation.
4. Run the conformance suite against your own provider:

```rust,ignore
use identity_resolver_sdk::testing::conformance;

#[tokio::test]
async fn what_a_viewer_sees() {
    conformance::run(|records| async move {
        // Hide each user from the viewers in its `hidden_from`, and from nobody else.
        // Give `records.viewers` their permissions: `may_look_up` and `may_verify`.
        Arc::new(my_plugin_with(records)) as Arc<dyn IdentityResolverPluginBackend>
    })
    .await;
}
```

5. Test the rules that the suite cannot see: a change is visible at the next call, and a permission is checked before
   the user is looked up. The documentation of `conformance` has the whole list. If your provider can fail for some of
   the users, set that up and run `conformance::failing_provider`: each call for such a user must be
   `ServiceUnavailable`, or `DeadlineExceeded` for a provider that was too slow.

**A provider that cannot keep one of these two rules** leaves it out. Say so in the documentation of your plugin:

| Your provider | Run |
|---|---|
| Has one permission for all users of a tenant, and hides no single user | `conformance::Suite::new().without_hidden_users().run(build)` |
| Has no permission for `get_users`: every subject of a tenant may look up its users | `conformance::Suite::new().without_lookup_permission().run(build)` |

A provider can be both. Then take both, one after the other, before `run`.

**The users of the suite.** Your provider must be able to hold them. Each has a username, and no two users of a tenant
have the same one. One has a first name, a last name, a display name of the form "first last" and an e-mail address
too. The others have no first and no last name. One of them has a display name, and the suite does not
demand it: a provider that forms the display name from the other two shows none for this user.

**The viewers of the suite** have no bearer. If your plugin needs one, let the builder return a wrapper around
your plugin that adds the bearer of `ctx.subject_id()` to each context.

## Test a consumer

`MockIdentityResolver` has users in memory and keeps the rules that a plugin keeps. It answers only the viewers that
you give it, and everybody else gets `PermissionDenied`. A `TestViewer` may look up users, unless you take
`without_lookup()`, and may verify them only with `with_verification()`. The mock can hide a user from one viewer. It
does not normalize an error as the resolver does: it hands out the error that you set. So set only the
categories of the table above, and assert the category and not the reason:

```rust,ignore
use identity_resolver_sdk::UserInfo;
use identity_resolver_sdk::testing::{MockIdentityResolver, TestRecords, TestUser, TestViewer};

let viewer = TestViewer::new(subject, tenant);
let ann = UserInfo::new(ann, tenant).with_display_name("Ann");
let bob = TestUser::new(UserInfo::new(bob, tenant)).hidden_from([&viewer]);
let holds = TestRecords::new().with_users([ann.into(), bob]).with_viewers([viewer]);
let mock = Arc::new(MockIdentityResolver::new(holds));
hub.register::<dyn IdentityResolverApi>(mock.clone());
// ... the viewer gets the name of Ann, and no record of Bob ...
mock.fail_with(CanonicalError::service_unavailable().create());
// ... and now nothing is known.
```
