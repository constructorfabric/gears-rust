---
description: "One way to say which fields of a type are personal or secret: a keyword next to the field, with one small library, `toolkit-data-classification`, that writes, reads, and applies it. It works for normal Rust structs and for GTS types. A field without a class is public."
status: proposed
date: 2026-12-24
---

# Classify data next to the field, with one library `toolkit-data-classification`

> **Implementation:** `libs/toolkit-data-classification`. No gear uses it yet, only the example `users-info`.

**ID**: `cpt-toolkit-adr-data-classification`

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [The Keyword](#the-keyword)
  - [The Rules](#the-rules)
  - [Derived Types](#derived-types)
  - [The Library](#the-library)
  - [Logs and Error Responses](#logs-and-error-responses)
  - [Placement](#placement)
  - [What Each Gear Decides](#what-each-gear-decides)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A keyword next to the field](#a-keyword-next-to-the-field)
  - [A trait of the type with a list of field paths](#a-trait-of-the-type-with-a-list-of-field-paths)
  - [One class for the whole type](#one-class-for-the-whole-type)
  - [Each gear defines its own way](#each-gear-defines-its-own-way)
  - [A field without a class is public](#a-field-without-a-class-is-public)
  - [A field without a class is hidden](#a-field-without-a-class-is-hidden)
  - [A new crate, `toolkit-data-classification`](#a-new-crate-toolkit-data-classification)
  - [A module in `toolkit-gts`](#a-module-in-toolkit-gts)
  - [`toolkit-security` or `toolkit-utils`](#toolkit-security-or-toolkit-utils)
  - [The SDK of Types Registry or of the Audit gear](#the-sdk-of-types-registry-or-of-the-audit-gear)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

## Context and Problem Statement

Several gears store or show data of other gears and must hide personal data from some readers. They
do not know the meaning of the data. Only the gear that defines a type does. Today every gear
solves this alone:

| Gear | What it has |
|------|-------------|
| Settings Service | A required trait `data_classification` (`public`, `pii`, `secret`) for the whole value of a setting, stored with the value, and its own masking |
| Audit (design) | Payloads of many gears with personal and other fields side by side |
| Event Broker | Nothing. A payload can contain anything |
| Serverless Runtime | "Sensitive field annotations" is an open requirement (BR-017) for inputs and outputs in the execution history |
| Chat Engine | A table of personal data in its DESIGN, and a function that clears a token before a session is returned |
| File Storage | Leaves the classification to its consumers |

Logs have a similar problem. `#[derive(Debug)]` prints every field of a struct. Types such as
`SecretString` protect secrets, but nothing helps with personal data.

How does a type say which of its fields are personal or secret, so that every gear understands it in
the same way? What happens if a field says nothing? And where does the shared code live?

**Scope**: types that have a JSON Schema. These are GTS types and every Rust struct with
`#[derive(JsonSchema)]`. Database columns are not covered. Who may see a class, how long data is
stored, and when it is deleted are not decided here.

## Decision Drivers

* Existing types must work without a change. Nobody should have to classify every field.
* A mistake in a class must hide data, not show it.
* GTS, Types Registry and Event Broker do not change.
* The class is next to the field, where the developer defines it and a reviewer sees it.
* A correction also works for data that is already stored.
* A misprint is found early, in Rust and in handwritten JSON.
* It works with type chains, and with values whose structure is not in a schema.
* It works for normal Rust structs too, not only for GTS types.
* A gear that only declares types must not get heavy dependencies.

## Considered Options

How the class is declared:

* A keyword next to the field.
* A trait of the type with a list of field paths.
* One class for the whole type.
* Each gear defines its own way.

What a field without a class means:

* It is public.
* It is hidden.

Where the library lives:

* A new crate, `toolkit-data-classification`.
* A module in `toolkit-gts`.
* `toolkit-security` or `toolkit-utils`.
* The SDK of Types Registry or of the Audit gear.

## Decision Outcome

* **A keyword next to the field**, because the developer defines the class where the field is defined.
* **A field without a class is public**, because this is how the platform works today. The gear that
  owns a type is responsible for its classes.
* **A new crate, `toolkit-data-classification`**, because the library only needs JSON Schema. It has
  nothing to do with GTS, and normal structs can use it too.

### The Keyword

`x-cf-data-classification` stands in the JSON Schema of a field. Extensions of JSON Schema and OpenAPI
start with `x-`, and `x-cf-` marks the extensions of this platform. A tool that does not know the keyword
ignores it.

| Value | Meaning |
|-------|---------|
| No keyword, or `"public"` | Every reader of the object may see it |
| `"pii"` | Personal data |
| `"secret"` | A credential |
| `{"class": "opaque", "pii": ["/user/email"]}` | The structure is not in the schema. The named parts are personal, the rest is public |

These are the classes of Settings Service.

```json
"payload": {
  "type": "object",
  "properties": {
    "template": { "type": "string" },
    "sender": { "type": "string", "x-cf-data-classification": "pii" },
    "provider_response": {
      "x-cf-data-classification": { "class": "opaque", "pii": ["/user/email", "/client_ip"] }
    }
  }
}
```

In Rust nobody writes the keyword. Either the type of the field brings it, or a function adds it:

```rust
pub template: String,
pub sender: Exposed<PiiString>,
#[schemars(transform = classify::opaque(PERSONAL_PARTS))] // &["/user/email", "/client_ip"]
pub provider_response: Value,
```

### The Rules

In the examples, "hidden" means hidden from a reader who may only see `public` data.

**1. If a field has several classes, the strictest one wins.** The order is `public`, then `pii`, then
`secret`. A field can get several classes when a base type and a derived type both describe it, or
when the object around it has a class too.

A field cannot make the class of its own type weaker either.

> An object `owner` is `pii`. Its field `role` is `public`. The whole `owner` is hidden, with `role`.

**Why `pii` and `secret` are two classes.** They have different readers. A secret is used by one piece
of code, and no person reads it. Personal data is read by people: the person, support staff, an auditor.
With one class, a reader who may see an email address could also see every API key, or nobody could
see the email address. The gears also treat the two differently: Settings Service records a personal
value in its audit and hides it when it is read, and it never records a secret. So an email address
that is typed or marked as a secret is hidden from every reader who must see it. The
[comparison notes](../../../libs/toolkit-data-classification/docs/secret-string-vs-secrecy.md), section 8, show the output for each reader.

**2. A class on an object or a list also counts for the fields inside.** They need no class of their
own.

> `address` is `pii`. Its fields `city` and `street` have no class. Both are hidden.

**3. A field without a class is public.** The library does not warn about it. A gear can write a test
that lists all fields without a class, see the [guide](../../toolkit_unified_system/18_data_classification.md#did-i-forget-a-field).

> A developer adds the field `phone` and forgets the class. Everybody can see `phone`.

**4. A class with a mistake counts as `secret`.** Somebody wanted to protect this field, but the library
cannot understand how. It hides the field, and `inspect` reports the mistake.

> Somebody writes `"PII"` instead of `"pii"`, or `x-cf-data-clasification`. The field is hidden.

This is also true for every unknown keyword that starts with `x-cf-`, for example `x-cf-pii`, because this
prefix belongs to the platform. Other unknown keywords can belong to other vendors, so they are ignored.

A `$ref` that cannot be followed counts as `secret` too, and so does another value in the place of a schema,
such as `"email": "pii"`: the class can be in the part that the library cannot read.

**5. For a value without a schema, list the paths of the personal parts.** This is the class `opaque`. The
rest of the value is visible. The paths start inside the value.

For the path `/user/email`:

| Value | What the reader sees | Why |
|-------|----------------------|-----|
| `{"status": 250, "user": {"email": "a@example.com"}}` | `{"status": 250, "user": {"email": null}}` | The path leads to the email address |
| `{"user": [{"email": "a@example.com"}]}` | `{"user": [{"email": null}]}` | In a list, every element is checked. The path `/user/0/email` checks only the first one |
| `{"status": 250}` | `{"status": 250}` | There is no user, so there is nothing to hide |
| `{"user": "a@example.com"}` | `{"user": null}` | `user` is a text, not an object. The email address can be anywhere in it, so all of it is hidden |

If a derived type later describes the fields of such a value, the paths are still used.

**6. A value of another type than the schema says is hidden if a part of it has a class.** The library
cannot know where the personal part is. This can happen with data that was stored under an older schema.
If the schema also allows this type, the value is visible. `null` stays `null`.

> `user` is an object, and its field `email` is `pii`. The stored value is the text
> `"maria@example.com"`. The text is hidden.

### Derived Types

This section is only about GTS types. A base type has the fields that many types share. A derived type
adds its own. For example, the base audit event has the field `subject_label`, and the event "message
sent" is derived from it.

A derived type can describe a field of its base type again and give it another class. GTS allows this
and does not warn. Because the strictest class wins, the result is always the same:

**A derived type can hide a field of its base type, but it can never make a hidden field visible.**

| Class in the base type | Class in the derived type | Result |
|------------------------|---------------------------|--------|
| None or `public` | `pii` | Hidden, but only in this derived type |
| `pii` | None or `public` | Hidden. The class of the base type is used |
| None or `public` | None or `public` | Visible |

It makes no difference if the derived type writes the class at the field, at the object around it, or
at the whole type.

**Why may a derived type hide a field?** The base type cannot know how every derived type uses a field.
Usually `subject_label` is harmless, for example the name of a server. But one event type can put the
name of a person into it. This type marks the field as `pii`. All other event types still show it.

**How does this look in code?** In Rust, a field of the base type can only be described again with
`overrides(...)`:

```rust
overrides(AuditEventV1 = {
    subject_label: Option<PiiString>,
})
```

This changes only the JSON Schema. The field of the Rust struct keeps the type of the base type.

A field of the derived struct with the same name is not a problem. It is stored inside `payload`, so it
is a different field.

### The Library

| Part | Purpose |
|------|---------|
| `SecretString`, `PiiString`, `Secret<T>`, `Pii<T>`, `Exposed` | Values that hide themselves and bring their class, see [ADR 0009](0009-toolkit-secret-and-pii-strings.md) |
| `classify::{public, pii, opaque}` | Adds the class to a field whose type cannot hide itself: a value with free content, or a public field whose type cannot change yet. It hides nothing by itself. There is no function for a secret, because a type is safer |
| `SchemaClassification::of::<T>()` | Reads the classes of a Rust type |
| `SchemaClassification::new(schema)` | Reads the classes of a JSON Schema. For a GTS type, this is the resolved schema |
| `redact` | Hides everything that is stricter than the reader may see, and returns the paths of the hidden fields |
| `Redacted::new(&value)` | Prints or serializes a struct for a log, an error, or an answer of an API. Only public fields are shown, unless the caller says `visible_to(class)` |
| `inspect` | Lists mistakes, the fields without a class, and the strictest class |
| `lint_schema` | Finds mistakes in a schema that is written by hand |

The library does not check permissions and does not call another gear. The caller says which class the
reader may see, and what stands in place of a hidden value: `null` in Audit, a mask in Settings
Service.

`lint_schema` reports keywords that look like the right one, and every unknown keyword that starts with
`x-cf-`, because this prefix belongs to the platform. It does not report other unknown keywords, because
other vendors can have their own. It also reports a pattern of `patternProperties` that Rust cannot use as a
JSON Schema means it, because the class of such a pattern counts for every property of the object.

### Logs and Error Responses

**A class does not protect a log by itself.** `#[derive(Debug)]` and normal serialization do not know
the classes and print everything. Therefore:

* **For a secret or personal data, use a type that hides itself**: `SecretString`, `PiiString`, `Secret<T>`, or
  `Pii<T>`. This is the first protection, because nobody can forget to use it. It works in logs and in
  errors. Such a field cannot be serialized by accident: the struct does not compile until the field is an
  `Exposed<..>` or is skipped.
* **To log or return a struct with marked fields, use `Redacted::new(&value)`.** It also hides what
  the type keeps out of the schema, because nobody could classify it.
* **An error response must not repeat a value that was rejected.** The text of a JSON Schema validation
  error can contain this value. Return the path and the rule instead, as the SDK of Event Broker does.

### Placement

The library is a new crate. It needs `schemars`, `serde`, `serde_json`, `regex`, `strsim`, `secrecy`,
`zeroize`, `percent-encoding`, and optionally `utoipa`, which the workspace already has. It needs no other
crate of the platform and does not depend on GTS, so a gear, an SDK, and another library can use it.

### What Each Gear Decides

The library gives all gears the same classes and rules. It does not hide anything by itself.

**The gear that owns a type** decides which class each field has. It is responsible for this. No other
gear checks if a class was forgotten.

**The gear that shows the data** decides who may see `pii`, and where data is hidden: in the API, in the
search, or in an export.

This is the plan for each gear. None of it is built yet:

| Gear | What it does |
|------|--------------|
| Audit | Query Service hides personal data when somebody reads an event (`redact`). Later (`p2`), an operator can set a stricter class for a field in the configuration, if the owner of the event type forgot it |
| Event Broker | Nothing. It only transports events |
| A gear that shows events to people | It hides personal data before it shows an event (`redact`) |
| Settings Service | It compares the class of a setting with the classes of its fields when a setting is registered (`inspect`) |
| Serverless Runtime, Chat Engine, and others | They hide personal data before they return it (`redact`), when they need it |

**Why does Settings Service keep its own way?** Every setting has one class for its whole value, in the
trait `data_classification`. Search, masking, and the storage of secrets depend on it. New setting types
must state this class, so here a missing class is not public but an error. This does not change. The
class of the setting must be at least as strict as its strictest field:

> A setting has a field `email` with the class `pii`. The setting itself is `public`. This is a mistake,
> and the setting is rejected.

**Trait or keyword?** Use a trait if the whole value has one class. Use the keyword if the fields have
different classes.

No gear must change anything now. Types without classes work as before.

### Consequences

* Good, because a gear learns one way to classify data, and it works in every gear.
* Good, because only personal and secret fields need a class. Existing types work as before.
* Good, because a misspelled class hides the field and does not show it.
* Good, because old data follows a corrected schema: the class is read when the data is read. Types Registry
  resolves the derived types again when the base type gets a new revision.
* Bad, because **a forgotten class shows the data, and nobody warns about it**. The owner of the type
  needs a review or a test that lists the fields without a class.
* Bad, because Types Registry does not know the keyword. It accepts a new revision of a type without the
  class, and the field is then visible. A review must find this.
* Bad, because a mark alone does not hide anything. A gear that does not call the library shows
  the value. Only the types of [ADR 0009](0009-toolkit-secret-and-pii-strings.md) protect it everywhere.
* Bad, because `overrides(...)` changes only the schema. The Rust field keeps the type of the base type,
  so a log can still show it.
* Bad, because a wrong path in an opaque value cannot be found from the schema. It needs a test with
  example values.
* Bad, because a value that is not in the schema is shown, and `inspect` cannot list it. An example is a
  Rust field with `#[schemars(skip)]`. `Redacted` hides such a field, unless the schema allows any property.
  `Json(dto)` shows it. In a stored document, a property or a list element is hidden if the schema forbids
  it, for example with `"additionalProperties": false`.
* Bad, because some mistakes lose a class without a warning at runtime. The field is then public:
  * the class is directly next to a `$ref` in a GTS schema that is written by hand. `lint_schema` finds
    this. The Rust functions avoid it;
  * the class is at a Rust field with `#[serde(flatten)]`. Classify the fields of the inner struct instead;
  * a Rust struct flattens two maps. `schemars` keeps the value type of only one of them;
  * two Rust types in one module have the same schema name. `schemars` uses one schema for both;
  * `#[schemars(with = "...")]` or `#[schemars(extend(...))]` replaces the class of a field.
* If a flattened Rust type has a class itself, the whole outer struct gets this class. If several have one,
  the strictest wins. For this, the Rust functions write the class of an object also into its `allOf`.
* If a field allows several alternatives (`anyOf`), the classes of all of them count. A value can be
  hidden because of an alternative that it does not use.
* The names of fields are not hidden. A map with personal keys must have a class as a whole. A class in
  `propertyNames` or `contentSchema` therefore counts for the whole object or text. The paths that `redact`
  returns also contain the keys.
* Everything behind a `$dynamicRef` or `$recursiveRef` is hidden, because the library cannot follow them.
* A gear should keep a `SchemaClassification` for each GTS type and not build it for each value.
* Good, because the library reads each node of a schema once when it builds a `SchemaClassification`, and
  without recursion over its references. The memory that a `SchemaClassification` keeps grows with the size of
  the schema and not faster. A node keeps a number and no copy of its location. Embedded documents with their
  own `$id` share the names on the way to them, so each name of the schema is kept once at most. A pattern that
  needs too much memory is not used, and `lint_schema` reports it.
* Good, because what can get much larger than a schema or a document is counted against one budget of 64 MiB.
  These are three things. A path contains the names above its field, so many fields below one very long name
  need the length of this name for each of them. `inspect` keeps for each field a list of its schemas with
  their issues, so many fields with the same many schemas need this list for each of them. And a path is a text
  of its own in a list, so millions of hidden values need much more than their document.
  * `inspect` stops after 10,000 fields, or before its paths and these lists need more than the budget. It then
    reports `TooManyFields` and says that the strictest class is `secret`.
  * `lint_schema` builds a path only for an issue. It stops when these paths need more than the budget, and
    reports the same issue. It has no limit for the number of fields. If the hidden parts of a `default` have
    too many paths, the whole `default` counts as hidden, so the issue is still reported.
  * `redact` hides the whole document and returns an error if the paths that it returns need more than the
    budget, or if the schema does not declare the root. It builds the list of the schemas of one property at a
    time. A list for every property of an object needs the number of the properties multiplied by the number
    of the schema nodes.
* The budget counts what is built, and not the size of the process. A list has room for up to twice its
  entries, so the process can grow by about twice the budget before a function stops.
* The budget does not count what grows only with the size of the schema:
  * `redact` keeps what the schema says about a field for each level of the document. With a recursive schema
    this is a list of all its nodes for each level. `serde_json` reads at most 128 levels. In a test, a schema
    of 3.4 MB and a document with 120 levels needed 213 MiB.
  * At most 1,000 patterns are compiled, with at most 64 KiB each. A thread that uses a pattern keeps working
    memory for it. In a test, 1,000 patterns needed 40 MiB on one thread.
* Bad, because the time has no limit. `inspect`, `lint_schema` and `redact` ask every schema node of an object
  for every name in it. So thousands of names in an object with thousands of branches, for example in an
  `allOf`, need seconds. In a test, a schema of 570 KB with 20,000 names needed 9 seconds in `inspect` and 19
  seconds in `lint_schema`, and a document of 390 KB with a schema of 224 KB needed 18 seconds in `redact`. The
  schema of a Rust type or of a usual GTS type has a few nodes for each field. A gear must limit the size of a
  schema and of a document that come from a source that it does not trust.

### Confirmation

* `cargo test -p cf-gears-toolkit-data-classification`:
  * `tests/rules.rs`: every rule above, maps, lists, alternatives, recursive types, values with an
    unexpected structure, and misspelled or misplaced keywords;
  * `tests/rust_types.rs`: normal structs and enums, marked types, renamed and flattened fields, and logs;
  * `tests/gts_types.rs`: a chain of three GTS types that GTS resolves, and derived types that try to
    make a hidden field visible;
  * the examples of the README and of the guide. The guide's GTS example is `tests/guide_gts.rs`, and the two
    that need ToolKit are in `libs/toolkit-macros-tests/tests/data_classification.rs`. CI runs all of them.
* `cargo test -p cf-gears-types-registry --test it data_classification`: the real registry over REST, in the
  same process, and for a tenant. It stores and resolves a chain of three types and an instance. A class that
  is added to the base type later reaches the derived type.
* `cargo test -p cf-gears-event-broker --test data_classification_test`: an event from the producer to a
  consumer that hides personal data, with the real registry and the real services of the broker.
* Not tested: Settings Service, because the comparison with its trait does not exist yet.

## Pros and Cons of the Options

### A keyword next to the field

* Good, because the class is where the field is defined, and it moves with the field.
* Good, because every level of a type chain can add its own fields.
* Good, because GTS keeps the keyword of every level in the resolved schema.
* Good, because it also works without GTS.
* Bad, because GTS does not know its meaning, so the platform needs a library.

### A trait of the type with a list of field paths

* Good, because GTS merges traits over the levels and checks their format.
* Bad, because GTS accepts a path to a field that does not exist, and the field stays visible.
* Bad, because the list of traits is closed in some base types, for example in the base event. Event
  Broker would have to change.

### One class for the whole type

* Good, because it is simple. Settings Service works like this.
* Bad, because one personal field hides everything, so an auditor would see almost nothing.

### Each gear defines its own way

* Good, because no gear waits for another one.
* Bad, because the owner of a type must classify the same field again for each gear.
* Bad, because rules differ, and data that is hidden in one gear is visible in another.

### A field without a class is public

* Good, because nothing changes for existing types, and a developer writes less.
* Good, because the library is simpler.
* Bad, because a forgotten class shows the data.

### A field without a class is hidden

* Good, because a forgotten class does not show data.
* Bad, because every field of every type needs a class before a gear can use the library.
* Bad, because a harmless field without a class disappears from the answer, and its owner may not know why.

### A new crate, `toolkit-data-classification`

* Good, because it has one clear purpose, and normal structs can use it without GTS.
* Bad, because a crate that marks its types needs one more dependency.

### A module in `toolkit-gts`

* Good, because crates that declare GTS types already have this dependency.
* Bad, because the code does not use GTS, and a gear without GTS types would depend on GTS.

### `toolkit-security` or `toolkit-utils`

* Bad, because `toolkit-security` brings cryptography into every SDK, and `toolkit-utils` has nothing
  to do with schemas.

### The SDK of Types Registry or of the Audit gear

* Bad, because a gear that only declares a type would depend on another gear.

## More Information

* Follow-ups, each a separate change:
  * a CI check that runs `lint_schema` on all `*.schema.json` files;
  * the check of the trait in Settings Service;
  * the use in the Audit gear;
  * error responses that repeat a rejected value, for example in Resource Group and Graph Storage;
  * structs that hold a token as plain text and derive `Debug`, for example in the OIDC AuthN plugin.
* **When to review this decision**: GTS gets its own keyword for data classes, or personal data is often
  shown because a class was forgotten.
* Code: `libs/toolkit-data-classification`.
* Why the class `pii` cannot be replaced by `secret`, with the output for each reader:
  [secret-string-vs-secrecy.md](../../../libs/toolkit-data-classification/docs/secret-string-vs-secrecy.md), section 8.
* Guide for developers: [18_data_classification.md](../../toolkit_unified_system/18_data_classification.md).

## Traceability

- **Settings Service**: [DESIGN](../../../gears/settings-service/docs/DESIGN.md) — the trait `data_classification`
- **GTS guideline**: [GTS Traits](../../../guidelines/GTS.md#10-gts-traits)
