# Data Classification: Personal Data and Secrets

Some fields contain personal data or secrets, such as an email address or a password. Not every user may see them, and they must not be in a log or in an error. This page explains how to declare such a field and what then happens to its value.

**Design references:** [ADR toolkit/0008 data classification](../adrs/toolkit/0008-toolkit-data-classification.md) · [ADR toolkit/0009 `SecretString` and `PiiString`](../adrs/toolkit/0009-toolkit-secret-and-pii-strings.md)

<!-- Tests check the examples and schemas of this page. After a change, run:
     cargo test -p cf-gears-toolkit-data-classification --all-features
     cargo test -p cf-gears-toolkit-macros-tests --test data_classification -->

<!-- toc -->

- [Core rules](#core-rules)
- [The classes](#the-classes)
- [What happens to a value](#what-happens-to-a-value)
- [SecretString and PiiString](#secretstring-and-piistring)
- [Pii and Secret: other types](#pii-and-secret-other-types)
- [When do I need Exposed?](#when-do-i-need-exposed)
- [Marks: the last resort](#marks-the-last-resort)
- [Logs](#logs)
- [Errors](#errors)
- [API answers](#api-answers)
- [Databases, events, and requests to other services](#databases-events-and-requests-to-other-services)
- [GTS types](#gts-types)
  - [Types Registry and Event Broker](#types-registry-and-event-broker)
- [A schema that is written by hand](#a-schema-that-is-written-by-hand)
- [Did I forget a field?](#did-i-forget-a-field)
- [Good to know](#good-to-know)
- [Checklist](#checklist)

<!-- /toc -->

## Core rules

- **Rule**: A text that gives access to something is a `SecretString`. A text about a person is a `PiiString`. For other types, use `Secret<T>` and `Pii<T>`. All four hide themselves in logs and errors, and none of them can be serialized by accident.
- **Rule**: A struct with a plain `PiiString`, `SecretString`, `Pii<T>`, or `Secret<T>` does not compile with `#[derive(Serialize)]`. A field whose value must be in the JSON that you write is an `Exposed<..>`. Return such a struct to a reader through `Redacted`, and only where somebody has checked who receives it. See [When do I need Exposed?](#when-do-i-need-exposed)
- **Rule**: `classify::pii` is the last resort, for a field whose type you cannot change. **It hides nothing by itself.** Print and return such a struct only through `Redacted`.
- **Rule**: Never put the result of `.expose()` into a log, an error, a metric label, a span attribute, or a URL.

Everything is in one crate:

```toml
# The feature is only for a gear with a REST API: the types can then be fields of an `#[api_dto]`
toolkit-data-classification = { workspace = true, features = ["utoipa"] }
```

## The classes

| Class | Meaning | Examples | Who may see the value |
|---|---|---|---|
| `public` | Everybody who can read the object may see the field. **This is the default for a field without a class** | Name of a template, status, time | Every reader of the object. It may be in logs and errors |
| `pii` | Personal data ("personally identifiable information"): it describes or identifies a person | Name, email address, phone number, postal address, IP address, date of birth | Only a reader who has the right to see personal data. Never a log, never an error |
| `secret` | It gives access to something | Password, token, API key, private key, connection string with a password | Only the code that uses it. Never a log, an error, or a normal API answer |
| `opaque` | A value with free content. You list the parts that are personal, the rest is public | Answer of an external service | The listed parts are `pii`. It cannot list secrets, see below |

**Why can `opaque` not list secrets?** Nobody can check the listed paths, because no schema describes the value. A path with a mistake hides nothing, and the value stays visible. For a password or a token this is too dangerous. If the value can contain a secret, hide all of it: keep it as text in a `SecretString`.

**Why is personal data not just a secret?** Because the two have different readers. Nobody reads a secret: one piece of code uses it. People read personal data: the person, support staff, an auditor. Take a struct with an email address and an API key, and a support engineer who may see personal data:

| The email address is | A reader without rights | The support engineer | `{:?}` in a log |
|---|---|---|---|
| A `String` without a class | ⚠️ sees it | sees it | ⚠️ prints it |
| An `Exposed<SecretString>` | hidden | ⚠️ **hidden**. To see it, the engineer needs the right to see secrets, and then also sees the API key | hidden |
| A `String` with `classify::pii` | hidden | sees it | ⚠️ prints it |
| An `Exposed<PiiString>` | hidden | sees it | hidden |

So the class `pii` is necessary, and `SecretString` cannot replace `PiiString`: its class is `secret`, and a mark cannot make it weaker. A secret is also never stored in an audit trail, and it has no `==`, but an email address must be found again and compared. The gears that need the class most are those that show the data of other gears, such as Audit: they do not know what a field means, they have only its schema. See [the comparison notes](../../libs/toolkit-data-classification/docs/secret-string-vs-secrecy.md), section 8, for the output of each row.

If you are not sure, use the stricter class. Three cases are often unclear:

- **An internal id, such as the UUID of a user.** It is personal data in the sense of the law, because the platform can find the person. It is usually left `public` here, because logs and audit records need it to find what belongs together. Never use an email address or a name as an id.
- **A free text that a user writes**, such as a comment. It can contain anything, so it is `pii`.
- **Sensitive personal data**, such as health or religion. There is no class of its own. Use `pii`, and restrict the access to the whole object.

## What happens to a value

The class is only information. **The type of the field and the code that writes it decide what gets out:**

| Field | `{:?}` of the struct | `{}` of the field | `Json(dto)`, `serde_json` | `Redacted::new(&dto)` | `Redacted` with `.visible_to(DataClass::Pii)` |
|---|---|---|---|---|---|
| `String` without a class | value | value | value | value | value |
| `PiiString`, `Pii<T>` | `[REDACTED]` | does not compile | does not compile | does not compile | does not compile |
| `Exposed` of them | `[REDACTED]` | does not compile | ⚠️ **value** | `[REDACTED]` | value |
| `SecretString`, `Secret<T>` | `[REDACTED]` | does not compile | does not compile | does not compile | does not compile |
| `Exposed` of them | `[REDACTED]` | does not compile | ⚠️ **value** | `[REDACTED]` | `[REDACTED]` |
| `String` with `classify::pii` | ⚠️ **value** | ⚠️ **value** | ⚠️ **value** | `[REDACTED]` | value |
| `Value` with `classify::opaque` | ⚠️ **value** | ⚠️ **value** | ⚠️ **value** | listed parts are `[REDACTED]` | value |

A test checks this table: `tests/rust_types.rs` in `libs/toolkit-data-classification`. "Does not compile" means that the struct cannot derive `Serialize`, unless the field has `#[serde(skip_serializing)]`. The documentation of the types has it as `compile_fail` examples.

The cells with ⚠️ show the value:

- **A mark protects only where somebody remembers to use `Redacted`.** This is the reason to prefer the types.
- **`Json(dto)` writes the value of an `Exposed` field**, because this is what `Exposed` means. Return a DTO with personal data through `Redacted`, and log a struct with `{:?}` or with `Redacted`, never with `serde_json`.

## SecretString and PiiString

```rust
use serde_json::json;
use toolkit_data_classification::{Exposed, PiiString, Redacted, SecretString};

#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
struct Account {
    id: u32,
    owner: Exposed<PiiString>, // the value is written, and `Redacted` hides it from a reader
    #[serde(skip_serializing)]
    password: SecretString, // the value is never written
}

let account = Account {
    id: 1,
    owner: "Maria Keller".into(),
    password: "p-123".into(),
};

assert_eq!(
    format!("{account:?}"),
    "Account { id: 1, owner: [REDACTED], password: [REDACTED] }"
);
assert_eq!(serde_json::to_value(&account)?, json!({ "id": 1, "owner": "Maria Keller" }));
assert_eq!(
    serde_json::to_value(Redacted::new(&account))?,
    json!({ "id": 1, "owner": "[REDACTED]" })
);
assert_eq!(account.password.expose(), "p-123"); // on purpose, for example for an HTTP header
# Ok::<(), serde_json::Error>(())
```

**A plain `SecretString` or `PiiString` cannot be serialized.** This works like `secrecy::SecretString`: the compiler stops, and you decide what happens with the value. Either it must be written, then the field is an `Exposed<..>`. Or it must not, then the field has `#[serde(skip_serializing)]`, or it is not a part of this struct.

```rust,compile_fail
#[derive(serde::Serialize)]
struct Account {
    password: toolkit_data_classification::SecretString,
}
```

**The class is a part of the type.** You do not add anything to such a field, and the keyword is in its JSON Schema:

| Type | In the JSON Schema |
|---|---|
| `SecretString`, `Secret<T>`, and `Exposed` of them | `"x-cf-data-classification": "secret"` |
| `PiiString`, `Pii<T>`, and `Exposed` of them | `"x-cf-data-classification": "pii"` |

So `PiiString` means the same as a `String` with `#[schemars(transform = classify::pii)]`, but it also hides itself. A mark on such a field cannot make it weaker: `classify::public` on a `SecretString` changes nothing. With the feature `utoipa`, the keyword is also in the OpenAPI schema. `Option<PiiString>` and `Vec<PiiString>` work the same way.

Both types also:

- **wipe the memory on drop.** This does not cover copies, such as the result of `PiiString::into_inner()` or the buffer of a JSON parser;
- **never quote the value in their own error of deserialization**. If the surrounding type is wrong, for example a text instead of a list, serde still quotes the text;
- **refuse to read `[REDACTED]`.** This is the text that `Redacted` writes in place of a hidden value. If it arrives, somebody stored or sent the hidden form, and the value is lost. An example is a client that sends back what it has read. The error stops it from replacing the real value.

Neither type can be the key of a `HashMap`, because the class of a key does not get into the JSON Schema. If the keys of a map are personal, put the whole map into `Pii`, for example `Pii<HashMap<String, u32>>`.

Both types work in the config of a gear, also with `#[expand_vars]`:

```rust,ignore
#[derive(Debug, serde::Deserialize, toolkit_macros::ExpandVars)]
struct Config {
    #[expand_vars]
    client_secret: SecretString, // "${CLIENT_SECRET}" in the YAML file
}
```

A config that is also written, for example to merge it or to store it, uses `Option<Exposed<SecretString>>` for the field. `#[expand_vars]` works through `Exposed` too.

There are three differences between the two types:

- **`PiiString` has `==`.** `SecretString` has no `==`, because the duration of a normal comparison tells how much of a guess is right. Compare secrets with a constant-time function, for example from the crate `subtle`.
- **`SecretString` has what `secrecy::SecretString` has**: a `Default` (an empty secret, for a field with `#[serde(default)]`), and the traits `ExposeSecret` and `ExposeSecretMut` of `secrecy`, so generic code for `secrecy` takes it.
- **`PiiString` has `into_inner()`.** A secret cannot be taken out as a `String`.

**There are two more types with the name `SecretString`.** Use the one from `toolkit-data-classification` in new code:

| Type | When |
|---|---|
| `toolkit_data_classification::SecretString` | New code, and every type with a JSON Schema |
| `toolkit_utils::SecretString` | Existing code only. It stays for backward compatibility and will be replaced. ⚠️ It has a `Display`, so `format!("Bearer {token}")` compiles and sends `Bearer [REDACTED]` |
| `secrecy::SecretString` | Existing code, and external crates that need it. `From` converts between it and ours. It has no JSON Schema, so it cannot be a field of a GTS type or of a DTO |

See [ADR 0009](../adrs/toolkit/0009-toolkit-secret-and-pii-strings.md).

## Pii and Secret: other types

For a number, a date, an id, a struct, or a list, use `Pii<T>` or `Secret<T>`. They work like the texts:

```rust
use serde_json::{Value, json};
use toolkit_data_classification::{Exposed, Pii, Redacted, Secret};

#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
struct Address {
    city: String,
}

#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
struct Person {
    birth_year: Exposed<Pii<u16>>,
    home: Exposed<Pii<Address>>,
    #[serde(skip_serializing)]
    signing_key: Secret<Vec<u8>>, // never written
}

let person = Person {
    birth_year: 1990.into(),
    home: Address { city: "Bonn".into() }.into(),
    signing_key: vec![1, 2, 3].into(),
};

assert_eq!(
    format!("{person:?}"),
    "Person { birth_year: [REDACTED], home: [REDACTED], signing_key: [REDACTED] }"
);
assert_eq!(
    serde_json::to_value(&person)?,
    json!({ "birth_year": 1990, "home": { "city": "Bonn" } })
);
assert_eq!(
    serde_json::to_value(Redacted::new(&person).mask(Value::Null))?,
    json!({ "birth_year": null, "home": null })
);
assert_eq!(*person.birth_year.expose(), 1990);
# Ok::<(), serde_json::Error>(())
```

- **A plain `Pii<T>` or `Secret<T>` cannot be serialized**, like the texts. Use `Exposed<Pii<T>>` for a field that is written.
- **Hide a number as `null`.** Without `.mask(..)`, `Redacted` writes the text `[REDACTED]`, although the schema of `birth_year` says `integer`. A client that expects a number cannot read this. See [API answers](#api-answers).
- **Write `Option<Pii<T>>`, not `Pii<Option<T>>`.** Then `None` is `null`.
- **For a text, use `PiiString` and `SecretString`.** `Pii<String>` hides the value too, but it does not wipe the memory.
- **`Secret<T>` wipes the memory on drop.** So `T` must implement `zeroize::Zeroize`. Bytes do, and a struct can derive it. `serde_json::Value` does not: keep a secret JSON document as text in a `SecretString`.
- **To read the type from JSON, `T` must be both `Deserialize` and `Serialize`.** The second one is needed to recognize `[REDACTED]`.

## When do I need Exposed?

**Whenever the field is a part of a struct that is serialized.** A plain `PiiString`, `SecretString`, `Pii<T>`, or `Secret<T>` has no `Serialize`, so the compiler asks you to decide:

| Where the field is | Type |
|---|---|
| Domain struct, error, argument of a function | `PiiString` |
| Body of a request that you only read | `PiiString`. Reading works without `Exposed` |
| Your code needs the value, for example to send an email | `PiiString`, and `.expose()` at the place where you need it |
| A struct that is serialized, but this field must not be written | `PiiString` with `#[serde(skip_serializing)]` |
| API answer | `Exposed<PiiString>`. If not every reader may see it, return the DTO through `Redacted` |
| Event, JSON column, or request to another service, and the receiver needs the value | `Exposed<PiiString>` |

`Exposed` changes only `Serialize`. `{:?}` still prints `[REDACTED]`, and the class stays in the JSON Schema, so `Redacted` and a consumer with the schema can still hide the value.

**Why can a plain `PiiString` not be serialized?** `Serialize` does not know if it writes a log, an API answer, or an event. If it wrote `[REDACTED]`, an event or a row of a database would lose the value, and nothing would fail where the mistake is. If it wrote the value, nothing in the type would show that the struct sends personal data. So the compiler asks, and `Exposed` says: this one must go out. A reviewer finds all these places with a search for `Exposed`.

**Why is `Exposed<SecretString>` so rare?** It works in the same way. But personal data often has a reader who may see it: a user opens their own profile, or Audit shows who did something. A secret almost never has one. Your code uses it with `.expose()`, for example in an HTTP header. There are three exceptions: a key that is shown once when it is created, the body of a request to the service that the secret belongs to, and a config that is written again.

## Marks: the last resort

A mark adds the class to the JSON Schema and does nothing else. There are only two reasons to use one:

| Mark | When |
|---|---|
| `classify::opaque(PATHS)` | A value with free content, and you know which parts are personal |
| `classify::pii` | A personal field whose type you cannot change yet, in a public struct until its next breaking version. In `overrides(...)` of a [GTS type](#gts-types) it is an alternative to `PiiString` |

There is no mark for a secret: use `SecretString` or `Secret<T>`.

```rust
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};
use toolkit_data_classification::{Exposed, PiiString, Redacted, classify};

const PERSONAL_PARTS: &[&str] = &["/user/email"];

#[derive(Serialize, JsonSchema)]
struct Mail {
    template: String, // no class, so it is public
    sender: Exposed<PiiString>,

    // We do not know everything in this value, but we know where the email address is
    #[schemars(transform = classify::opaque(PERSONAL_PARTS))]
    provider_response: Value,
}

let mail = Mail {
    template: "welcome".into(),
    sender: "maria@example.com".into(),
    provider_response: json!({ "status": 250, "user": { "email": "maria@example.com" } }),
};

let log: Value = serde_json::from_str(&Redacted::new(&mail).to_string())?;
assert_eq!(
    log,
    json!({
        "template": "welcome",
        "sender": "[REDACTED]",
        "provider_response": { "status": 250, "user": { "email": "[REDACTED]" } }
    })
);
# Ok::<(), serde_json::Error>(())
```

⚠️ `{:?}` and `Json(mail)` would show the email address in `provider_response`, and `Json(mail)` also the `sender`. If you do not know what a value can contain, use `Pii<Value>` for all of it. If you misspell a mark, for example `classify::pi`, the code does not compile.

## Logs

```rust
use toolkit_data_classification::{PiiString, Redacted, classify};

#[derive(Debug)]
struct Account {
    id: u32,
    email: PiiString,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
struct Mail {
    #[schemars(transform = classify::pii)]
    sender: String,
    template: String,
}

let account = Account { id: 7, email: "maria@example.com".into() };
let mail = Mail { sender: "maria@example.com".into(), template: "welcome".into() };

// Every personal or secret field has a type that hides itself
tracing::info!(account = ?account, "created");
assert_eq!(format!("{account:?}"), "Account { id: 7, email: [REDACTED] }");

// The struct has fields with a mark
tracing::info!(mail = %Redacted::new(&mail), "sent");
assert_eq!(Redacted::new(&mail).to_string(), r#"{"sender":"[REDACTED]","template":"welcome"}"#);
```

- `tracing::info!(email = %user.email)` does not compile for these types. Write `?user.email` to log `[REDACTED]`, or log the id of the user instead.
- `Redacted` shows only public fields. Do not use `.visible_to(..)` for a log.
- `#[tracing::instrument]` records every argument with `{:?}`. Name each argument that contains personal data in `skip(..)`, or use `skip_all`.
- The path of a request is in the log of every error. Do not put an email address or a token into a URL.
- The same rules apply to span attributes and metric labels.

## Errors

The `detail` of a `CanonicalError` is sent to the client. The diagnostic text of `CanonicalError::internal(..)` is written to the log. Neither may contain personal data or a secret. The library cannot look into a text, so **the types protect an error only until somebody calls `.expose()`**:

```rust
use toolkit_data_classification::PiiString;

#[derive(Debug, thiserror::Error)]
enum DomainError {
    // `{email}` does not compile. `{email:?}` prints `[REDACTED]`
    #[error("the email address is already in use")]
    EmailAlreadyExists { email: PiiString },
}

let error = DomainError::EmailAlreadyExists { email: "maria@example.com".into() };
assert_eq!(error.to_string(), "the email address is already in use");
assert_eq!(format!("{error:?}"), "EmailAlreadyExists { email: [REDACTED] }");
```

- Name the field and the rule, not the value: `with_field_violation("email", "is not an email address", "INVALID_FORMAT")`.
- Do not forward the text of a JSON Schema validation error or of a parser. It can contain the rejected value. The JSON extractor of ToolKit adds the parser text to its error. For a route that receives personal data or secrets, turn this off with `.layer(axum::Extension(RedactJsonErrors))` (`toolkit::api::rest::extract::RedactJsonErrors`).
- To add a struct to an error, use `Redacted::new(&value)`. It can be serialized too.

See [05_errors_rfc9457.md](05_errors_rfc9457.md).

## API answers

**`Json(dto)` writes the value of every `Exposed` field, and a DTO cannot have a plain `SecretString`, `PiiString`, `Secret<T>`, or `Pii<T>`.** Decide for each field what the reader needs:

| Case | What to write |
|---|---|
| Nobody needs the value | Leave the field out of the DTO |
| Every reader of this endpoint may see it, for example their own profile | `Exposed<PiiString>` or `Exposed<Pii<T>>` |
| Some readers may see it, others not | `Option<Exposed<PiiString>>`, and return the DTO through `Redacted` with the mask `null` |
| A secret that is shown once, when it is created | `Exposed<SecretString>`, in a DTO that only this endpoint uses |

For the third case, first ask the `PolicyEnforcer` if the reader may see personal data (see [06_authn_authz_secure_orm.md](06_authn_authz_secure_orm.md)). Then pass the strictest class that this reader may see:

```rust
use serde_json::{Value, json};
use toolkit_data_classification::{DataClass, Exposed, PiiString, Redacted, SecretString};

#[derive(serde::Serialize, schemars::JsonSchema)]
struct UserDto {
    id: u32,
    email: Option<Exposed<PiiString>>,
    api_key: Option<Exposed<SecretString>>,
}

fn answer(user: &UserDto, may_see_personal_data: bool) -> serde_json::Result<Value> {
    let visible = if may_see_personal_data { DataClass::Pii } else { DataClass::Public };
    // In a handler: `Json(Redacted::new(&user).visible_to(visible).mask(Value::Null)).into_response()`
    serde_json::to_value(Redacted::new(user).visible_to(visible).mask(Value::Null))
}

let user = UserDto {
    id: 1,
    email: Some("maria@example.com".into()),
    api_key: Some("k-123".into()),
};

assert_eq!(answer(&user, false)?, json!({ "id": 1, "email": null, "api_key": null }));
assert_eq!(answer(&user, true)?, json!({ "id": 1, "email": "maria@example.com", "api_key": null }));
# Ok::<(), serde_json::Error>(())
```

A DTO of a gear uses `#[api_dto]`. It does not add `JsonSchema`, which `Redacted` needs, so derive it too:

```rust,ignore
#[toolkit_macros::api_dto(response)]
#[derive(schemars::JsonSchema)]
pub struct UserDto {
    pub id: Uuid,
    // `.mask(Value::Null)` hides both as `null`, so both can be `null` in the schema.
    pub email: Option<Exposed<PiiString>>,
    pub birth_year: Option<Exposed<Pii<u16>>>,
}
```

The classes of both fields are also in the OpenAPI document. A mark, such as `classify::opaque`, is only in the JSON Schema.

`.mask(..)` sets what stands in place of a hidden value. Without it, this is the text `[REDACTED]`. A client that expects a number cannot read this text, so use `null` in an API.

⚠️ **A field that `Redacted` can hide as `null` must be an `Option`.** Otherwise the OpenAPI document says that the field is required and cannot be `null`, and a client with a typed model cannot read the answer for a reader without rights. The test `both_answers_of_a_dto_fit_its_openapi_schema` in `libs/toolkit-macros-tests` validates both answers of this DTO against its OpenAPI schema.

⚠️ A client can send back the `null` that it has read. Do not take it for "delete the value": use a separate struct for the update, and leave a field unchanged if the caller may not see it. Only the text `[REDACTED]` is refused automatically.

**A gear that returns stored JSON documents**, such as Audit, has no Rust type for them. It uses the schema of the document. A reader with the right to see personal data gets the original values, all others do not:

```rust
use serde_json::{Value, json};
use toolkit_data_classification::{DataClass, SchemaClassification};

// The resolved schema of the event type, from Types Registry
let schema = json!({
    "type": "object",
    "properties": {
        "data": {
            "type": "object",
            "properties": {
                "action": { "type": "string" },
                "actor_email": { "type": "string", "x-cf-data-classification": "pii" }
            }
        }
    }
});
let stored = json!({ "action": "login", "actor_email": "maria@example.com" });
let classification = SchemaClassification::new(schema); // keep it, do not build it for each event

let mut for_auditor = stored.clone();
let hidden = classification.redact("/data", &mut for_auditor, DataClass::Pii, &Value::Null).unwrap();
assert_eq!(for_auditor, stored);
assert!(hidden.is_empty());

let mut for_others = stored;
let hidden = classification.redact("/data", &mut for_others, DataClass::Public, &Value::Null).unwrap();
assert_eq!(for_others, json!({ "action": "login", "actor_email": null }));
assert_eq!(hidden, ["/actor_email"]);
```

⚠️ Use the schema of exactly the version that wrote the document. A property that the schema does not declare has no class, so it is shown. If the schema says `"additionalProperties": false`, it is hidden from everybody who may not see secrets.

The library does not check permissions, and it does not record who has read personal data. Your gear does both.

## Databases, events, and requests to other services

**A struct that you serialize into a JSON column, an event, or a request cannot have a plain field of these types: it does not compile.** So a value is never lost because somebody forgot something. If personal data must arrive:

- For a JSON column, an event, or a request body, use `Exposed<PiiString>` or `Exposed<Pii<T>>` in the struct that is written.
- For a column of its own, pass `value.expose()`. A SeaORM entity has plain types, so its `{:?}` shows the value: do not log an entity, and convert it to the domain struct in the repository.

For example, an event for Audit needs `Exposed<PiiString>`. The mark stays in its schema, so Audit still hides the value from a reader who may not see it.

**Never store a secret as plain text, and never put it into an event.** Keep it in the credential store (`gears/credstore`) and store only its reference. If you only need to verify it, store a hash. `Exposed<SecretString>` is for a request to the service that the secret belongs to, and for a secret that is shown once.

Send personal data only to a receiver that needs it. Everybody who can read the topic can read the event: Event Broker does not hide anything.

## GTS types

In GTS, a type can be derived from a base type. Each type declares its own fields. All types and marks of this page can be used there. Here `AuditEventV1` is the base type and `MessageSentV1` is derived from it:

```rust,ignore
use gts::store::GtsStore;
use serde_json::{Value, json};
use toolkit_data_classification::{DataClass, Exposed, PiiString, SchemaClassification};
use toolkit_gts::{GtsInstanceId, GtsSchema, gts_type_schema_template};

#[gts_type_schema_template(
    dir_path = "schemas",
    type_id = gts_id!("example.core.app.audit_event.v1~"),
    description = "Base type of all audit events",
    properties = "id,actor_email,subject_label,payload",
    base = true,
    gts_abstract = true
)]
pub struct AuditEventV1<P> {
    pub id: GtsInstanceId,
    pub actor_email: Exposed<PiiString>, // Audit needs the value
    pub subject_label: String, // public in most events
    pub payload: P,
}

#[gts_type_schema_template(
    dir_path = "schemas",
    base = AuditEventV1,
    type_id = gts_id!("example.core.app.audit_event.v1~example.core.app.message_sent.v1~"),
    description = "A message was sent",
    properties = "template,recipient",
    // In this event the label is the name of a person. This describes the field again for
    // the JSON Schema of this event. The Rust field stays the `String` of the base type.
    overrides(AuditEventV1 = {
        subject_label: PiiString,
    })
    // Alternative with the same JSON Schema: keep the Rust type and add only the mark.
    // overrides(AuditEventV1 = {
    //     #[schemars(transform = toolkit_data_classification::classify::pii)]
    //     subject_label: String,
    // })
)]
pub struct MessageSentV1 {
    pub template: String,
    pub recipient: Exposed<PiiString>,
}

// A gear gets the resolved schema from Types Registry (`resolved_schema`).
// This example resolves it itself.
let base = AuditEventV1::<()>::gts_schema_with_refs();
let derived = MessageSentV1::gts_schema_with_refs();
let mut store = GtsStore::new();
for schema in [&base, &derived] {
    let id = schema["$id"].as_str().unwrap().trim_start_matches("gts://");
    store.register_schema(id, schema)?;
}
let resolved_schema = store.resolve_schema_refs(&derived)?;

let classification = SchemaClassification::new(resolved_schema);
let mut event = json!({
    "id": "example",
    "actor_email": "admin@example.com",
    "subject_label": "Maria Keller",
    "payload": { "template": "welcome", "recipient": "maria@example.com" }
});
classification
    .redact("", &mut event, DataClass::Public, &Value::Null)
    .unwrap();

assert_eq!(
    event,
    json!({
        "id": "example",
        "actor_email": null,
        "subject_label": null,
        "payload": { "template": "welcome", "recipient": null }
    })
);
```

Always use the **resolved** schema: the one that already contains the base types. Otherwise the library cannot see the marks of the base type and hides everything.

A real gear uses `#[gts_type_schema(...)]`, which also registers the type. The fields are the same.

**The generated JSON Schema.** The base type: `actor_email` has a class, `subject_label` has none, so it is public:

```json
{
  "$id": "gts://gts.example.core.app.audit_event.v1~",
  "$schema": "http://json-schema.org/draft-07/schema#",
  "description": "Base type of all audit events",
  "type": "object",
  "x-gts-abstract": true,
  "properties": {
    "id": {
      "type": "string",
      "title": "GTS Instance ID",
      "description": "GTS instance identifier",
      "x-gts-instance-ref": "gts.*"
    },
    "actor_email": { "type": "string", "x-cf-data-classification": "pii" },
    "subject_label": { "type": "string" },
    "payload": { "type": "object" }
  },
  "required": ["id", "actor_email", "subject_label", "payload"],
  "additionalProperties": false
}
```

The derived type: it refers to the base type and adds its own fields in `payload`. Because of `overrides(...)`, it also describes `subject_label` again, now with a class:

```json
{
  "$id": "gts://gts.example.core.app.audit_event.v1~example.core.app.message_sent.v1~",
  "$schema": "http://json-schema.org/draft-07/schema#",
  "description": "A message was sent",
  "type": "object",
  "allOf": [
    { "$ref": "gts://gts.example.core.app.audit_event.v1~" },
    {
      "type": "object",
      "properties": {
        "subject_label": { "type": "string", "x-cf-data-classification": "pii" },
        "payload": {
          "type": "object",
          "properties": {
            "template": { "type": "string" },
            "recipient": { "type": "string", "x-cf-data-classification": "pii" }
          },
          "required": ["template", "recipient"],
          "additionalProperties": false
        }
      },
      "required": ["subject_label"]
    }
  ]
}
```

Both parts of the `allOf` describe `subject_label`. The strictest class wins, so it is `pii` in this event, and public in all other events.

⚠️ **`overrides(...)` changes only the JSON Schema.** It cannot change the type of a field that belongs to the base type. In Rust, `subject_label` is still a `String`: Audit hides the name, but `{:?}` and `Serialize` show it. So do not log such an event with `{:?}`. Choose by the field:

| The field is personal | In the base type | In the derived type |
|---|---|---|
| In most events, or you want the safest way | `Exposed<PiiString>`. It is then hidden in every log, and personal in every event | Nothing |
| Only in a few events, such as `subject_label` | `String` | `PiiString` in `overrides(...)` |

⚠️ GTS does not use `#[serde(serialize_with = "...")]` in a derived type. Use `Exposed` instead.

If the whole value has one class, a type can use a GTS trait instead, as Settings Service does. See [GTS Traits](../../guidelines/GTS.md#10-gts-traits). ⚠️ The library reads only the keyword, never a trait. If `SchemaClassification` or `Redacted` must hide the value, it also needs the class in the schema.

### Types Registry and Event Broker

Both work with classified types without a change. They store and transport the keyword, but they do not know what it means:

- **Ask for the resolved schema.** A read from Types Registry returns no documents by default. Select `EntityField::ResolvedSchema`:

  ```rust,ignore
  let options = ReadOptions {
      projection: Projection::Select(FieldSelection::with(&[EntityField::ResolvedSchema])),
      ..ReadOptions::default()
  };
  let schema = registry.get_type_schema(&ctx, &type_id, options).await?;
  let resolved_schema = schema.resolved_schema.ok_or("resolved_schema was not selected")?;
  let classification = SchemaClassification::new(resolved_schema);
  ```

- **`EventType::data_schema` of Event Broker also works**, but it describes only `data`: use the root `""`. A class on the whole event type or on another field of the event is not in it. Use the resolved schema if a type has one.
- **Do not use `effective_properties()` of the old `TypesRegistryClient`.** There the field of the derived type replaces the one of the base type, with its class.
- **You can add a class later.** Publish the type again with the same identifier. Types Registry also resolves the derived types again, so data that is already stored is hidden there too. A `SchemaClassification` that you keep does not change, so read the schema again and build a new one. Set `fresh: true` in the `ReadOptions` for this: without it, the client can answer from its cache with the old schema.
- ⚠️ **Types Registry also accepts a new revision without the class, and a class with a misprint.** The first one makes the field visible, so a review must find it. The second one hides the field. `lint_schema` finds it before you publish.
- **A classified field of an event type is an `Exposed<..>`.** A plain `PiiString` or `Pii<T>` in an event type does not compile, so no event is published with `[REDACTED]` in the place of a value. A consumer hides the value with the schema.

## A schema that is written by hand

Add the keyword `x-cf-data-classification` to the field:

```json
{
  "type": "object",
  "properties": {
    "template": { "type": "string" },
    "sender": { "type": "string", "x-cf-data-classification": "pii" },
    "provider_response": {
      "x-cf-data-classification": { "class": "opaque", "pii": ["/user/email"] }
    }
  }
}
```

Check the file with `lint_schema`. It finds misspelled keywords and classes, marks in the wrong place, and every other keyword that starts with `x-cf-`:

```rust
use serde_json::json;
use toolkit_data_classification::lint_schema;

let schema = json!({
    "properties": { "sender": { "type": "string", "x-cf-data-clasification": "pii" } }
});

assert_eq!(
    lint_schema(&schema)[0].to_string(),
    "/properties/sender: unknown keyword `x-cf-data-clasification`, did you mean `x-cf-data-classification`?"
);
```

## Did I forget a field?

A field without a class is public, so nobody warns you if you forget one. Write a test that lists these fields. If somebody adds a field, the test fails, and they must think about its class:

```rust
use toolkit_data_classification::{Exposed, PiiString, SchemaClassification};

#[derive(serde::Serialize, schemars::JsonSchema)]
struct User {
    id: u32,
    email: Exposed<PiiString>,
}

let inspection = SchemaClassification::of::<User>().inspect("");

assert_eq!(inspection.unclassified, ["/id"]); // public on purpose
assert!(inspection.issues.is_empty());
```

This test only knows the fields that are in the schema. A field with `#[schemars(skip)]` is not in the schema, but it is still serialized. `Redacted` hides such a field. `Json(dto)` shows it. If the struct also has a flattened map, the schema allows any property, and `Redacted` shows the field too.

## Good to know

- **If a field has several classes, the strictest one wins.** The order is `public`, `pii`, `secret`. A derived type can hide a field of its base type, but can never make it visible. A field cannot make the class of its type weaker either.
- **A class on an object or a list also counts for everything inside it.**
- **A mark with a mistake counts as `secret`.** For example, `"PII"` instead of `"pii"` hides the field. An unknown keyword that starts with `x-cf-` does the same.
- **`#[schemars(with = "...")]` replaces the type of a field, and with it the class.** Write `with = "PiiString"` or `with = "Pii<u32>"`. `#[schemars(extend(...))]` with the keyword can also replace the class, so do not write the keyword yourself.
- **A default value is in the schema as plain text.** Do not give a personal or secret field a default with a real value. `lint_schema` finds it, also in the default of the object around the field. It does not check `examples`.
- **Two types in one Rust module must not have the same schema name**, for example through `#[serde(rename)]`. `schemars` then uses one schema for both, and the class of the other type is lost.
- **Flatten at most one map in a struct.** `schemars` keeps the value type of only one of them. If another one has personal values, they are visible.
- **Do not give a struct a field with the same name as a field of a flattened type.** `schemars` keeps only one of the two classes.
- **Do not put one hiding type into another**, such as `Pii<Email>` with `struct Email(PiiString)`. It can be neither read nor written, because both need `Serialize` of the inner type.
- **Do not mark a field with `#[serde(flatten)]`.** The mark gets lost, and the data is visible. Use the types for the fields of the inner struct. If the flattened type has a class itself, such as `Exposed<Pii<Contact>>`, `Redacted` hides the whole outer struct. A plain `Pii<Contact>` cannot be serialized, so it cannot be flattened either.
- **A value of another type than the schema says is hidden if a part of it has a class.** For example, `user` is an object with a `pii` field `email`, but the value is the text `"maria@example.com"`. This can happen with old data. If the schema also allows a text, the text is visible.
- **`Redacted` hides a value whose structure does not fit its schema, even without a class.** It compares the JSON type, the values of an `enum`, and the elements of a tuple. It is no validator: it does not check a `minimum`, a `pattern`, or a `format`. If the structure is different, the type keeps something out of the schema, for example a skipped variant of an enum, and nobody could classify it. It cannot find this in an enum that also has a variant with a `serde_json::Value`, because this variant allows everything. The `tag` of a struct (`#[serde(tag = "...")]` on a struct, not on an enum) is hidden, because `schemars` does not describe it.
- **A part that the schema forbids is hidden**, such as a third element in a list of two (`"items": false`). If the schema has alternatives (`anyOf`, `oneOf`), an undeclared property is hidden only if all of them forbid it.
- **`redact` hides the whole document and returns an error in two cases.** `RedactError::RootNotFound` means that the schema does not declare the root, for example `/dat` instead of `/data`: the call is wrong. `RedactError::TooManyPaths` means that the paths that it returns need more than 64 MiB. Only a document with extremely long keys, or with more than a million hidden values, reaches this limit. The document is safe to show in both cases, but do not ignore the error: it is not what the reader should get.
- **`inspect` and `lint_schema` stop at a schema that is too large for them.** `inspect` stops after 10,000 fields, or before what it builds needs more than 64 MiB. `lint_schema` has no limit for the number of fields: it stops when the locations of its issues need more than 64 MiB. This needs names of many kilobytes, or thousands of fields that each combine thousands of schemas. They report the issue `TooManyFields` with an empty location, and `inspect` says that the strictest class is `secret`. Do not take such a result for a complete one.
- **The time is not limited.** `inspect`, `lint_schema` and `redact` ask every schema node of an object for every name in it. A schema with thousands of names in an object that has thousands of branches, for example in an `allOf`, needs seconds. Limit the size of a schema and of a document that come from a source you do not trust.
- **Only values are hidden, not the names of fields.** In a schema that is written by hand, a class in `propertyNames` hides the whole object, and one in `contentSchema` the whole text. If the keys of a map are personal, put the whole map into `Pii`. `redact` returns the paths of the hidden values, and these paths contain the keys. Do not log them if the keys can be personal.
- **`Redacted` shows all of a `serde_json::Value`**, because its type has no schema. If you know the schema of the document, use `SchemaClassification`, see [API answers](#api-answers). If you do not, do not log the document.
- **In a list, a path in `opaque` applies to every element.** `/users/email` hides the email address of all users, `/users/0/email` only the one of the first user. `*` is not supported.
- **A wrong path in `opaque` is not found**, because no schema describes the value. Write a test with an example value.
- **Classification is one part of privacy.** It does not encrypt data, does not limit how long it is stored, and does not delete it.

## Checklist

- [ ] Every password, token, and key is a `SecretString` or a `Secret<T>`. Every personal field is a `PiiString` or a `Pii<T>`.
- [ ] Each mark (`classify::pii`, `classify::opaque`) has a reason, and its struct is logged and returned only through `Redacted`.
- [ ] Each `Exposed` has a reason, and an authorization check stands before it.
- [ ] No result of `.expose()` is in a log, an error, a metric label, or a URL.
- [ ] A test lists the fields without a class.
- [ ] A DTO with personal data is returned through `Redacted`, and each field that it can hide is an `Option`.
- [ ] No struct with an `Exposed` field is logged with `serde_json`: a log uses `{:?}` or `Redacted`.
