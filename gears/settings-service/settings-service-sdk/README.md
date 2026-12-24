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
  place. The base refuses a bare string, number, boolean or array, at admission
  and at every write.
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
  `licence_feature` are at most 256 characters each. The types registry
  checks them at admission and refuses a trait outside that vocabulary. A `secret` setting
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

The gear publishes the document with its GTS manifest
(`gts_publication(...)`). The Settings gear reads it at its own init from the
manifests of the gears linked into its process — not from the types registry,
whose copy it only compares and reports on — and declares the setting; the
owning gear reads it through `SettingsReaderClient` as any other. A gear that
runs in another process than the Settings gear declares no setting this way.
A new major of the setting is a new document with the next `.vN~`; the stored
values are carried across. A carried value the new type refuses is kept but
held for review (`needs_review`) and left out of resolution until an
administrator corrects it: its tenant reads what it inherits, or the Schema
Default, in the meantime. A narrower type at a new major therefore
changes what such a tenant reads. The Schema Default of a `secret` setting
is a placeholder and no credential: a tenant with nothing to inherit
resolves the secret to the **empty string**, successfully, and must check for
it before using the result as a credential (`resolve_secret`).
`SecretNotConfigured` is the other case — a credential was set and is gone
from the store.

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
the set. A setting declared by publishing its type (above) needs no
`register_declarations`. It still needs `retire_declarations` to end: dropping
the document from the manifest retires nothing, and the setting stays declared
until its owner calls it with the full setting key and the `<vendor>.<package>`
the declaration is stored under.

Both return `Result<_, CanonicalError>` on the wire; `SettingsError` is the
typed projection a consumer matches on — `Unavailable`, `Retired`, `NotFound`,
`SecretNotConfigured`, `Unauthorized`, `Other` — per
[ADR 0005](../../../docs/arch/errors/ADR/0005-cpt-cf-adr-sdk-canonical-projection.md).

## Consumer activation

`SettingsActivationClient` — for a consumer that has *materialized* a setting (a
pool sized by it, a socket bound from it) and must re-apply it when it changes:

- `subscribe(ctx, keys, tenant, handler)` registers the calling gear for exact
  keys at one tenant and returns a `SubscriptionHandle` at once. Every outcome
  is a per-key `KeyState`: `Registered` with the fresh value to materialize
  from, `Pending` (the SDK retries with backoff while the handle lives and warns
  each minute), or `Refused` (terminal). `subscribe` fails only for invalid
  input, or with `Unavailable` once the gear has stopped. Dropping a handle stops its retries and unsubscribes nothing;
  `unsubscribe()` is explicit, and it deletes a key's subscription only when no
  other live handle of the gear in the process still holds it.
- `subscribe_subtree(ctx, keys, tenant, handler)` registers the gear for the
  tenant **and the tenants below it** — what a gear that serves many tenants
  calls, once, at the top of what it serves. The handle holds one tenant
  interest. It also hears every change *written* at a tenant below its own:
  the bundle's `tenant` is then the tenant the change was written at, the value
  is re-read there, and the outcome is reported for that tenant. The tenants
  that inherit such a change get no bundle of their own. Nothing is heard of a
  self-managed tenant below, or of the tenants under one. A key the process
  already subscribes to in a way that overlaps is `Refused`
  (`RefusedReason::Overlap`).
- On a change the handler's `on_change` receives a `ChangeBundle`: the keys that
  changed at the bundle's tenant, each **re-read fresh** by the SDK (`Freshness::Fresh`
  on `get_effective` bypasses the replica's cache), with the `change_ref` that
  names the change. It returns one `ActivationOutcome` per key; the SDK reports
  them. A key delivered without a `change_ref` — the value a registration
  that committed late read — owes no report and the SDK sends none; a consumer
  that reports by itself reports every delivery that carries one, repeats
  included. A consumer that finishes later calls `report_outcome` itself. Reacting
  must be idempotent: a repeat is delivered until it is reported, or until the
  service calls the instance silent — no report within
  `activation_report_timeout_seconds`, its last deliveries spent — after which
  no repeat comes, and a late report still settles the change.
- `ActivationOutcome` carries the applied value, encoded by the SDK
  (`canonical`: RFC 8785, and a salted SHA-256 for a secret that the SDK
  computes from the plaintext the consumer applied); a failure carries a
  `detail` that must be free of values and secrets.

## Value-type catalogue

`catalogue::CATALOGUE` ships one registered type per shape a setting may take —
`bool_flag`, `string`, `text`, `secret_string`, `integer`, `number`, `port`,
`duration_seconds`, `url`, `hostname`, `ipv4`, `email`, `cron`, `regex`, `json` — each
under `gts.cf.core.settings.type_<name>.v1~`, with its JSON Schema and trait
set. A declaration names one of these; the service validates every value
against it, and the traits drive both rendering and the checks the shape alone
cannot express.
