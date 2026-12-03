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

## Declaring a setting by publishing its type

A gear that owns a setting can state it once, as a JSON document, and call
nothing. The document is the setting's own GTS type, derived from the second
base this SDK publishes, `gts.cf.core.settings.setting_type.v2~`:

```json
{
  "$id": "gts://gts.cf.core.settings.setting_type.v2~acme.billing.invoices.default_timing.v1~",
  "$schema": "http://json-schema.org/draft-07/schema#",
  "title": "Default billing timing",
  "description": "Whether a charge is billed in advance or in arrears.",
  "allOf": [{ "$ref": "gts://gts.cf.core.settings.setting_type.v2~" }],
  "properties": {
    "payload": { "type": "string", "enum": ["advance", "arrears"], "default": "advance" }
  },
  "required": ["payload"],
  "x-gts-traits": { "scope_class": "local" }
}
```

- `$id` is the setting key. A key under the second base is a setting declared
  this way (`SettingKey::is_declared_by_type`); the same derived half under the
  first base is another setting.
- `payload` is the shape of the value — written in place, or a `$ref` to a
  catalogue type — and its `default` is the Schema Default, which is mandatory.
- `title` and `description` are the label and the description.
- `x-gts-traits` carries the rest of the declaration. Only `scope_class`
  (`global`, `cascading`, `local`) is required; `mode`, `data_classification`,
  `requires_step_up`, `anonymous_exposable`, `domain_affinity`,
  `licence_feature` and the value traits (`secret`, `multiline`, `regex`,
  `cron_dialect`, `dynamic_enum_source`, `entity_reference`) are optional, with
  the defaults `gts::setting_traits_schema()` states. The types registry checks
  them at admission.

The gear publishes the document with its GTS manifest
(`gts_publication(...)`). The Settings gear finds it in the types registry at
its own init — every manifest is admitted before any `init` — and declares the
setting; the owning gear reads it through `SettingsReaderClient` as any other.
A new major of the setting is a new document with the next `.vN~`; the stored
values are carried across.

## Traits

`SettingsReaderClient` — what a consuming gear resolves from `ClientHub`:

- `get_effective` / `get_effective_bulk` — the effective value at a scope, with
  its source and inheritance trail. A failure is reported as a failure: the
  reader never substitutes the Schema Default.
- `resolve_secret` — the sole path to a secret's plaintext, over the opaque
  `SecretHandle` a read hands out, authorized per setting and audited.

`SettingsContributionClient` — what a gear contributing its own settings by a
call uses: `register_declarations` (an idempotent reconcile, run on every
start) and `retire_declarations`, both per-item so one bad entry does not sink
the set. A setting declared by publishing its type (above) needs neither.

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
