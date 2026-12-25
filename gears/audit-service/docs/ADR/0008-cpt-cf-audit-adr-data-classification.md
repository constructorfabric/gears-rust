---
description: "Records where the Audit gear learns which event fields contain personal data: a class next to the field in the schema of the event type. A field without a class is public. Later, an operator can set a stricter class in the configuration of the Audit gear."
status: accepted
date: 2026-12-22
---

# Read the class of a field from the schema of the event type

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Classes in the Event Type](#classes-in-the-event-type)
  - [Corrections in the Configuration](#corrections-in-the-configuration)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [Class at each personal field, with corrections in the configuration](#class-at-each-personal-field-with-corrections-in-the-configuration)
  - [Required class at each payload field](#required-class-at-each-payload-field)
  - [Trait of the event type](#trait-of-the-event-type)
  - [Separate policy object in Types Registry](#separate-policy-object-in-types-registry)
  - [Separate section for personal data in the payload](#separate-section-for-personal-data-in-the-payload)
  - [Marks in each event](#marks-in-each-event)
  - [The gear removes personal data before it sends the event](#the-gear-removes-personal-data-before-it-sends-the-event)
  - [The Audit gear searches for personal data itself](#the-audit-gear-searches-for-personal-data-itself)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-audit-adr-data-classification`

## Context and Problem Statement

Not every auditor may see personal data, but the Audit gear does not know the meaning of a payload. Where does an event type say which fields are personal, and what can we do if its owner forgets to say it?

[ADR 0007](./0007-cpt-cf-audit-adr-personal-data.md) proposed a trait of the event type. This ADR compares more options and replaces that choice. The other rules of ADR 0007 stay: the stored event is complete, and fields are hidden when an event is read.

The keyword, its rules, and the library are a decision for the whole platform, see ADR 0007 of ToolKit. This ADR decides that the Audit gear uses it, and how a forgotten class can be corrected.

**Scope**: only how fields are declared as personal. Who may see them and how they are hidden is not decided here.

**Priority**: all of this is `p2`. In `p1`, the Audit gear hides no personal data, and every reader with the permission `read` sees all fields.

## Decision Drivers

* Personal data is hidden from a reader without the permission (`cpt-cf-audit-fr-personal-data`).
* The owner of an event type knows its data. The Audit gear does not, and must not block a gear because of a missing class.
* A vendor can forget a class. It must be possible to correct this without a new version of the gear.
* The stored event is evidence and must stay complete (`cpt-cf-audit-fr-immutable`).
* A correction must also work for events that are already stored.
* The declaration must be easy to write and to review.
* It must work with GTS and Event Broker as they are today, or with a small change.
* It must use the same words as Settings Service, which already has the classes `public`, `pii`, and `secret`.

## Considered Options

The confidence says how good the option is overall for the Audit gear. It is a judgment based on the decision drivers and the tests in [More Information](#more-information), not a measurement. The numbers are independent and do not add up to 100%.

| # | Option | Confidence | Main reason |
|---|--------|------------|-------------|
| 1 | Class at each personal field, with corrections in the configuration | **80%** | Simple for gears, and a forgotten class can be corrected |
| 2 | Required class at each payload field | **70%** | Safest, but the Audit gear would block other gears |
| 3 | Trait of the event type | **60%** | Native to GTS, but a wrong path stays visible |
| 4 | Separate policy object in Types Registry | **45%** | Independent of Event Broker, but two objects must stay in step |
| 5 | Separate section for personal data in the payload | **45%** | Very simple, but a mistake in old events is permanent |
| 6 | Marks in each event | **25%** | Exact for each value, but a mistake is permanent |
| 7 | The gear removes personal data before it sends the event | **15%** | Nobody can see the data, also not with the permission |
| 8 | The Audit gear searches for personal data itself | **10%** | Not reliable |

| Decision driver | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 |
|-----------------|---|---|---|---|---|---|---|---|
| Gears work without extra steps | Yes | No | Yes | Yes | No | No | No | Yes |
| A forgotten field is hidden | No, until it is corrected | Yes | No | Possible | No | No | No | No |
| An operator can correct a mistake | Yes | No | No | Yes | No | No | No | No |
| The stored event is complete | Yes | Yes | Yes | Yes | Yes | Yes | No | Yes |
| A correction works for old events | Yes | Yes | Yes | Yes | No | No | No | Yes |
| The declaration is next to the field | Yes | Yes | No | No | Yes | No | No | Not needed |
| Event Broker does not change | Yes | Yes | No | Yes | Yes | Yes | Yes | Yes |

"Possible" for option 4: Query Service can hide every field that the policy does not name.

## Decision Outcome

Chosen option: "Class at each personal field, with corrections in the configuration". The owner of an event type marks its personal fields. The Audit gear does not check if a class is missing. If a vendor forgets one, the operator can correct it.

### Classes in the Event Type

* The owner of the event type marks personal fields with the keyword `x-cf-data-classification`. The rules are in ADR 0007 of ToolKit.
* **A field without a class is public.** The Audit gear does not report it, and the gear that sends the event starts normally. The owner of the event type is responsible for its classes.
* A class with a mistake, for example `"PII"`, counts as `secret`. The field is hidden.
* A misspelled keyword counts as `secret` too, if it looks like `x-cf-data-classification` or starts with `x-cf-`. Other unknown keywords can belong to other vendors, so they are ignored.
* A class must not be directly next to a `$ref`, because it gets lost in the resolved schema. The `$ref` must be inside `allOf`. Query Service also checks every schema of the event type as its author wrote it. A field with a class next to a `$ref` counts as `secret`.
* The owner can also mark `subject` and `subject_label`. If the subject can be a person, the owner marks `subject` as `pii`. It is then hidden in the answer and in a search, together with `subject_home_tenant_id` and the attributes of enrichments.
* Query Service hides `pii` from a reader without the permission. It hides `secret` from every reader. A secret must still never be in an audit event, because the stored event contains it.

### Corrections in the Configuration

An operator can set the class of a field in the configuration of the Audit gear:

```yaml
gears:
  audit-service:
    config:
      data_classification:
        - event_type: "gts.cf.core.events.event.v1~cf.core.audit.event.v1~cf.core.mail.message_sent.v1~"
          field: "/payload/sender"
          class: pii
```

* `field` is the path of the field inside `data` of the event. The only exception is `/subject`, which is a header field and not a part of `data`.
* The entry also applies to types that are derived from this event type.
* **It can only make a class stricter.** The strictest class wins, as in the schema. An entry with `public` for a field that the vendor marked as `pii` has no effect, and the Audit gear reports it when it starts. A mistake in the configuration can therefore never show data that the vendor wanted to hide.
* It is used when an event is read or searched, so it also hides the field in old events.
* If the event type does not have this field, the Audit gear writes a warning and starts normally. The event type can be registered later.
* The correction is a temporary solution. The vendor should still add the class to the event type, because other gears do not know the configuration of the Audit gear.

### Consequences

* Good, because a gear only marks its personal fields and does nothing else.
* Good, because the operator does not have to wait for the vendor to correct a class.
* Bad, because **a forgotten class shows the data until somebody notices it**. Then the operator can correct it in the configuration.
* `subject` and `subject_label` have no class in the base audit event, so they are visible. A gear with events about people must mark `subject` as `pii` in its own event type. A gear that puts names of people into `subject_label` must mark it too.
* If the event type is not available, the whole payload, `subject`, and `subject_label` are hidden, because the classes are not known.
* The personal data in the common fields, for example the actor ID and the IP address, is fixed in the code of the Audit gear. No event type and no configuration can make it visible.
* A gear uses two fields if only some values are personal. Settings Service chooses the field from the class of the setting when it sends the event. If the class of a setting changes later, old events stay as they are.
* A new version of an event type can remove a class or make it weaker. This also shows the field in old events, so the Audit gear raises an alert.
* Query Service needs the resolved schema of every event type and should cache it. It is larger than the traits.
* Event types from `p1` have no classes, so their fields are public until their owners add classes. No data must be migrated.

### Confirmation

* A test reads an event with a `pii` field, with and without the permission.
* A test searches for a hidden value and gets no result.
* A test corrects a missing class in a later revision of the event type and checks an old event.
* A test reads a field with a misspelled class, and one with a misspelled keyword. Both fields are hidden.
* A test reads a field with a class next to a `$ref`. The field is hidden.
* A test reads an event of a service about a person. Without the permission, `subject`, `subject_home_tenant_id`, and the attributes of enrichments are hidden, and a search for `subject` finds nothing.
* A test removes a class in a new version of an event type. An alert is raised.
* A test hides a field without a class through the configuration, also in an old event and in a search. Another test sets `public` for a `pii` field, and the field stays hidden.

## Pros and Cons of the Options

All examples use the same payload of a changed setting: `setting_key` is not personal, `admin_email` is personal. The schemas are shortened.

### Class at each personal field, with corrections in the configuration

**Confidence: 80%**

```json
"payload": {
  "type": "object",
  "properties": {
    "setting_key": { "type": "string" },
    "admin_email": { "type": "string", "x-cf-data-classification": "pii" }
  }
}
```

In Rust:

```rust
pub setting_key: String,
#[schemars(transform = classify::pii)]
pub admin_email: String,
```

If a developer adds `phone` without a class, every auditor of the tenant can read it. An operator can then add `/payload/phone` with the class `pii` to the configuration.

* Good, because the class is next to the field, and only personal fields need one.
* Good, because existing event types and gears work without a change.
* Good, because a correction also works for old events, and the operator can make it without the vendor.
* Good, because Event Broker and GTS do not change.
* Good, because the words are the same as in Settings Service.
* Bad, because "not personal" and "forgotten" look the same, and nobody reports it.
* Bad, because a correction in one installation does not help the others.
* Bad, because a wrong path inside a value without a schema can only be found with example values.

### Required class at each payload field

**Confidence: 70%**

The schema looks the same, but `setting_key` also needs a class, `public`. If a developer adds `phone` without a class, the gear does not start, and Query Service hides the field.

* Good, because a forgotten class hides the field.
* Bad, because every payload field needs a class, also a harmless one.
* Bad, because a missing class in an audit event can stop a gear, although the gear itself works.
* Bad, because the Audit gear would take over a task of the owner of the event type.

### Trait of the event type

**Confidence: 60%**

This is the option of ADR 0007. The base audit event locks the common fields, and the event type of a gear adds its own:

```json
"x-gts-traits": {
  "personal_data": { "/data/payload/admin_email": true }
}
```

If a developer writes `/data/payload/admin_emial`, Types Registry accepts it.

* Good, because it is the normal GTS way to describe a type, and GTS checks the format.
* Good, because the base type can lock the common fields.
* Good, because it covers `subject` and `subject_label` in the same way as the payload.
* Good, because a correction also works for old events, and traits are small to read.
* Neutral, because Event Broker must add an optional trait to its closed list. The change is small and compatible, but Event Broker does not use the trait itself.
* Bad, because a forgotten field stays visible. The trait could name every field with its class, but it would then be a second copy of the payload schema.
* Bad, because a path is a text far away from the field. The SDK must check that the field exists.

### Separate policy object in Types Registry

**Confidence: 45%**

The Audit gear owns a type for policies. Each event type gets one object of this type:

```json
{
  "id": "gts.cf.core.audit.field_policy.v1~cf.core.settings.setting_changed.v1",
  "event_type": "gts.cf.core.events.event.v1~cf.core.audit.event.v1~cf.core.settings.setting_changed.v1~",
  "fields": {
    "/data/payload/setting_key": "public",
    "/data/payload/admin_email": "pii"
  }
}
```

* Good, because the Audit gear owns the format, and Event Broker does not change.
* Good, because GTS checks the classes and that the event type exists.
* Good, because the policy can change without a new revision of the event type, and it also covers `subject_label`.
* Good, because Query Service can hide every field that the policy does not name.
* Bad, because two objects must stay in step. The policy can be missing or old.
* Bad, because a path is a text and can be wrong. GTS does not find this.
* Bad, because it is not clear who may change a policy that belongs to the type of another gear.

### Separate section for personal data in the payload

**Confidence: 45%**

Everything in `personal` is always hidden:

```json
"payload": {
  "setting_key": "alerts.contact",
  "personal": { "admin_email": "maria@example.com" }
}
```

* Good, because it needs no keyword and no trait, and everybody understands it.
* Good, because a closed schema rejects a misspelled field or a field in the wrong place.
* Bad, because if the schema itself puts a field into the wrong place, old events can never be corrected.
* Bad, because the privacy rule decides the structure of the payload. An old and a new value can be in different places.
* Bad, because it does not work for `subject_label`.

### Marks in each event

**Confidence: 25%**

```json
"data": {
  "personal_fields": ["/payload/new_value"],
  "payload": { "setting_key": "alerts.contact", "new_value": "maria@example.com" }
}
```

* Good, because each value can have its own mark. A changed setting does not need two fields.
* Bad, because a wrong or missing mark in a stored event can never be corrected.
* Bad, because every gear must set the marks correctly each time.
* Bad, because every event becomes larger.

### The gear removes personal data before it sends the event

**Confidence: 15%**

```json
"payload": { "setting_key": "alerts.contact", "admin_email": "***" }
```

* Good, because the Audit gear does not store the data, so there is less to protect.
* Bad, because the evidence is not complete. Nobody can see the value, also not an auditor with the permission.
* Bad, because the gear must still know which fields are personal, so the question stays open.

It is still the right way for passwords, tokens, and keys, which must never be in an event.

### The Audit gear searches for personal data itself

**Confidence: 10%**

```text
"maria@example.com"    looks like an email address   hidden
"Maria Keller"         looks like normal text        visible, wrong
"build@2.example.com"  looks like an email address   hidden, wrong
```

* Good, because gears do nothing, and it also works for old events.
* Bad, because it makes mistakes in both directions, and nobody can predict them.
* Bad, because it costs time for every event that is read or searched.

It can help as a warning in tests, but not as the rule.

## More Information

**What was tested.** The tests used GTS 0.17.3 and the current base event type of Event Broker. They did not use a running Types Registry. To run without a registered topic, the tests left out the reference check of the trait `topic`.

| Case | Result |
|------|--------|
| The base audit event declares the trait `personal_data`, and Event Broker does not change | Rejected, because the list of traits is closed |
| Event Broker adds the trait as optional | Works. The change is compatible |
| An event type unlocks or deletes a common field in the trait | Rejected |
| A path in the trait leads to a field that does not exist | Accepted |
| A keyword at a field, also over several levels of types | Works. The keyword is in the resolved schema |
| The keyword is misspelled | GTS accepts the schema. `toolkit-data-classification` hides the field, see [Classes in the Event Type](#classes-in-the-event-type) |
| The keyword is directly next to a `$ref` | Lost in the resolved schema. It stays if the `$ref` is inside `allOf` |
| The keyword is removed, or `pii` becomes `public` | Compatible for GTS, so the Audit gear must report it |
| The keyword starts with `x-gts-` | Rejected, because GTS reserves this prefix |
| A policy object has an unknown class or names an unknown event type | Rejected |
| A closed payload gets a personal field outside of `personal` | Rejected |

**How Settings Service does it.** It uses a required trait, `data_classification`, for the whole value of a setting. This works there because one setting has one class, and Settings Service owns its base type. An audit payload has fields of both kinds. The rule is therefore: a trait if the whole value has one class, a keyword if the fields are different.

**Other effects.** The decision changes no public API and no permission. It does not protect the raw topic or the database: enrichers and operators with access to them see everything. It does not decide how long personal data is stored.

**When to review this decision**

* GTS gets its own keyword for data classes. The meaning can then move to it.
* Forgotten classes often show personal data. A required class could then be better.
* Many gears must classify `subject_label`. A small trait for the fields outside of the payload could then be better.
* Many gears need two fields for the same value.

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)
- **Platform ADR**: `cpt-toolkit-adr-data-classification`

This decision directly addresses the following requirements or design elements:

* `cpt-cf-audit-fr-personal-data` — the event type says which fields are personal, and the operator can correct it
* `cpt-cf-audit-fr-typed-payload` — the class is a part of the declared type
* `cpt-cf-audit-fr-immutable` — the stored event does not change
* `cpt-cf-audit-adr-personal-data` — this ADR replaces its trait
