# cf-gears-settings-service-sdk

Public SDK for the `settings-service` gear: the traits a consuming gear calls,
the value objects its keys are made of, and the value-type catalogue a
declaration picks from — or goes beyond, with a value type a module registers in
its own namespace. The implementation lives in
[`cf-gears-settings-service`](../settings-service); nothing here depends on it.

## Setting keys

A setting's key is a GTS **type** identifier, for both authoring parties:

```text
gts.cf.core.settings.setting_type.v1~acme.billing.network.enable_proxy.v1~
└──── gear-owned abstract base ────┘└──── the setting, four tokens ─────┘
```

- The **base** is owned by the Settings gear, defined here and published with
  the gear's manifest before any init.
- The **derived half** is the setting: `<vendor>.<package>.<category>.<name>`
  before its version, the category always the third token. A module supplies
  its own half; an admin-authored setting is composed as
  `<vendor>.settings.<category>.<name>.vN`.
- The trailing `~` makes the key a **type**, not an instance — which is what
  lets an authorization policy name one setting, or a wildcarded subtree of
  settings, as its resource.

The value's *shape* is a separate fact of the declaration, `value_type_id`,
naming one of the catalogue types below. Grammar validation is delegated to
`gts-id`, the platform's single source of truth for GTS identifiers. Contract
source: [ADR-002](../docs/ADR/ADR-002-setting-key-gts-type-id.md), which
supersedes the retired instance-id decision.

`SettingKey` parses and composes those keys (`parse`, `compose`,
`contributed`) and reads their parts without allocating (`base_type`,
`derived_half`, `category_slug`, `leaf_slug`, `major`,
`version_stripped_path`).

## Declaring a setting by its own type

A gear that owns a setting can state it once, as a JSON document, and hand the
document in. The document is the setting's own GTS type, derived from the
second base this SDK publishes, `gts.cf.core.settings.setting_type.v2~`:

```json
{
  "$id": "gts://gts.cf.core.settings.setting_type.v2~acme.billing.invoices.default_timing.v1~",
  "$schema": "http://json-schema.org/draft-07/schema#",
  "title": "Default billing timing",
  "description": "Whether a charge is billed in advance or in arrears.",
  "allOf": [{ "$ref": "gts://gts.cf.core.settings.setting_type.v2~" }],
  "properties": {
    "value": {
      "type": "object",
      "required": ["timing"],
      "properties": {
        "timing": { "type": "string", "enum": ["advance", "arrears"], "default": "advance" }
      },
      "additionalProperties": false
    }
  },
  "x-gts-traits": { "scope_class": "local", "data_classification": "public" }
}
```

- `$id` is the setting key. A key under the second base is a setting declared
  this way (`SettingKey::is_declared_by_type`); the same derived half under the
  first base is another setting.
- `value` is the value of the setting and is always an object: a setting of one
  flag or one text is an object of one field. The type states its fields in
  place. The base refuses a bare string, number, boolean or array: the types
  registry at the admission of the type, the service at every write.
- The Schema Default is put together from the `default` of each field; a field
  that states none is left out of it, and an object field without a `default`
  contributes the defaults of its own fields. A `default` stated on `value`
  itself is taken as the whole Schema Default instead; where the type states
  more than one, the last in document order is taken. The result must be a
  valid value, so a required field needs a `default` of its own or a place
  in the `default` of `value`.
- `title` and `description` are the label and the description.
- `x-gts-traits` carries the rest of the declaration. `scope_class` (`global`,
  `cascading`, `local`) and `data_classification` (`public`, `pii`, `secret`)
  are required; `mode`, `requires_step_up`, `anonymous_exposable`,
  `domain_affinity` and `licence_feature` are optional, with the defaults
  `gts::setting_traits_schema()` states. `domain_affinity` and
  `licence_feature` are at most 256 characters each. The Settings Service
  checks them when the type is handed in and refuses a trait outside that
  vocabulary, as the types registry does at admission. A `secret` setting
  states no default on any field: its Schema Default is the empty object.
- The type states nothing about `tenant_id`, `subject_type` and `subject_id`:
  those are the record's own fields, and a type that constrains one of them is
  not declared.

A stored value is returned as it was stored: a field the tenant left out is
absent from the answer, and the reader applies the field's default itself.

The type can change in place where the registry finds the change compatible
with what is published and the Schema Default stays what it was: a new
optional field of `value` that states no default, a wider enumeration, another
label, description, or a trait other than the scope class. A changed Schema
Default or scope class, and a change that refuses a value the published type
accepts (a new required field, a narrower field), is a new major of the
setting.

`data_classification` does not change to or from `secret`, in place or at a
new major: the declaration is refused as `secretness_changed`, and while the
process carries a type that disagrees with the declared setting a set of it
is refused with `409`. A setting that has to change sides is published under
another name. The rule at a new major holds while the earlier major is
active, because the upgrade would carry its values across the boundary. Once
the owner has retired the earlier major, a new major on the same path is a
fresh declaration of either kind and carries no values.

The gear does one thing with the document: from its own `init`, at every
start, it hands it to the Settings Service:

```rust
let settings = ctx.client_hub().get::<dyn SettingsContributionClient>()?;
let result = settings
    .register_settings(&security_ctx, "acme-billing".to_owned(), documents)
    .await?;
for refused in &result.errors {
    // A defect of this gear's own document: `refused.key` is its `$id`,
    // `refused.code` the stable reason.
}
```

