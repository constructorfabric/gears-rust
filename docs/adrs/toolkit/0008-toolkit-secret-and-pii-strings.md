---
description: "The crate `toolkit-data-classification` has types that hide themselves: `SecretString` and `PiiString` for texts, `Secret<T>` and `Pii<T>` for other values. They write `[REDACTED]` when they are printed, they cannot be serialized by accident, and they bring the data class into the JSON Schema. `Exposed` writes the value on purpose. New code uses them. `toolkit_utils::SecretString` stays for backward compatibility."
status: proposed
date: 2026-12-24
---

# Hide secrets and personal data by type, with `SecretString`, `PiiString`, `Secret<T>`, and `Pii<T>`

**ID**: `cpt-toolkit-adr-secret-and-pii-strings`

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Which SecretString to Use](#which-secretstring-to-use)
  - [Behavior](#behavior)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [Which type for secrets](#which-type-for-secrets)
  - [What Serialize does](#what-serialize-does)
  - [How a field exposes its value](#how-a-field-exposes-its-value)
  - [How a value that is not a text is protected](#how-a-value-that-is-not-a-text-is-protected)
- [More Information](#more-information)

<!-- /toc -->

## Context and Problem Statement

[ADR 0007](0007-toolkit-data-classification.md) marks personal and secret fields in the schema of a type. A mark protects a value only where the code uses the library. A type that hides itself protects it everywhere.

For secrets, the workspace has two such types with the same name: `toolkit_utils::SecretString` and `secrecy::SecretString`. No rule says which one to use ([#6908](https://github.com/constructorfabric/gears-rust/issues/6908)). Neither can be a field of a type with a JSON Schema, and neither can be serialized. For personal data, there is no type at all.

Which type do we use for secrets, and how do such types behave in logs, errors, and answers of an API?

## Decision Drivers

* A value must not get into a log, an error, or an answer because somebody forgot something.
* The class must get into the JSON Schema without a second step.
* It must be possible to write the value on purpose, and a reviewer must see this in the code.
* It must work in GTS types.
* No large migration now.

## Considered Options

Which type for secrets ([#6908](https://github.com/constructorfabric/gears-rust/issues/6908)):

* A. Keep only `toolkit_utils::SecretString`, and extend it.
* B. Keep only `secrecy`.
* C. Keep both, with a rule.
* D. A new type in `toolkit-data-classification`. The one in `toolkit-utils` stays for now and is replaced later.

What `Serialize` does:

* Write `[REDACTED]`.
* Do not implement it.
* Write the value.

How a field exposes its value:

* A wrapper type, `Exposed<T>`.
* A function for `#[serde(serialize_with = "...")]`.

How a value that is not a text is protected:

* Generic types, `Secret<T>` and `Pii<T>`.
* Only a mark, `classify::pii` and `classify::secret`.

Which type for a personal text:

* `SecretString`, also for personal data.
* A `String` with the mark `classify::pii`.
* A type of its own, `PiiString`.

## Decision Outcome

* **D. A new type in `toolkit-data-classification`.** Everything about data classes is in one crate, and existing code continues to work without a change. `toolkit_utils::SecretString` stays as it is for backward compatibility and will be replaced in the other gears soon.
* **`Serialize` is not implemented for the plain types**, as in `secrecy`. A struct with such a field does not compile with `#[derive(Serialize)]`, so the developer decides what happens with the value: `Exposed<T>` writes it, `#[serde(skip_serializing)]` leaves it out. The same rule holds for all four types.
* **A type of its own for a personal text, `PiiString`**, because the class `secret` hides the value from the readers who must see it, and a mark on a `String` does not protect a log or an error.
* **`Exposed<T>`**, because GTS does not use `serialize_with` in derived types. The class stays in the schema, so `Redacted` and a consumer with the schema hide the value from a reader.
* **`Secret<T>` and `Pii<T>`**, because a mark hides nothing by itself. `classify::secret` does not exist, and `classify::pii` is only for a field whose type cannot change.

### Which SecretString to Use

* **New code uses `toolkit_data_classification::SecretString`.**
* **A type with a JSON Schema must use it.** With the two others it does not compile.
* Existing code can keep `toolkit_utils::SecretString` until it is replaced.
* Existing code can keep `secrecy::SecretString`. `From` converts between it and the new type.
* **The new crate does not depend on `toolkit-utils`.** Both text types work in config fields with `#[expand_vars]`, also inside `Exposed`, because `toolkit-utils` implements its trait `ExpandVars` for them, as it does for `secrecy::SecretString` (feature `data-classification`, enabled by `toolkit`). So a config can be expanded, written as JSON to merge it, and read again.
* **The new `SecretString` has what `secrecy::SecretString` has**: no `Serialize`, no `Display`, no `==`, a `Default`, and the traits `ExposeSecret` and `ExposeSecretMut` of `secrecy`. Code that moves from `secrecy` changes the import and, where a value is written, the type of the field.

### Behavior

| | `SecretString`, `Secret<T>` | `PiiString`, `Pii<T>` | `Exposed<..>` of them |
|---|---|---|---|
| `Debug` | `[REDACTED]` | `[REDACTED]` | `[REDACTED]` |
| `Display` | No | No | No |
| `Serialize` | Does not compile | Does not compile | The value |
| `Deserialize` | The value. Errors do not quote it. `[REDACTED]` is an error | The same | The same |
| JSON Schema and OpenAPI | Class `secret` | Class `pii` | The class of the inner type |
| `==` | No | Yes | As the inner type |
| `Default`, and the traits `ExposeSecret` and `ExposeSecretMut` of `secrecy` | `SecretString`: yes | No | No |
| `into_inner()` | No | Yes | As the inner type |
| `Hash`, so it can be the key of a map | No | No: the class of a key is not in the schema | No |
| Memory wiped on drop | Yes. `T` must be `Zeroize` | `PiiString`: yes. `Pii<T>`: no, because most types cannot do that | As the inner type |

**There is no `Display`.** With `toolkit_utils::SecretString`, `format!("Bearer {token}")` compiles and sends `Bearer [REDACTED]`. Here the compiler finds this mistake, as with `secrecy`.

**`[REDACTED]` cannot be read back.** `Redacted` writes this text in place of a hidden value. Otherwise a client that sends back what it has read replaces the real password with this text.

**Why the same rule for personal data.** A plain `PiiString` that wrote `[REDACTED]` lost the value in an event, a row of a database, and an answer for a reader with rights, and nothing failed where the mistake was. A `Pii<u16>` wrote a text where its schema says `integer`. See [the comparison notes](../../../libs/toolkit-data-classification/docs/secret-string-vs-secrecy.md), section 8.

### Consequences

* Good, because a new field of these types is hidden in every log, and has its class.
* Good, because every place that writes a value can be found: search for `Exposed` and `.expose()`.
* Good, because **a forgotten decision is a compile error**. No value is lost in a database, an event, or a request, and no text `[REDACTED]` arrives where a value is expected.
* Bad, because **a struct with an `Exposed` field shows the value if it is serialized without `Redacted`**, for example into a structured log. The rule for a log is `{:?}` or `Redacted`.
* Bad, because a DTO with many personal fields has `Exposed<..>` in each one.
* Good, because no existing code must change.
* Bad, because there are three types with the name `SecretString` until the one in `toolkit-utils` is replaced.
* Bad, because `Redacted` writes the text `[REDACTED]` for a hidden number too, which does not fit its schema. An answer needs the mask `null`, and the field must be an `Option`.
* Bad, because `Secret<T>` cannot hold a `serde_json::Value`, which is not `Zeroize`. A `SecretString` can hold it as text.
* Bad, because the OpenAPI schema of `Pii<T>` and `Secret<T>` needs a hidden trait of `utoipa` (`__dev::ComposeSchema`). A new version of `utoipa` can break this, which the compiler finds.

### Confirmation

* `cargo test -p cf-gears-toolkit-data-classification --all-features`: the behavior of the table, for all types. The types mean the same as the marks, and they are valid in a chain of GTS types that GTS resolves.
* `cargo test -p cf-gears-toolkit-utils --all-features` and `-p cf-gears-toolkit-macros-tests`: `#[expand_vars]` and `#[api_dto]` with these types, a config that is expanded, merged as JSON and read again, and both answers of a DTO validated against its OpenAPI schema.
* The `compile_fail` examples in the documentation of the four types: a plain value in a struct with `#[derive(Serialize)]` does not compile.

## Pros and Cons of the Options

### Which type for secrets

* A. Only ours: good, because there is one type. Bad, because more than 40 crates use `secrecy` and must change, some of them public SDKs.
* B. Only `secrecy`: good, because fewer crates change. Bad, because it can never have a JSON Schema: the type and the trait are both external.
* C. Both: good, because nothing must change now, and it does not prevent A later. Bad, because the rule needs a review, and `toolkit-utils` would get a JSON Schema and data classes, which are not its purpose.
* D. A new type: good, because the types and the rules of the classes are in one crate, and the old type does not change. Bad, because there is a third type for some time.

### What Serialize does

* `[REDACTED]`: good, because a struct is safe in a structured log without any action. Bad, because a forgotten `Exposed` loses the value where it is needed, and the producer gets success. Bad, because a reader with the right to see the value gets the text too. Bad, because a number becomes a text that does not fit its schema.
* Not implemented: good, because every mistake is found by the compiler, as with `secrecy`. Good, because one rule holds for all four types. Bad, because every classified field of a struct that is written needs `Exposed`, and such a struct shows the value if somebody serializes it without `Redacted`.
* The value: bad, because nothing in the type of a field shows that the struct sends a secret or personal data.

### How a field exposes its value

* `Exposed<T>`: good, because it works in lists, options, and GTS types.
* `serialize_with`: bad, because it needs one function for each container, and GTS does not use it in a derived type. `serialize_option_exposed` of `toolkit-utils` stays for existing configs.

### How a value that is not a text is protected

* `Secret<T>` and `Pii<T>`: good, because they hide a number, an id, or a struct in the same way as a text. Bad, because the code must call `expose()`.
* Only a mark: good, because the type of the field does not change. Bad, because `{:?}` and `Serialize` show the value wherever somebody forgets `Redacted`.

### Which type for a personal text

* `SecretString`: bad, because its class is `secret`, and a mark cannot make it weaker. A reader who may see personal data does not get the email address, unless this reader may also see secrets, and then every API key is visible too. Bad, because it has no `==`, and an email address must be compared and found again. Bad, because a gear such as Settings Service never records a secret in its audit, so the old value of a personal field would be lost.
* A `String` with the mark: good, because the type of the field does not change, and `Redacted` and a consumer with the schema hide the value from a reader. Bad, because `{:?}` and `{}` print the value, so a log or an error text can contain it. Bad, because the class is not in the OpenAPI document: `utoipa` has no attribute for it on a field. Bad, because somebody can forget the mark.
* `PiiString`: good, because the class comes from the type and is in the JSON Schema and in the OpenAPI document. Good, because `{:?}` hides the value and `{}` does not compile, so `thiserror` and `format!` cannot put it into a text. Good, because it has `==`. Bad, because the code must call `expose()`, and it is a breaking change for a public struct.

The mark stays for a field whose type cannot change yet. The [comparison notes](../../../libs/toolkit-data-classification/docs/secret-string-vs-secrecy.md), section 8, have the output of each option for each reader.

## More Information

* Follow-ups, each a separate change:
  * replace `toolkit_utils::SecretString` in the other gears, and then remove it;
  * decide if the crates that use `secrecy` move to the new type;
  * replace plain `String` passwords, for example [#5590](https://github.com/constructorfabric/gears-rust/issues/5590);
  * `serialize_with` in derived GTS types, in the `gts-macros` crate.
* **When to review this decision**: `secrecy` gets a JSON Schema, or no crate uses it anymore.
* Code: `libs/toolkit-data-classification/src/text.rs`, `value.rs`, and `exposed.rs`.
* Comparison with `secrecy`, case by case, and the reasons for `PiiString`: [secret-string-vs-secrecy.md](../../../libs/toolkit-data-classification/docs/secret-string-vs-secrecy.md).
* Guide for developers: [17_data_classification.md](../../toolkit_unified_system/17_data_classification.md).
