# Static identity plugin

Users with their names for the [Identity Resolver](../../README.md) from the configuration. It implements
`IdentityResolverPluginBackend`.

**Do not use it in production.** Users change only with a restart, and whoever can write the configuration decides
who exists and who sees whom. The plugin is for local development and for tests, and it shows how a plugin is
built. It is the only plugin of the Identity Resolver in the repository: a deployment brings the plugin for its
real provider.

## Configuration

```yaml
gears:
  static-identity-plugin:
    config:
      vendor: constructorfabric   # the resolver selects by it
      priority: 100               # the lowest value wins
      users:                      # all users; required, also when there are none: []
        - tenant_id: "00000000-df51-5b42-9538-d2b56b7ee953"
          id: "11111111-6a88-4768-9dfc-6bcd5187d9ed"
          username: ann.lee       # this and the next four are optional
          first_name: Ann
          last_name: Lee
          display_name: Ann Lee
          email: ann.lee@example.com
        - tenant_id: "00000000-df51-5b42-9538-d2b56b7ee953"
          id: "33333333-6a88-4768-9dfc-6bcd5187d9ed"
          username: bob.ray
          hidden_from:            # these viewers do not see the user; or `everyone`
            - "22222222-6a88-4768-9dfc-6bcd5187d9ed"
      verifiers:                  # who may use `is_user_in_tenant`; default: nobody
        - tenant_id: "00000000-df51-5b42-9538-d2b56b7ee953"
          subject_id: "11111111-6a88-4768-9dfc-6bcd5187d9ed"
```

The start-up fails for

- missing `users`: a plugin that nobody configured must not say that nobody is there;
- an unknown key, or an entry without one of its required fields;
- a nil UUID;
- a user that is there twice in one tenant, or a verifier or a subject in `hidden_from` that is there twice.

A message names the place, for example `users[0].email` or `users[1].hidden_from[0]`, and not the value: that can be
a name or an address. The exceptions are `vendor` and `priority`. They are read earlier, to publish the plugin, and a
message about them has the wrong value in it.

The plugin publishes one plugin instance, `cf.builtin.static_identity_resolver.plugin.v1`, with this vendor and
priority.

## What a viewer sees

The rule behind each operation:

- `get_users`: there is no permission for it. **Every subject of a tenant may look up the users of that tenant**, and
  sees those who are not hidden from them. A question about another tenant is `PermissionDenied`, also about one that is
  not in the configuration.
- `hidden_from: everyone` hides a user from every viewer, and a list of subjects from these viewers only. So two
  viewers of one tenant can see different records.
- A hidden and a missing user are both left out.
- `is_user_in_tenant` needs an entry in `verifiers`: the viewer and the own tenant. Without it the answer is
  `PermissionDenied`. For a hidden user it is `true`.

## Testing

```bash
cargo test -p cf-gears-static-identity-plugin
```

The tests run the conformance suite of the SDK, without the rule about a permission for `get_users`
(`Suite::without_lookup_permission`). They also let the real types registry admit the published plugin instance.
