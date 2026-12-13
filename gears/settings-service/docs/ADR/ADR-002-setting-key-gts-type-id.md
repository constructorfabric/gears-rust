---
status: accepted
date: 2026-09-05
decision-makers: Constructor Fabric Steering Committee
---

# ADR-002: Setting Key Is a GTS Type Identifier

**ID**: `cpt-cf-settings-service-adr-setting-key-gts-type-id`

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [Each setting is its own registered GTS type](#each-setting-is-its-own-registered-gts-type)
  - [The setting key is a GTS instance identifier](#the-setting-key-is-a-gts-instance-identifier)
  - [Admin settings are not GTS-registered; key is a category path](#admin-settings-are-not-gts-registered-key-is-a-category-path)
- [More Information](#more-information)
- [Amendment 2026-09-25: module-owned value types](#amendment-2026-09-25-module-owned-value-types)
- [Amendment 2026-12-02: a setting declared by its own published type](#amendment-2026-12-02-a-setting-declared-by-its-own-published-type)
- [Amendment 2026-12-07: the key is the name, the registry's UUID the identity](#amendment-2026-12-07-the-key-is-the-name-the-registrys-uuid-the-identity)
- [Amendment 2026-12-07: every setting becomes a record type](#amendment-2026-12-07-every-setting-becomes-a-record-type)
- [Traceability](#traceability)

<!-- /toc -->

## Context and Problem Statement

Events, policies, and audit records at platform level may reference only entities that carry a Global Type System identity, and that must hold for both **module-contributed** and **admin-authored** settings. An earlier decision (ADR-001, now retired) made the setting key a GTS *instance* identifier — `<value-type>~<instance-id>` — so that no type had to be registered per setting.

Two of the three premises that decision rested on no longer hold, and the design has since taken the option it rejected. This record states why, so the reversal is traceable rather than implied by the design text alone.

How should a setting be identified so that both authoring parties are uniformly GTS-referenceable **and policy-addressable**, now that the Registry supports run-time registration and the gear can own the vendor?

## Decision Drivers

* Events, policies, and audit may reference only GTS-identified entities, for **both** authoring parties.
* A **policy must be able to name one setting** as its resource (`cpt-cf-settings-service-fr-per-setting-access`). Policy resources are GTS *types*; an instance identifier cannot be a policy target.
* The Registry now accepts run-time registration (`TypesRegistryClient::register_type_schemas`, idempotent, per-item results), which removes the constraint that only a code-derived catalog could be registered.
* An admin-authored setting still has no natural GTS vendor of its own; whatever model is chosen must supply one without inventing a pseudo-vendor.
* The value's *shape* must keep coming from a curated, reviewed catalog; the service must not become a second type system.
* The leaf name is unique within its category and the full key globally unique, enforced in the Settings DB.

## Considered Options

* **Each setting is its own registered GTS type** — a gear-owned abstract base plus one derived type per setting, registered when the declaration is created.
* **The setting key is a GTS instance identifier** — the retired ADR-001 model: only value types are registered.
* **Admin settings are not GTS-registered; key is a category path** — module settings stay GTS types, admin settings use `<category-chain>/<leaf>`.

## Decision Outcome

Chosen option: **"Each setting is its own registered GTS type"**, because it is the only option under which a setting is both GTS-referenceable and a valid **policy resource** for both authoring parties, and because the two objections ADR-001 raised against it have been answered by the platform rather than argued away.

The key is `gts.cf.core.settings.setting_type.v1~<vendor>.<package>.<category>.<name>.v1~`:

1. The **abstract base** `gts.cf.core.settings.setting_type.v1~` is owned by the Settings gear, defined in its SDK, and published with the gear's manifest before any `init`. It is not part of `libs/toolkit-gts`.
2. The **derived half** is the setting. It carries exactly four name tokens before its version — `<vendor>.<package>.<category>.<name>` — with no `gts.` prefix of its own. The **category is always the third token**: a module supplies its own half and the category is read from `<namespace>`; an admin setting is composed as `<vendor>.settings.<category>.<name>.v1`, the admin supplying `<vendor>` and `<name>`.
3. The trailing `~` makes the key a **type**, not an instance — which is what lets a policy name a single setting.
4. Both authoring paths call `register_type_schemas` **before** inserting the declaration row, composing the concrete schema from the base and the setting's `value_type_id`. The composed schema carries **no `default`**: the Schema Default lives in the `default_value` column alone. Registration is idempotent, so a retried create re-registers the same type rather than minting a second one.
5. The value's **shape** remains a separate catalogue type (`gts.cf.core.settings.type_*~`) named by `value_type_id`. Identity and shape are two objects on purpose; the service still never invents value shapes. Both live in the gear's namespace: the catalogue is defined and registered by `settings-service-sdk`, so `cf.core.settings` is where it belongs — the earlier `cf.toolkit.settings` spelling named an owner no library ever took up.
6. Uniqueness stays in the Settings DB: `uq_declaration_key` on `key`, `UNIQUE(category_id, leaf_slug)` among active declarations.

### Consequences

* Every setting key is a valid GTS type id, so declaration events and audit reference module and admin settings uniformly, and a policy can target exactly one setting. There is no admin-vs-module referenceability asymmetry.
* Setting types and value types both occupy the Registry. Per-tenant values and overrides stay in the Settings DB, off the Registry hot path; nothing on the read path asks the Registry.
* Declaration creation depends on the Registry: the base must be registered first (the Registry rejects a child whose parent is absent with `FailedPrecondition`), and a create that fails to register leaves no declaration behind.
* Retiring a declaration does **not** unregister its type — the Registry has no unregister operation — which is what makes re-declare-to-revive a lookup rather than a re-mint.
* The category slug is load-bearing: it is the third token of every key declared under it, so renaming a category would re-key every one of them. Category `key` is therefore refused on update, and `algo-key-construction` in the declarations FEATURE composes keys on these terms.
* The SDK's setting-key value object must treat the derived half as a **type** (trailing `~` required) and read the value type from `value_type_id` rather than from the key's left half. ADR-001's SDK contract is superseded on both points.

### Confirmation

* SDK unit tests on the setting-key value object assert the `<base>~<derived>~` shape, the mandatory trailing `~` on the derived half, the four-token derived grammar with the category in third position, GTS grammar rejection via the platform identifier library, and byte-identical round-tripping.
* Declaration-creation tests assert that `register_type_schemas` is called before the row is inserted, that the composed schema carries no `default`, and that a registration failure leaves no row.
* Database constraints `uq_declaration_key` and `UNIQUE(category_id, leaf_slug)` enforce uniqueness independently of application code.
* Design and code review confirm that value shapes are never composed by this gear and that no read-path code consults the Registry for identity.

## Pros and Cons of the Options

### Each setting is its own registered GTS type

A gear-owned abstract base, one derived type per setting, registered when the declaration is created.

* Good, because every setting is GTS-referenceable **and** policy-addressable, for both authoring parties.
* Good, because the vendor problem dissolves: the base supplies the gear-owned root, the derived half carries the author's own vendor, and no pseudo-vendor is invented.
* Good, because the Registry now supports exactly this: idempotent run-time registration with per-item results.
* Neutral, because the Registry holds one type per setting. ADR-001 counted this as over-registration; it is the price of policy addressability, and the read path never pays it.
* Bad, because declaration creation acquires a Registry dependency and fails closed on a Registry outage.
* Bad, because there is no unregister, so retired settings leave their types resolvable forever.

### The setting key is a GTS instance identifier

The retired model: `<value-type>~<instance-id>`, only value types registered.

* Good, because the Registry stays a small curated catalog regardless of how many settings exist.
* Good, because the value type is recoverable from the key itself.
* Bad, because an instance identifier is **not a policy resource**: per-setting access control cannot name it.
* Bad, because two of its three founding premises are false today — the Registry does support run-time registration, and the gear can own the vendor.
* Bad, because it embeds the value type in the identity, so a breaking value-shape change is a new setting rather than an evolution of the same one.

### Admin settings are not GTS-registered; key is a category path

Module settings remain GTS types; admin settings use `<category-chain>/<leaf>`.

* Good, because it avoids the vendor problem for operator-created settings.
* Bad, because it abandons referenceability and policy addressability for admin settings entirely.
* Bad, because every downstream consumer must handle two key shapes.

## More Information

Supersedes ADR-001 *Setting Key Is a GTS Instance Identifier* (retired; the decision it recorded is reversed by this one). Of ADR-001's three objections to the chosen option, two were premises about the platform that have since changed — Registry run-time registration exists, and the vendor is supplied by a gear-owned base — and the third, one Registry entry per setting, is accepted as the cost of making a setting a policy resource.

The design records the decision on its own terms in DESIGN.md §6 *Open Questions* ("Setting identity — RESOLVED") and specifies it in §3 *Setting key by author* and §4.7 *When the type is registered*.

## Amendment 2026-09-25: module-owned value types

The decision driver that the value's shape "must keep coming from a curated, reviewed catalog" is relaxed by a
product decision taken in the review of the implementing PR. The catalogue under `gts.cf.core.settings.type_*~` stays
what this gear ships; a module may also register its own value type, in its own namespace and with this gear's trait
vocabulary, and name it as a setting's `value_type_id` (DESIGN §4.7 *Module-owned value types*). The part of the driver
that mattered — the service must not become a second type system — holds unchanged: every value type is a GTS type in
the Registry, and the Type Validator resolves them all the same way. The implementation already resolved any
registered type; what changed is that this is now the design, not an unenforced gap.

## Amendment 2026-12-02: a setting declared by its own published type

A gear had two things to say about one setting — a declaration, handed over by a call from its own start, and, when
no catalogue type fitted, a value type registered beforehand — and had to say them in Rust and in two phases of its
start. The decision is extended, not reversed: a setting is still its own registered GTS type and its key is still
that type's id. What is added is a second way for that type to come to exist.

1. A **second abstract base**, `gts.cf.core.settings.setting_type.v2~`, is published by the Settings gear beside the
   first. It is the **record of one value**: `type` (the setting's own id), `tenant_id`, the optional
   `subject_type`/`subject_id` pair, and `value`. The record is closed and `value` is an object. The subject pair is
   stated in the schema itself (`dependencies`: either field requires the other), the rule the `setting_values` table
   enforces with a `CHECK`: a subject is named by both of its columns or by neither. In a stored value `tenant_id` is
   a real tenant id at every scope, platform scope being the root tenant's id; only the shape check, which is handed
   a value and no tenant, completes the record with the nil UUID. The base carries an
   `x-gts-traits-schema` with the declaration's own properties: `scope_class`, `data_classification`, `mode`,
   `requires_step_up`, `anonymous_exposable`, `domain_affinity`, `licence_feature`. It is a new major rather than a
   revision of `v1`, because the Registry compares a revision with the one before it: a base published without a
   vocabulary allowed any trait, and a vocabulary narrows that.
2. The **owning gear authors the setting's type** as a JSON document derived from that base and publishes it with its
   GTS manifest: `value` narrowed to the fields of the setting, each field carrying its default as `default`; `title`
   and `description` as the label and the description; and the rest in `x-gts-traits`. The Registry checks the traits
   against the vocabulary at admission, fills the defaults in, and refuses a type whose `value` is not an object.
3. The **Settings gear reads the declaration off that type**. It lists the types under the second base at its own
   init — every gear's manifest is admitted before any `init` — and on a timer, and reconciles each as a contributed
   declaration. No call is made by the owning gear, and nothing is composed or registered by this one.
4. The **key says which way a setting is declared**: under `setting_type.v2~` by its published type, under
   `setting_type.v1~` by a call. The same derived half under the two bases is two settings.
5. For such a setting the declaration's `value_type_id` is **its own key**: the type of its value is the `value` of
   its own type, and no separate value type is named. A value is checked inside the record the type describes,
   against the type's resolved schema.
6. **A value is always an object.** A setting of one flag or one text is an object of one field. An object can gain
   an optional field in a later revision of the same type; a bare scalar could not change at all.

The Schema Default of such a setting lives in the type, as the `default` of each field of `value`; the declaration's
default is those put together, and a `default` on `value` itself replaces them. The first base's rule — the default
lives on the declaration alone, never in the type — stays the rule for a type this gear composes: there the
declaration is the authored statement and the type is derived from it. Here the type is the authored statement and
the declaration is derived from it, so in both cases the default has one home.

A secret setting says so in `data_classification`. The vocabulary has no `secret` trait and none of the traits a
catalogue value type carries for the text of a value (`multiline`, `regex`, `cron_dialect`, `dynamic_enum_source`,
`entity_reference`): those describe a value that is one text, and a value here is an object whose fields state their
own rules in their schemas.

The decision rests on four rules of the Registry, each pinned by `tests/gts_admission_test.rs` against the Registry
itself:

* a type whose `value` is not an object is refused under the second base;
* a trait outside the vocabulary is refused, because the vocabulary is closed;
* a revision of the base that adds an optional trait is admitted, and one that adds a required trait is refused;
* a revision of a setting's type that adds an optional field is admitted, and one that adds a required field is
  refused.

Consequences:

* Good, because a gear states a setting once, in one JSON document, and needs neither a call nor an ordering claim on
  this gear to declare it.
* Good, because the value's shape has one authority, the Registry, and the Registry — not this gear — checks the
  declaration's properties.
* Good, because both the vocabulary and a setting's value grow under the identifier they have: an optional trait, an
  optional field and a wider enumeration are revisions, not new majors.
* Bad, because a revision of the base is one-way across builds. The Registry orders no publishers, so an older build
  of this gear publishes the earlier base, is refused for narrowing the vocabulary, and does not start: a trait is
  added in a release that is not rolled back past.
* Bad, because a change that narrows the vocabulary or the record (a new required trait, a removed one) is a third
  base.
* Bad, because a grant on `setting_type.v1~` does not reach a setting under `setting_type.v2~`: a policy that means
  every setting names both bases.
* Bad, because a setting does not move from one way of declaring it to the other under the same key; its values are
  not carried between the two bases.
* Bad, because a type that constrains `tenant_id`, `subject_type` or `subject_id` is not declared: which tenant and
  which subject a value is for is decided where it is written, and a setting bound to one kind of subject cannot be
  declared this way yet.
* Bad, because the Schema Default of a published major does not change in place: a field added to it states no
  default, and a field with a default is a new major of the setting.

## Amendment 2026-12-07: the key is the name, the registry's UUID the identity

The decision stands: a setting is addressed by a GTS type identifier. What this amendment separates is the
identifier from the identity. A GTS identifier is how a type is presented; the registry assigns each type a UUID,
and it is the registry that may later rename a type or accept an alias for it.

* The declaration stores the registry's UUID of the setting's type and treats it as the identity of that type in
  storage. The key is stored beside it as the canonical name: what a reader, a REST path and a policy use, and
  the local index a read finds its row through.
* The audit store indexes on the UUID. A record keeps the key as text, as it read when the record was written,
  because a record outlives a purged declaration and may outlive the registration of its type.
* The schema of a type is read from the registry by the UUID, and the declaration records the registry's
  `resource_version` of the revision it was reconciled against.

Consequences:

* Good, because a renamed or aliased type costs one column of one table: values, restrictions and audit records
  do not hold the name as a reference.
* Good, because the registry stays the one authority for a schema, addressed by an identity it controls.
* Neutral, because the registry derives the UUID from the identifier today: on the day the column is added it
  changes no behaviour, and the schema does not depend on the derivation.
* Bad, because a declaration row carries the same type twice, as a name and as an identity, and the reconcile
  has to keep the name current.

The design is in DESIGN §4.7 *Type identity is the registry's UUID* and §4.2 *Type Validator*; it is ahead of the
code and is listed as such in DESIGN §2.3.

## Amendment 2026-12-07: every setting becomes a record type

The amendment of 2026-12-02 introduced a second base, `setting_type.v2~`, for a setting a gear declares by
publishing its type: a record whose `value` is an object and whose declaration sits in the type's traits. It left
the settings an administrator creates, and the ones a gear declares by a call, under `setting_type.v1~` with a
separate value type named by `value_type_id`.

The target is one model. Every setting's type derives from `setting_type.v2~`; a value is always an object; the
shape of a value is the `value` of the setting's own type, and `value_type_id` is gone. The catalogue stays as the
types of fields, referred to by `$ref`. An administrator sends the fields of a setting and the gear composes and
registers the record type; the declaring call `register_declarations` is retired in favour of publishing.

* Good, because a setting has one description, in the registry, and the gear holds no second statement of its
  shape.
* Good, because one base remains: a policy that means every setting names one type, and a setting has one way to
  grow, by adding a field.
* Bad, because it breaks the REST contract and the SDK: the create body, the shape of every value, and the
  declaring call change together, and the administrative front end moves with them.

Until that change ships, administrative settings stay under `setting_type.v1~` and the current contract holds.
The design and the transition are in DESIGN §4.1 *Target model: every setting is a record type*.

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)

This decision directly addresses the following requirements or design elements:

* `cpt-cf-settings-service-constraint-key-is-gts-type-id` — this ADR is the rationale for that design constraint
* `cpt-cf-settings-service-constraint-gts-value-validation` — identity and value shape are separate objects; the shape comes from a registered value type — the catalogue or a module's own (Amendment 2026-09-25)
* `cpt-cf-settings-service-fr-per-setting-access` — a setting is a GTS type so that a policy can name it as its resource
* `cpt-cf-settings-service-fr-settings-category-model` — the category slug is the third token of every key declared under it, and per-category leaf uniqueness is enforced in the Settings DB
* `cpt-cf-settings-service-fr-typed-value-validation` — the value type validated against is `value_type_id`, no longer derived from the key
* `cpt-cf-settings-service-fr-module-contributed-declarations` — module and admin settings share one key shape and one registration path
* `cpt-cf-settings-service-nfr-versatility-gts-scope-class` — new settings register their own type; the curated value-type catalog needs no core change
* `cpt-cf-settings-service-principle-consume-gts` — the gear registers setting types but composes no value shapes, and nothing on the read path asks the Registry
* `cpt-cf-settings-service-design-settings-service` — identity model for the declaration entity
