---
description: "The crate `toolkit-data-classification` has types that hide themselves: `SecretString` and `PiiString` for texts, `Secret<T>` and `Pii<T>` for other values. They write `[REDACTED]` when they are printed or serialized, and bring the data class into the JSON Schema. `Exposed` writes the value on purpose. New code uses them. `toolkit_utils::SecretString` stays for backward compatibility."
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

## Decision Outcome

* **D. A new type in `toolkit-data-classification`.** Everything about data classes is in one crate, and existing code continues to work without a change. `toolkit_utils::SecretString` stays as it is for backward compatibility and will be replaced in the other gears soon.
* **`Serialize` writes `[REDACTED]`**, because a struct with such a field must be usable in a log and in an answer.
* **`Exposed<T>`**, because GTS ignores `serialize_with` in derived types.
* **`Secret<T>` and `Pii<T>`**, because a mark hides nothing by itself. `classify::secret` does not exist, and `classify::pii` is only for a field whose type cannot change.

### Which SecretString to Use

* **New code uses `toolkit_data_classification::SecretString`.**
* **A type with a JSON Schema, or one that is serialized, must use it.** With the two others it does not compile.
* Existing code can keep `toolkit_utils::SecretString` until it is replaced.
* Existing code can keep `secrecy::SecretString`. `From` converts between it and the new type.
* **The new crate does not depend on `toolkit-utils`.** Both text types work in config fields with `#[expand_vars]`, because `toolkit-utils` implements its trait `ExpandVars` for them, as it does for `secrecy::SecretString` (feature `data-classification`, enabled by `toolkit`).

### Behavior

| | `SecretString`, `Secret<T>` | `PiiString`, `Pii<T>` | `Exposed<..>` of them |
|---|---|---|---|
| `Debug` | `[REDACTED]` | `[REDACTED]` | `[REDACTED]` |
| `Display` | No | No | No |
| `Serialize` | `[REDACTED]` | `[REDACTED]` | The value |
| `Deserialize` | The value. Errors do not quote it. `[REDACTED]` is an error | The same | The same |
| JSON Schema and OpenAPI | Class `secret` | Class `pii` | The class of the inner type |
| `==` | No | Yes | As the inner type |
| `Hash`, so it can be the key of a map | No | No: the class of a key is not in the schema | No |
| Memory wiped on drop | Yes. `T` must be `Zeroize` | `PiiString`: yes. `Pii<T>`: no, because most types cannot do that | As the inner type |

**There is no `Display`.** With `toolkit_utils::SecretString`, `format!("Bearer {token}")` compiles and sends `Bearer [REDACTED]`. Here the compiler finds this mistake, as with `secrecy`.

**`[REDACTED]` cannot be read back.** Otherwise a client that sends back what it has read replaces the real password with this text.

### Consequences

* Good, because a new field of these types is hidden in every log and in every answer, and has its class.
* Good, because every place that writes a value can be found: search for `Exposed` and `.expose()`.
* Bad, because **a value is lost if a struct is serialized into a database, an event, or a request, and somebody forgot `Exposed`**. A test must check the value. When it is read back into the type, there is an error.
* Good, because no existing code must change.
* Bad, because there are three types with the name `SecretString` until the one in `toolkit-utils` is replaced.
* Bad, because a hidden number is the text `[REDACTED]`, which does not fit its schema. An answer needs `null` or `Exposed`.
* Bad, because `Secret<T>` cannot hold a `serde_json::Value`, which is not `Zeroize`. A `SecretString` can hold it as text.
* Bad, because the OpenAPI schema of `Pii<T>` and `Secret<T>` needs a hidden trait of `utoipa` (`__dev::ComposeSchema`). A new version of `utoipa` can break this, which the compiler finds.

### Confirmation

* `cargo test -p cf-gears-toolkit-data-classification --all-features`: the behavior of the table, for all types. The types mean the same as the marks, and they are valid in a chain of GTS types that GTS resolves.
* `cargo test -p cf-gears-toolkit-utils --all-features` and `-p cf-gears-toolkit-macros-tests`: `#[expand_vars]` and `#[api_dto]` with these types.

## Pros and Cons of the Options

### Which type for secrets

* A. Only ours: good, because there is one type. Bad, because more than 40 crates use `secrecy` and must change, some of them public SDKs.
* B. Only `secrecy`: good, because fewer crates change. Bad, because it can never have a JSON Schema: the type and the trait are both external.
* C. Both: good, because nothing must change now, and it does not prevent A later. Bad, because the rule needs a review, and `toolkit-utils` would get a JSON Schema and data classes, which are not its purpose.
* D. A new type: good, because the types and the rules of the classes are in one crate, and the old type does not change. Bad, because there is a third type for some time.

### What Serialize does

* `[REDACTED]`: good, because it is safe without any action. Bad, because a forgotten `Exposed` loses the value where it is needed.
* Not implemented: good, because every mistake is found by the compiler. Bad, because no struct with such a field can be logged, returned, or used as a GTS type. Developers would use a `String`.
* The value: bad, because every answer and every structured log shows it.

### How a field exposes its value

* `Exposed<T>`: good, because it works in lists, options, and GTS types.
* `serialize_with`: bad, because it needs one function for each container, and GTS ignores it in a derived type without a warning. `serialize_option_exposed` of `toolkit-utils` stays for existing configs.

### How a value that is not a text is protected

* `Secret<T>` and `Pii<T>`: good, because they hide a number, an id, or a struct in the same way as a text. Bad, because the code must call `expose()`.
* Only a mark: good, because the type of the field does not change. Bad, because `{:?}` and `Serialize` show the value wherever somebody forgets `Redacted`.

## More Information

* Follow-ups, each a separate change:
  * replace `toolkit_utils::SecretString` in the other gears, and then remove it;
  * decide if the crates that use `secrecy` move to the new type;
  * replace plain `String` passwords, for example [#5590](https://github.com/constructorfabric/gears-rust/issues/5590);
  * `serialize_with` in derived GTS types, in the `gts-macros` crate.
* **When to review this decision**: `secrecy` gets a JSON Schema, or no crate uses it anymore.
* Code: `libs/toolkit-data-classification/src/text.rs`, `value.rs`, and `exposed.rs`.
* Guide for developers: [17_data_classification.md](../../toolkit_unified_system/17_data_classification.md).