The call is the one place the gear states the type. The service declares the
setting from the document handed in, and registers the same document in the
types registry itself, for whoever reads types: a client that renders the
form of a value finds the type under the declaration's `value_type_id`. The
gear does not list its setting types in its own GTS manifest
(`gts_publication(...)`): a type stated in two places is two statements to
keep in step.

A document reaches the registry only when its declaration would stand. What
would refuse the declaration is asked first, with nothing written, of every
document of the call together: two documents that file one name in one
category are not both registered, the next major of a secret is not
registered while the Credential Store cannot answer, and a secret that states
a `default` other than the empty placeholder anywhere in its `value` is
refused as `secret_default_not_empty`. Of several majors of one setting in a
call the highest is the declaration, chosen once: when it is refused, a lower
one is not declared in its place. A document that refers to another of the
call (`$ref`) is registered after it, and is refused as `setting_type_invalid`
when that one makes no declaration.

A field that holds a GTS identifier says which with `x-gts-type-ref`,
`x-gts-instance-ref` or `x-gts-pattern-ref`, and a value is checked against
it as the registry reads it, as part of the schema: inside `if`, `anyOf` and
`oneOf` as anywhere else.

The registry's copy is written by the service and never read back by it: the
registry does not say who published a type, and takes a revision of one from
any platform caller. The gear lists `settings-service` in its `deps`, so the
client is bound before its `init` runs, and reads the setting through
`SettingsReaderClient` as any other.

- Nothing is queued. When the call returns, every setting it did not refuse
  is declared, and the gear reads it through `SettingsReaderClient` on the
  next line, in the same `init`.
- The answer names every document that made no declaration, by its `$id` as
  the gear wrote it (or by its position, `#0`, when it states none), with a
  stable `code`. One
  refused document costs no other its declaration; the call itself fails only
  when the service could not carry it out.
- A setting type may name (`$ref`) the base, the value types of this SDK's
  catalogue and any other type that the code linked into the process declares
  and the types registry holds. The service resolves the document in its own
  process, looking nothing up in the registry, and the registry resolves it
  again when the service registers it there.
- A document whose declaration the service would refuse — a default a
  `secret` setting may not have, a changed default at the same major — is
  refused before the registry is asked, and is not registered there.
- A document the types registry does not admit declares nothing and is
  reported as `setting_type_not_admitted`, with the registry's reason: a
  change the registry does not take as a revision of the type it holds (a new
  required field, a narrower field) is a new major of the setting. A registry
  that cannot be reached fails the call.
- The service checks the values of the setting against the type handed in to
  the running process, once the declaration made from it stands. A document
  that is refused, by the service or by the registry, is not that type: a
  process that held an earlier type for the setting goes on checking values
  against it, and the answer of the call is where the gear learns of the
  refusal. A setting whose gear has not handed its type in to the process —
  the gear is no longer part of the build, or has not reached its `init` —
  has an unknown type, and a write of it is refused.
- A call may carry several majors of one setting, as a gear that still
  publishes the earlier major does: the highest is the declaration, and the
  others only say what a value of their own major is checked against.
- A key another module declared is refused as `not_owner`, and that module's
  type stays what its values are checked against.

A new major of the setting is a new document with the next `.vN~`; the stored
values are carried across. A carried value the new type refuses is kept but
held for review (`needs_review`) and left out of resolution until an
administrator corrects it: its tenant reads what it inherits, or the Schema
Default, in the meantime. A narrower type at a new major therefore
changes what such a tenant reads. The Schema Default of a `secret` setting
is a placeholder and no credential: a tenant with nothing to inherit gets
`SecretNotConfigured` where it resolves the secret.

## Traits

`SettingsReaderClient` — what a consuming gear resolves from `ClientHub`:

- `get_effective` / `get_effective_bulk` — the effective value at a scope, with
  its source and inheritance trail. A failure is reported as a failure: the
  reader never substitutes the Schema Default.
- `resolve_secret` — the sole path to a secret's plaintext, over the opaque
  `SecretHandle` a read hands out, authorized per setting and audited.

`SettingsContributionClient` — what a gear contributing its own settings
calls in its init: `register_declarations` for declarations it spells out,
`register_settings` for settings declared by their own types (above) —
both an idempotent reconcile, run on every start — and `retire_declarations`.
All three are per-item, so one bad entry does not sink the set. A setting
declared by its type needs `retire_declarations` to end, like any other:
leaving its document out of a later call retires nothing, and the setting
stays declared until its owner calls it with the full setting key and the
module name it declared the setting under.

Both return `Result<_, CanonicalError>` on the wire; `SettingsError` is the
typed projection a consumer matches on — `Unavailable`, `Retired`, `NotFound`,
`SecretNotConfigured`, `Unauthorized`, `Other` — per
[ADR 0005](../../../docs/arch/errors/ADR/0005-cpt-cf-adr-sdk-canonical-projection.md).

## Value-type catalogue

`catalogue::CATALOGUE` ships one registered type per shape a setting may take —
`bool_flag`, `string`, `text`, `secret_string`, `integer`, `number`, `port`,
`duration_seconds`, `url`, `hostname`, `ipv4`, `email`, `cron`, `regex`, `json` — each
under `gts.cf.core.settings.type_<name>.v1~`, with its JSON Schema and trait
set. A declaration names one of these; the service validates every value
against it, and the traits drive both rendering and the checks the shape alone
cannot express.
