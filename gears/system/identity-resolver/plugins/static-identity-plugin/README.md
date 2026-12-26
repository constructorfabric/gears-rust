# Static identity plugin

Users and groups with their names for the [Identity Resolver](../../README.md) from the configuration. It supplies
both contracts, `IdentityResolverApi` and `IdentityDirectoryApi`.

**Do not use it in production.** Users and groups change only with a restart, and whoever can write the
configuration can put anybody into any group. The plugin is for local development and for tests, and it shows how a
plugin is built.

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
          # hidden_from: everyone # no viewer sees the user; or a list of subjects, as below
      groups:                     # all groups; required, also when there are none: []
        - tenant_id: "00000000-df51-5b42-9538-d2b56b7ee953"
          id: "7d6a2f0e-5a0c-4a53-9a3c-0b7f6d0c1a11"
          name: Staff
          hidden_from:            # these viewers do not see it; the complete facts still have it
            - "22222222-6a88-4768-9dfc-6bcd5187d9ed"
          state: active           # the default; or `deleting`: its deletion has begun
          role_assignable: true   # required: whether the group has the mark for roles
          members:                # each one is in `users`, with the same tenant
            - "11111111-6a88-4768-9dfc-6bcd5187d9ed"
      verifiers:                  # who may use `is_user_in_tenant`; default: nobody
        - tenant_id: "00000000-df51-5b42-9538-d2b56b7ee953"
          subject_id: "11111111-6a88-4768-9dfc-6bcd5187d9ed"
```

The start-up fails for

- missing `users` or `groups`: a plugin that nobody configured must not say that nobody is there or has a group;
- an unknown key, or an entry without one of its required fields;
- a nil UUID;
- a user that is there twice in one tenant, or a verifier or a subject in `hidden_from` that is there twice;
- a group id that is there twice, also in two tenants;
- a member that is there twice in one group, or that is not in `users`. Otherwise one contract knows the user and the
  other one does not.

A message names the place, for example `groups[2].members[0]` or `users[0].email`, and not the value: that can be a
name or an address. The exceptions are `vendor` and `priority`. They are read earlier, to publish the plugin, and a
message about them has the wrong value in it.

A user who is in no group has an empty set. A group with `state: deleting` is still in the set of its members. A
group that is not in the list is absent.

**What the mark for roles means here:** it is the setting `role_assignable` and nothing more. The plugin checks
nothing because of it.

## What a viewer sees

- A viewer sees the users and groups of the own tenant that are not hidden from them, and nothing else. A question
  about another tenant is `PermissionDenied`, also about one that is not in the configuration.
- `hidden_from: everyone` hides a record from every viewer, and a list of subjects from these viewers only. So two
  viewers of one tenant can see different records.
- A hidden and a missing record are both left out.
- `is_user_in_tenant` needs an entry in `verifiers`: the viewer and the own tenant. Without it the answer is
  `PermissionDenied`. For a hidden user it is `true`.

## Testing

```bash
cargo test -p cf-gears-static-identity-plugin
```

The tests run both conformance suites of the SDK.
