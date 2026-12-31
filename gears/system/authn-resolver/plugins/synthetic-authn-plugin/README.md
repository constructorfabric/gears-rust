# Synthetic AuthN Plugin

An AuthN resolver plugin for load tests. The bearer token itself names the tenant and the subject, so the server needs
no list of tokens. A test can use 10 users or 10,000,000 users with the same small configuration.

**Do not use it in production.** A token is not a secret: everybody who knows the prefix can act as any subject of any
tenant.

## Configuration

```yaml
gears:
  synthetic-authn-plugin:
    config:
      vendor: constructorfabric
      token_prefix: perf
      token_scopes: ["*"]
```

| Key | Meaning | Default |
|-----|---------|---------|
| `vendor` | Vendor of the plugin instance | `constructorfabric` |
| `priority` | Priority of the plugin instance. A lower number wins. The default is the last priority there is, so every plugin of its vendor with a lower number is chosen before it, in any order of the list. Only a plugin that is set to `32767` too ties with it, and the first listed wins a tie. Set it only to choose this plugin on purpose | `32767` |
| `token_prefix` | The first part of every token. Required. Letters, digits, `-`, and `_` | |
| `token_scopes` | The scopes of every identity | `["*"]` |
| `subject_type` | The subject type of every identity | none |

The plugin has no default for `token_prefix`. Without the configuration section, the server does not start.

## The token

```text
<token_prefix>.<tenant id>.<subject id>
```

Both ids are UUIDs. Example, with the prefix `perf`:

```text
perf.7a5e0000-0000-4000-8000-000000000001.7a5e0000-0000-4000-a000-000000010000
```

The plugin refuses every other token. It does not check that the tenant exists: that is the work of the tenant
resolver. Use `synthetic-tr-plugin` to have matching tenants.

The plugin does not issue tokens for client credentials.
