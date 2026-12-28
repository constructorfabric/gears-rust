# `SecretString`: ours and the one of `secrecy`

Notes for the review of [ADR 0008](../../../docs/adrs/toolkit/0008-toolkit-secret-and-pii-strings.md).
They compare `toolkit_data_classification::SecretString` with `secrecy::SecretString`
(version 0.10.3, the one in the workspace).

**Status of these notes.** The team agreed on this rule:

> Our `SecretString` repeats the logic of `secrecy`: a plain secret cannot be
> serialized, so the mistake is found by the compiler. On top of that it has what our
> use cases need.

The code of PR 6961 follows the rule now, for all four types: `SecretString`,
`Secret<T>`, `PiiString` and `Pii<T>`. The first version of the PR wrote
`[REDACTED]` when a plain value was serialized. The notes show this old behavior
where it explains a problem, and name it "the first version". Section 7 lists what
changed. Every output in these notes was produced by running the code.

Section 8 is about personal data: why a class `pii` is needed, why `SecretString`
cannot be used for it, and what the type `PiiString` adds.

## 1. Use cases: what we need

Each case has a real example in the workspace.

| # | Use case | Real example today |
|---|---|---|
| U1 | A secret in a config that is never written out | `ClientCredentialsConfig.client_secret` in `authn-resolver-sdk` |
| U2 | `${VAR}` in a config is replaced with the secret | The same struct, with `#[expand_vars]` |
| U3 | A config with a secret is written and read again, to merge or to store it | `DbConnConfig.dsn` and `.password` in `toolkit-db`, merged in `toolkit/src/bootstrap/oop.rs` |
| U4 | A secret is returned once in an API answer | `ServiceAccountCredentialsDto` in Account Management, `Session.share_token` in `chat-engine-sdk` |
| U5 | A secret is sent to another service | `WireSecret` in `authn-resolver-sdk` |
| U6 | The JSON Schema, the OpenAPI document and the GTS type say that the field is a secret | None. No schema in the workspace has this today |
| U7 | A log line and the text of an error never show the secret | All of the above |
| U8 | A mistake is found by the compiler, not in production | `format!("Bearer {token}")`, `a == b`, a forgotten decision to send the value |
| U9 | The value goes to a library that takes `secrecy::SecretString` | More than 40 crates use `secrecy` |

## 2. How `secrecy` behaves

`SecretString` is `SecretBox<str>`: a boxed text that is wiped from memory on drop.

| Operation | Result |
|---|---|
| Create | `SecretString::from("t-1")` |
| Read | `token.expose_secret()`, needs `use secrecy::ExposeSecret` |
| `{:?}` | `SecretBox<str>([REDACTED])` |
| `{}` | Does not compile |
| `==` | Does not compile |
| `Clone`, `Default` | Yes |
| `Deserialize` | Reads the text |
| `Serialize` | Does not compile. `SecretBox<T>` is `Serialize` only if `T` has the marker `SerializableSecret`, and nobody can add it to `str` |
| `JsonSchema`, OpenAPI schema | No. `schemars` and `utoipa` have no support for `secrecy` |

To serialize a field anyway, `secrecy` points to `#[serde(serialize_with = "...")]`
with a function that calls `expose_secret()`, or to `#[serde(skip_serializing)]`.

## 3. What is wrong with that, for our use cases

`secrecy` is right for U1, U8 and U9, and `toolkit-utils` adds U2. The problems are
in the other cases.

**U6. The schema cannot say `secret`.** The type and the trait `JsonSchema` both
belong to other crates, so no crate of ours can implement one for the other. A
struct with such a field does not compile with `#[derive(JsonSchema)]`. It cannot
be a GTS type, and Audit or a linter cannot learn the class of the field.

**U3, U4, U5. Every gear builds its own way to send the value.** The workspace has
three of them already:

- a `serialize_with` helper for an `Option` only (`toolkit-db`, `chat-engine-sdk`,
  `file-storage`);
- a conversion into a DTO with a plain `String` and a `Debug` written by hand
  (Account Management);
- a wrapper type with its own `Serialize` and `Debug` (`WireSecret` in
  `authn-resolver-sdk`).

None of them puts a class into the schema. GTS does not use `serialize_with` in a
type that is derived from another one, so the first way does not work for an
event, see case F11.

**U7. The error of `Deserialize` can show the value.** `secrecy` forwards the
error of `serde`. A password that is a number in a YAML file gives:

```text
invalid type: integer `123456`, expected a string
```

**U7. The redacted form is read as a value.** `"[REDACTED]"` is accepted as a
normal secret. If somebody stored or sent the redacted form of a struct, the real
password is replaced with this text and nobody sees an error.

## 4. How our `SecretString` behaves

| Operation | `secrecy` | Ours |
|---|---|---|
| Create | `SecretString::from("t-1")` | `SecretString::new("t-1")`, `.into()` |
| Read | `expose_secret()` | `expose()`, and `expose_secret()` from the trait of `secrecy` |
| Change in place | `expose_secret_mut()` | `expose_secret_mut()` from the trait of `secrecy` |
| `Default` | An empty secret | An empty secret |
| `{:?}` | `SecretBox<str>([REDACTED])` | `[REDACTED]` |
| `{}` | Does not compile | Does not compile |
| `==` | Does not compile | Does not compile |
| Take the value out as a `String` | No | No |
| Wiped on drop | Yes | Yes |
| `Serialize` of the plain type | **Does not compile** | **Does not compile**. The first version wrote `[REDACTED]` |
| `Serialize` of a field that must have the value | `serialize_with`, per gear | `Exposed<SecretString>` |
| `Deserialize` | Reads the text | Reads the text |
| Error of `Deserialize` | Can quote the value | `invalid secret: not a readable string (details withheld)` |
| Input `"[REDACTED]"` | Accepted as the value | Error: `it is the redacted form, not the value` |
| JSON Schema | None | `{"type": "string", "x-cf-data-classification": "secret"}` |
| OpenAPI | None | A string with the same class, feature `utoipa` |
| `${VAR}` in a config | Yes, in `toolkit-utils` | Yes, in `toolkit-utils`, also for `Exposed<SecretString>` |
| To and from `secrecy::SecretString` | | `From` in both directions |

## 5. Face to face

Each case shows the same task two times: first with `secrecy`, then with our type.
Each side has the code and what happens. All code was compiled and run for these
notes, so every output and every compiler error is real.

The result of a case is one of these:

- **Same**: both work, only the code looks different.
- **Both refuse**: both do not compile, and that is what we want.
- **`secrecy` fails**: it cannot do it, or does it wrong. No case is left where
  only our type fails. F8, F13 and F14 were such cases in the first version.

| # | Case | Result |
|---|---|---|
| F1 | Create, read, log | Same |
| F2 | Print with `{}`, compare with `==` | Both refuse |
| F3 | A config that is only read, with `${VAR}` | Same |
| F4 | A wrong value in the config | `secrecy` fails: the error shows the value |
| F5 | The redacted form comes back as input | `secrecy` fails: it accepts it |
| F6 | A struct with a JSON Schema | `secrecy` fails: no schema, or a schema without the class |
| F7 | A REST DTO with an OpenAPI schema | `secrecy` fails: the same |
| F8 | A plain secret in a struct that is serialized | Both refuse. The first version of ours lost the value |
| F9 | A config that is written and read again | Same, but only ours has the class |
| F10 | The same for a `Vec` | `secrecy` fails: a new function for each container |
| F11 | A secret in an event, a derived GTS type | `secrecy` fails: it does not compile |
| F12 | A library that takes `secrecy::SecretString` | Same, ours needs `.into()` |
| F13 | A field with `#[serde(default)]` | Same |
| F14 | Generic code over `secrecy::ExposeSecret` | Same |

In the examples, `SecretString` is the type that the first line of the block
imports.

### F1. Create, read, log

**With `secrecy`**

```rust
use secrecy::{ExposeSecret, SecretString};

let token = SecretString::from("t-1");
let header = format!("Bearer {}", token.expose_secret());
println!("{token:?}");
```

```text
SecretBox<str>([REDACTED])
```

**With our type**

```rust
use toolkit_data_classification::SecretString;

let token = SecretString::new("t-1");
let header = format!("Bearer {}", token.expose());
println!("{token:?}");
```

```text
[REDACTED]
```

**Result: same.** The name of the method and the text of `Debug` are different.
Both can be cloned, and both are wiped from memory on drop.

### F2. Print with `{}`, compare with `==`

**With `secrecy`**

```rust
use secrecy::SecretString;

fn header(token: &SecretString) -> String {
    format!("Bearer {token}")
}

fn same(a: &SecretString, b: &SecretString) -> bool {
    a == b
}
```

```text
error[E0277]: `SecretBox<str>` doesn't implement `std::fmt::Display`
error[E0369]: binary operation `==` cannot be applied to type `&SecretBox<str>`
```

**With our type**

```rust
use toolkit_data_classification::SecretString;

fn header(token: &SecretString) -> String {
    format!("Bearer {token}")
}

fn same(a: &SecretString, b: &SecretString) -> bool {
    a == b
}
```

```text
error[E0277]: `SecretString` doesn't implement `std::fmt::Display`
error[E0369]: binary operation `==` cannot be applied to type `&SecretString`
```

**Result: both refuse.** The compiler finds the two mistakes with either type.

### F3. A config that is only read, with `${VAR}`

The environment has `CLIENT_SECRET=s3cr3t`.

**With `secrecy`**

```rust
use secrecy::{ExposeSecret, SecretString};

#[derive(Debug, Deserialize, ExpandVars)]
struct Config {
    #[expand_vars]
    client_secret: SecretString,
}

let mut config: Config =
    serde_json::from_value(json!({ "client_secret": "${CLIENT_SECRET}" })).unwrap();
config.expand_vars().unwrap();
println!("{}", config.client_secret.expose_secret());
println!("{config:?}");
```

```text
s3cr3t
Config { client_secret: SecretBox<str>([REDACTED]) }
```

**With our type**

```rust
use toolkit_data_classification::SecretString;

#[derive(Debug, Deserialize, ExpandVars)]
struct Config {
    #[expand_vars]
    client_secret: SecretString,
}

let mut config: Config =
    serde_json::from_value(json!({ "client_secret": "${CLIENT_SECRET}" })).unwrap();
config.expand_vars().unwrap();
println!("{}", config.client_secret.expose());
println!("{config:?}");
```

```text
s3cr3t
Config { client_secret: [REDACTED] }
```

**Result: same.** The struct is the same, only the import is different.

### F4. A wrong value in the config

Somebody wrote the password as a number, not as a text: `client_secret: 123456`.
The service cannot read the config and writes the error to its log.

**With `secrecy`**

```rust
use secrecy::SecretString;

#[derive(Debug, Deserialize)]
struct Config {
    client_secret: SecretString,
}

let error = serde_json::from_value::<Config>(json!({ "client_secret": 123456 })).unwrap_err();
println!("{error}");
```

```text
invalid type: integer `123456`, expected a string
```

**With our type**

```rust
use toolkit_data_classification::SecretString;

#[derive(Debug, Deserialize)]
struct Config {
    client_secret: SecretString,
}

let error = serde_json::from_value::<Config>(json!({ "client_secret": 123456 })).unwrap_err();
println!("{error}");
```

```text
invalid secret: not a readable string (details withheld)
```

**Result: `secrecy` fails.** Both refuse the value, and that is correct. But with
`secrecy` the password `123456` is in the text of the error, so it is in the log.
With our type the error says only what is wrong.

### F5. The redacted form comes back as input

Somebody stored the redacted form of a config, and the service reads it again:
`{"client_secret": "[REDACTED]"}`.

**With `secrecy`**

```rust
use secrecy::{ExposeSecret, SecretString};

#[derive(Debug, Deserialize)]
struct Config {
    client_secret: SecretString,
}

let config: Config =
    serde_json::from_value(json!({ "client_secret": "[REDACTED]" })).unwrap();
println!("{}", config.client_secret.expose_secret());
```

```text
[REDACTED]
```

**With our type**

```rust
use toolkit_data_classification::SecretString;

#[derive(Debug, Deserialize)]
struct Config {
    client_secret: SecretString,
}

let error =
    serde_json::from_value::<Config>(json!({ "client_secret": "[REDACTED]" })).unwrap_err();
println!("{error}");
```

```text
invalid secret: it is the redacted form, not the value
```

**Result: `secrecy` fails.** It reads the config without an error. The service
starts with the password `[REDACTED]`, and the first sign is a refused login. With
our type the service does not start, and the error names the reason.

### F6. A struct with a JSON Schema

**With `secrecy`**

```rust
use secrecy::SecretString;

#[derive(Deserialize, JsonSchema)]
struct Settings {
    api_key: SecretString,
}
```

```text
error[E0277]: the trait bound `SecretBox<str>: JsonSchema` is not satisfied
```

It compiles only when the field says that the schema is the one of a `String`:

```rust
use secrecy::SecretString;

#[derive(Deserialize, JsonSchema)]
struct Settings {
    #[schemars(with = "String")]
    api_key: SecretString,
}

println!("{}", serde_json::to_string(&schema_for!(Settings)).unwrap());
```

```json
{ "properties": { "api_key": { "type": "string" } }, "required": ["api_key"] }
```

**With our type**

```rust
use toolkit_data_classification::SecretString;

#[derive(Deserialize, JsonSchema)]
struct Settings {
    api_key: SecretString,
}

println!("{}", serde_json::to_string(&schema_for!(Settings)).unwrap());
```

```json
{
  "properties": {
    "api_key": { "type": "string", "x-cf-data-classification": "secret" }
  },
  "required": ["api_key"]
}
```

**Result: `secrecy` fails.** Without the attribute there is no schema. With the
attribute the schema says that `api_key` is a normal text, so Audit and the linter
cannot know that it is a secret. With our type the schema has the class, and the
field needs no attribute.

### F7. A REST DTO with an OpenAPI schema

**With `secrecy`**

```rust
use secrecy::SecretString;

#[derive(ToSchema)]
struct CredentialsDto {
    client_secret: SecretString,
}
```

```text
error[E0277]: the trait bound `SecretBox<str>: ToSchema` is not satisfied
```

It compiles only with an attribute, as in F6:

```rust
use secrecy::SecretString;

#[derive(ToSchema)]
struct CredentialsDto {
    #[schema(value_type = String)]
    client_secret: SecretString,
}

println!("{}", serde_json::to_string(&CredentialsDto::schema()).unwrap());
```

```json
{ "properties": { "client_secret": { "type": "string" } }, "required": ["client_secret"] }
```

**With our type**

```rust
use toolkit_data_classification::{Exposed, SecretString};

#[derive(ToSchema)]
struct CredentialsDto {
    client_secret: Exposed<SecretString>,
}

println!("{}", serde_json::to_string(&CredentialsDto::schema()).unwrap());
```

```json
{
  "properties": {
    "client_secret": { "$ref": "#/components/schemas/Exposed_SecretString" }
  },
  "required": ["client_secret"]
}
```

The component `Exposed_SecretString` is:

```json
{ "type": "string", "x-cf-data-classification": "secret" }
```

**Result: `secrecy` fails**, in the same way as F6. This is why Account Management
copies the secret into a `String` field of its DTO and writes `Debug` by hand.

### F8. A plain secret in a struct that is serialized

The developer forgot to decide if the value must be sent.

**With `secrecy`**

```rust
use secrecy::SecretString;

#[derive(Serialize)]
struct TokenIssued {
    token: SecretString,
}
```

```text
error[E0277]: the trait bound `str: SerializableSecret` is not satisfied
```

**With our type**

```rust
use toolkit_data_classification::SecretString;

#[derive(Serialize)]
struct TokenIssued {
    token: SecretString,
}
```

```text
error[E0277]: the trait bound `SecretString: serde::Serialize` is not satisfied
```

The developer writes `Exposed<SecretString>` to send the value, or
`#[serde(skip_serializing)]` to leave the field out.

**With our type, in the first version of PR 6961**

The same code compiled, and this was the output:

```text
{"token":"[REDACTED]"}
```

**Result: both refuse.** With both types the developer must decide before the
code compiles. In the first version of our type the code compiled, the receiver
got a text that looks like a value, and the real token was lost. Nothing failed
where the mistake was. This is the problem that the review thread on ADR 0008
describes, and the reason for the rule.

### F9. A config that is written and read again

**With `secrecy`**

The gear writes a function that exposes the value, and names it on the field:

```rust
use secrecy::{ExposeSecret, SecretString};

fn expose_option<S: Serializer>(
    value: &Option<SecretString>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    value.as_ref().map(|secret| secret.expose_secret()).serialize(serializer)
}

#[derive(Debug, Serialize, Deserialize)]
struct DbConnConfig {
    #[serde(default, serialize_with = "expose_option")]
    password: Option<SecretString>,
}

let config: DbConnConfig = serde_json::from_value(json!({ "password": "p-1" })).unwrap();
println!("{}", serde_json::to_string(&config).unwrap());
println!("{config:?}");
```

```text
{"password":"p-1"}
DbConnConfig { password: Some(SecretBox<str>([REDACTED])) }
```

**With our type**

The type of the field says that the value is sent:

```rust
use toolkit_data_classification::{Exposed, SecretString};

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct DbConnConfig {
    #[serde(default)]
    password: Option<Exposed<SecretString>>,
}

let config: DbConnConfig = serde_json::from_value(json!({ "password": "p-1" })).unwrap();
println!("{}", serde_json::to_string(&config).unwrap());
println!("{config:?}");
println!("{}", serde_json::to_string(&schema_for!(DbConnConfig)).unwrap());
```

```text
{"password":"p-1"}
DbConnConfig { password: Some([REDACTED]) }
{"properties":{"password":{"type":["string","null"],"default":null,"x-cf-data-classification":"secret"}}}
```

**Result: same** for the JSON and for the log. Two differences stay. With
`secrecy` each gear has its own function: the workspace has three ways already,
see section 3. And only our type gives a schema, with the class.

### F10. The same for a `Vec`

**With `secrecy`**

The function of F9 is for an `Option` only:

```rust
use secrecy::SecretString;

#[derive(Serialize)]
struct Replicas {
    #[serde(serialize_with = "expose_option")]
    passwords: Vec<SecretString>,
}
```

```text
error[E0308]: mismatched types: expected `&Option<SecretBox<str>>`, found `&Vec<SecretBox<str>>`
```

**With our type**

```rust
use toolkit_data_classification::{Exposed, SecretString};

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct Replicas {
    passwords: Vec<Exposed<SecretString>>,
}

let replicas: Replicas =
    serde_json::from_value(json!({ "passwords": ["p-1", "p-2"] })).unwrap();
println!("{}", serde_json::to_string(&replicas).unwrap());
println!("{replicas:?}");
println!("{}", serde_json::to_string(&schema_for!(Replicas)).unwrap());
```

```text
{"passwords":["p-1","p-2"]}
Replicas { passwords: [[REDACTED], [REDACTED]] }
{"properties":{"passwords":{"type":"array","items":{"type":"string","x-cf-data-classification":"secret"}}}}
```

**Result: `secrecy` fails** until somebody writes one more function for a `Vec`,
then for a `HashMap`, then for a struct inside an `Option`. With our type the same
`Exposed<SecretString>` works in every container.

### F11. A secret in an event, a derived GTS type

The event must carry the token to its consumer. Both examples use this base type:

```rust
#[gts_type_schema_template(
    dir_path = "schemas",
    type_id = gts_id!("test.cf.cmp.event.v1~"),
    description = "Envelope",
    properties = "id,data",
    base = true,
    gts_abstract = true
)]
pub struct EnvelopeV1<P> {
    pub id: GtsInstanceId,
    pub data: P,
}
```

**With `secrecy`**

The field has the two attributes that made F6 and F9 work:

```rust
use secrecy::{ExposeSecret, SecretString};

fn expose<S: Serializer>(value: &SecretString, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(value.expose_secret())
}

#[gts_type_schema_template(
    dir_path = "schemas",
    base = EnvelopeV1,
    type_id = gts_id!("test.cf.cmp.event.v1~test.cf.cmp.issued.v1~"),
    description = "A token was issued",
    properties = "team,token"
)]
pub struct IssuedV1 {
    pub team: String,
    #[serde(serialize_with = "expose")]
    #[schemars(with = "String")]
    pub token: SecretString,
}
```

```text
error[E0277]: the trait bound `str: SerializableSecret` is not satisfied
```

**With our type**

```rust
use toolkit_data_classification::{Exposed, SecretString};

#[gts_type_schema_template(
    dir_path = "schemas",
    base = EnvelopeV1,
    type_id = gts_id!("test.cf.cmp.event.v1~test.cf.cmp.issued.v1~"),
    description = "A token was issued",
    properties = "team,token"
)]
pub struct IssuedV1 {
    pub team: String,
    pub token: Exposed<SecretString>,
}

let event = EnvelopeV1 {
    id: GtsInstanceId::new("test.cf.cmp.event.v1~test.cf.cmp.issued.v1~", "a.b.c.d.v1"),
    data: IssuedV1 { team: "support".to_owned(), token: "t-1".into() },
};
println!("{}", serde_json::to_string(&event).unwrap());
```

```text
{"id":"test.cf.cmp.event.v1~test.cf.cmp.issued.v1~a.b.c.d.v1","data":{"team":"support","token":"t-1"}}
```

In the GTS schema of the type, `token` is:

```json
{ "type": "string", "x-cf-data-classification": "secret" }
```

**Result: `secrecy` fails.** The error is the one of F8: GTS does not use
`serialize_with` in a derived type, so the compiler asks for `Serialize` of the
field itself. A `secrecy::SecretString` cannot be a field of such an event. The
gear needs a wrapper type of its own, as `WireSecret` in `authn-resolver-sdk`.
`Exposed<SecretString>` is that wrapper, written one time for all gears.

### F12. A library that takes `secrecy::SecretString`

A library has this function:

```rust
fn connect(password: &secrecy::SecretString) { /* ... */ }
```

**With `secrecy`**

```rust
let password = secrecy::SecretString::from("p-1");
connect(&password);
```

It compiles.

**With our type**

```rust
let password = toolkit_data_classification::SecretString::new("p-1");
connect(&password);
```

```text
error[E0308]: mismatched types: expected `&SecretBox<str>`, found `&SecretString`
```

With a conversion it compiles:

```rust
connect(&password.clone().into());
```

**Result: same, but ours needs a conversion.** For a borrowed value this is one
more copy of the secret in memory. Both copies are wiped on drop.

### F13. A field with `#[serde(default)]`

The field can be absent in the config.

**With `secrecy`**

```rust
use secrecy::{ExposeSecret, SecretString};

#[derive(Debug, Deserialize)]
struct Config {
    #[serde(default)]
    client_secret: SecretString,
}

let config: Config = serde_json::from_value(json!({})).unwrap();
println!("{}", config.client_secret.expose_secret().len());
```

```text
0
```

**With our type**

```rust
use toolkit_data_classification::SecretString;

#[derive(Debug, Deserialize)]
struct Config {
    #[serde(default)]
    client_secret: SecretString,
}

let config: Config = serde_json::from_value(json!({})).unwrap();
println!("{}", config.client_secret.expose().len());
```

```text
0
```

**Result: same.** Our type has a `Default`, an empty secret, as `secrecy` has. The
first version had none, and the code failed with
`the trait bound SecretString: Default is not satisfied`. `Option<SecretString>`
often says better what the developer wants, but code that moves from `secrecy`
must not break.

### F14. Generic code over `secrecy::ExposeSecret`

Some code takes any secret that `secrecy` knows:

```rust
fn length(secret: &impl secrecy::ExposeSecret<str>) -> usize {
    secret.expose_secret().len()
}
```

**With `secrecy`**

```rust
let token = secrecy::SecretString::from("t-1");
length(&token);
```

It compiles.

**With our type**

```rust
let token = toolkit_data_classification::SecretString::new("t-1");
println!("{}", length(&token));
```

```text
3
```

**Result: same.** Our type implements `secrecy::ExposeSecret<str>` and
`ExposeSecretMut<str>`. So `expose_secret()` works on both types, and code that
moves from `secrecy` to our type changes only the import. The first version did
not implement the traits, and the call failed with
`the trait bound SecretString: ExposeSecret<str> is not satisfied`.

### What the cases show

- **Keeping a secret safe in the code** (F1, F2, F3): no difference.
- **What `secrecy` cannot do** (F6, F7, F11): put the class into a schema, and be
  a field of an event. The attribute that makes F6 and F7 compile also removes the
  information.
- **What `secrecy` does wrong for us** (F4, F5): the error text and the redacted
  form as input.
- **What `secrecy` leaves to each gear** (F9, F10): how to send the value.
- **Where `secrecy` was better than our first version** (F8, F13, F14): our type
  now does the same. F8 is the rule of these notes. It is the most important one,
  because a lost value is worse than a compile error.

## 6. Is our type better?

For keeping a secret in memory: **no**. Both wipe it on drop, both hide it in
`Debug`, both have no `Display` and no `==`. `secrecy` is the type that other
libraries know.

For our use cases: **yes, in five points**.

1. **The class is in the schema** (U6). `secrecy` can never have this.
2. **One way to send the value**, `Exposed<SecretString>`, in place of three ways
   that the gears wrote themselves (U3, U4, U5). It works for `Option`, `Vec` and a
   GTS type, and the schema keeps the class, so Audit can still hide the field.
3. **The error of `Deserialize` never has the value** (U7).
4. **The redacted form is refused as input** (U7).
5. **One crate has the rule for secrets and for personal data**, so `PiiString`,
   `Redacted` and the linter work with it.

What it costs:

- A second type with the name `SecretString`. A call to a library that takes the
  type of `secrecy` needs `.into()`.
- A struct with a plain `SecretString` cannot be given to `Redacted`, be a
  response DTO, or be the payload of an event. The field must be an `Exposed<..>`
  or be skipped. Such a struct can still be logged with `{:?}`.
- A struct with an `Exposed` field shows the value if somebody serializes it
  without `Redacted`, for example into a structured log. See P3 in section 8.
- The OpenAPI schema of `Secret<T>` uses a hidden trait of `utoipa`.

## 7. What changed in PR 6961 to follow the rule

- `Serialize` was removed from the plain `SecretString`, `Secret<T>`, `PiiString`
  and `Pii<T>`. `Exposed<..>` of them still has it.
- The documentation of each of the four types has a `compile_fail` example that
  serializes a plain value. The tests that expected `[REDACTED]` from a plain
  value now use `Exposed<..>` or `#[serde(skip_serializing)]`.
- `SecretString` got a `Default` and the traits `ExposeSecret` and
  `ExposeSecretMut` of `secrecy`. It lost `into_inner()`, because `secrecy` has no
  way to take the value out as a `String` that is not wiped. `PiiString` keeps
  `into_inner()`.
- `ExpandVars` is implemented for `Exposed<T>`, so that a config can be expanded,
  written, and read again (U3). A test does all three steps.
- The example DTO has `Option<Exposed<PiiString>>`, and a test validates the
  answer for both readers against the OpenAPI schema of the DTO.
- The two tests of Event Broker that published an event with `[REDACTED]` are
  gone, because such an event type does not compile.
- The errors of `users-info` do not hold the email address.
- ADR 0008, ADR 0007 and the guide `17_data_classification.md` describe the rule.

What is still different from `secrecy`:

| `secrecy` | Ours | Note |
|---|---|---|
| `SecretSlice<T>` | `Secret<Vec<T>>` | The same use, another name |
| `SecretBox<T>` | `Secret<T>` | Ours has a class and a schema |
| `Debug` prints `SecretBox<str>([REDACTED])` | `Debug` prints `[REDACTED]` | |
| `Deserialize` forwards the error of serde | Ours never quotes the value | F4 |
| Reads `"[REDACTED]"` as a value | Ours refuses it | F5 |
| `SerializableSecret` marks a type that may be written | `Exposed<..>` marks a field that is written | Ours works per field, and for `Option`, `Vec` and GTS types |

## 8. Personal data: why a class `pii`, and why a type `PiiString`

`secrecy` has nothing for personal data. So this section does not compare with
`secrecy`. It answers three questions:

1. Do we need a class `pii` at all? **Yes.** Without it, a gear that shows the
   data of another gear cannot hide personal data. See 8.2.
2. Can we use `SecretString` for personal data? **No.** The class `secret` hides
   the value from the readers who must see it. See 8.3.
3. Do we need the type `PiiString`, or is a mark on a `String` enough? The mark is
   enough to hide the value from a reader. The type adds protection in the code,
   and the class in OpenAPI. See 8.4.

### 8.1 Five ways to hold an email

One struct has an id, an email and an API key. The API key is always an
`Exposed<SecretString>`. The email is held in five ways:

```rust
#[derive(Debug, Serialize, JsonSchema)]
struct Account {
    id: u32,
    email: /* see the table */,
    api_key: Exposed<SecretString>,
}

let account = Account { id: 1, email: "maria@example.com".into(), api_key: "k-123".into() };
println!("{}", Redacted::new(&account));                               // no rights
println!("{}", Redacted::new(&account).visible_to(DataClass::Pii));    // may see personal data
println!("{}", Redacted::new(&account).visible_to(DataClass::Secret)); // may see secrets
println!("{account:?}");                                               // a log line
```

This is what each reader gets. All of it is real output.

| # | The type of `email` | No rights | May see personal data | May see secrets | `{:?}` |
|---|---|---|---|---|---|
| 1 | `String`, no class | **Sees the email** | Sees the email | Sees the email and the key | **Prints the email** |
| 2 | `Exposed<SecretString>` | Hidden | **Hidden** | Sees the email and the key | Hidden |
| 3 | `Exposed<SecretString>` with the mark `classify::pii` | Hidden | **Hidden** | Sees the email and the key | Hidden |
| 4 | `String` with the mark `classify::pii` | Hidden | Sees the email | Sees the email and the key | **Prints the email** |
| 5 | `Exposed<PiiString>` | Hidden | Sees the email | Sees the email and the key | Hidden |

Only ways 4 and 5 show the email to the right readers. Only way 5 also hides it
in a log. The next three parts explain the rows.

### 8.2 Why we need a class `pii`

Way 1 is a system without a class for personal data:

```text
no rights:              {"api_key":"[REDACTED]","email":"maria@example.com","id":1}
may see personal data:  {"api_key":"[REDACTED]","email":"maria@example.com","id":1}
{:?}:                   Account { id: 1, email: "maria@example.com", api_key: [REDACTED] }
```

Every reader of the object sees the email. Is that a problem? It depends on who
shows the data:

| Who shows the data | Without a class `pii` | Is it a problem |
|---|---|---|
| The gear that owns it, for example users-info or Account Management | The handler knows which fields are personal and hides them by hand | No |
| Settings Service | It has its own class `pii` as a text, its own `mask()`, and its own variant in the audit | No, but it had to build all of it alone |
| Audit, a consumer of the Event Broker, the history of Serverless Runtime | They get the payloads of many gears. They do not know what a field means | **Yes** |

The last row is the reason. Audit stores an event of Account Management, with
`email`, `tenant_id` and `status` side by side. An auditor without the right must
see the event, but not the email. Without a class on the field, Audit has three
ways, and all are wrong:

- **Show everything.** Every reader of the trail sees the email.
- **Hide the whole payload.** The trail says nothing.
- **Handle the email as a secret.** Then nobody can read it, see 8.3.

Settings Service shows that the need is real. It has this code today, written by
hand, for the whole value of a setting:

```rust
// gears/settings-service/settings-service/src/api/rest/setting_dto.rs
match data_classification {
    "secret" => (Value::String(MASK_TOKEN.to_owned()), true),
    "pii" if !may_read_pii => (Value::String(MASK_TOKEN.to_owned()), true),
    _ => (value.clone(), false),
}
```

A secret is hidden from everybody. Personal data is hidden from a caller who may
not read it. The same gear has the same two rules in two more places:

- **Its audit** (`audit/mod.rs`) has the variants `Clear(value)`, `Pii(value)` and
  `Masked`. A personal value is recorded and hidden when it is read. A secret is
  not recorded at all: `Masked` has no payload.
- **Its search** (`setting_handlers.rs`) matches a text inside a personal value
  only for a caller who may read it, and never inside a secret.

[ADR 0007](../../../docs/adrs/toolkit/0007-toolkit-data-classification.md) lists
the gears that need the same and do not have it: Audit, Event Broker, Serverless
Runtime, Chat Engine, File Storage. The class `pii` in the schema of a field gives
all of them one rule, in place of one `mask()` in each gear.

### 8.3 Why `SecretString` cannot hold personal data

Way 2 gives the email the type of a secret:

```text
no rights:              {"api_key":"[REDACTED]","email":"[REDACTED]","id":1}
may see personal data:  {"api_key":"[REDACTED]","email":"[REDACTED]","id":1}
may see secrets:        {"api_key":"k-123","email":"maria@example.com","id":1}
```

The support engineer who may see personal data does not see the email. To show it,
the gear must give this reader the right to see secrets, and then the reader also
sees the API key. With one class, two readers cannot be told apart.

A mark cannot repair it. Way 3 adds `#[schemars(transform = classify::pii)]` to
the field, and the schema of the field is still:

```json
{ "type": "string", "x-cf-data-classification": "secret" }
```

The strictest class wins. This is on purpose: a mark must never make a secret
visible. So the output of way 3 is the same as the one of way 2.

Three more things break, because a secret and personal data have different rules:

| | A secret | Personal data | With `SecretString` for an email |
|---|---|---|---|
| Is it stored in the audit trail | Never, only its mask | Yes, and hidden when it is read | The old email is lost. Nobody can answer "what was changed" |
| `==` | Does not compile | Needed for a lookup | A check "did the email change" does not compile |
| Export and erasure of the data of a person | Not a part of it | A part of it | The email looks like a password, so no rule can select it |

The workspace has both kinds of comparison today:

- **Personal data, with `==`.** users-info checks if the email changed, and then
  looks it up: `new_email != &current.email` in `domain/service/users.rs`.
- **Secrets, in constant time.** Five places call `constant_time_eq`: the internal
  token of File Storage, `WireSecret::same_as` and the service credentials in
  `authn-resolver-sdk`, the static AuthN plugin, and `shared_secret.rs` in
  `toolkit-security`.

With `secrecy::SecretString` it is worse: the field has no class, so Audit takes
the email for a public value.

### 8.4 Why a type `PiiString`, and not only the mark

Way 4 is a `String` with the mark. For every reader it gives the same as way 5:

```text
no rights:              {"api_key":"[REDACTED]","email":"[REDACTED]","id":1}
may see personal data:  {"api_key":"[REDACTED]","email":"maria@example.com","id":1}
```

So Audit, `Redacted` and the linter need only the mark. The type adds four things
that the mark cannot give.

**1. `{:?}` hides the value.**

```text
way 4, String with the mark:  Account { id: 1, email: "maria@example.com", api_key: [REDACTED] }
way 5, Exposed<PiiString>:    Account { id: 1, email: [REDACTED], api_key: [REDACTED] }
```

Real structs with this risk: `IdpUser` in `account-management-sdk` and
`UserCreateRequestDto` in Account Management derive `Debug`, and they hold
`email`, `first_name` and `last_name` as a `String`. A log line with `?user`
prints all of them.

**2. `{}` does not compile, so the value cannot get into the text of an error.**
Before PR 6961, users-info had these two lines:

```rust
#[error("User with email '{email}' already exists")]
EmailAlreadyExists { email: String },

UserResourceError::already_exists(format!("Email '{email}' is already in use"))
```

The email was in the log and in the answer of the API. With `email: PiiString`
neither line compiles:

```text
error[E0599]: the method `as_display` exists for reference `&PiiString`, but its trait bounds were not satisfied
error[E0277]: `PiiString` doesn't implement `std::fmt::Display`
```

**3. The class is in OpenAPI.** A mark is in the JSON Schema only:

```rust
#[derive(ToSchema, JsonSchema)]
struct User {
    #[schemars(transform = classify::pii)]
    email: String,
}
```

```text
JSON Schema:  "email": { "type": "string", "x-cf-data-classification": "pii" }
OpenAPI:      "email": { "type": "string" }
```

With `email: Exposed<PiiString>` the OpenAPI document has the class:

```text
OpenAPI:      "email": { "$ref": "#/components/schemas/Exposed_PiiString" }
component:    { "type": "string", "x-cf-data-classification": "pii" }
```

`utoipa` has no attribute for it: `#[schema(extensions(...))]` on a field is
refused with `unexpected attribute: extensions`.

**4. Nobody can forget the attribute.** The class comes from the type. The error
of `Deserialize` also never has the value, as for `SecretString` in F4.

What speaks against the type:

- No gear uses it yet. The mark is what Audit needs first.
- A reader of the field must call `.expose()`. For a public SDK type such as
  `IdpUser` this is a breaking change.

**Conclusion.** The class `pii` is necessary. The mark is the smallest way to set
it, and it is enough to hide a value from a reader. `PiiString` is for new code
that also wants the protection that `SecretString` gives a secret: no personal
data in a log or in an error by accident.

### 8.5 How `PiiString` differs from `SecretString`

`Pii<T>` and `Secret<T>` follow their text types.

| | `SecretString`, `Secret<T>` | `PiiString`, `Pii<T>` |
|---|---|---|
| What it is | A password, a token, a key | An email address, a name, a phone number, a date of birth |
| Class in the schema | `secret` | `pii` |
| Who reads the value | One system that uses it. Never a person | People: the person, support staff, an auditor |
| Does the value travel | Seldom: a config, one answer | Almost always: a database, an event, an answer of an API |
| Who decides if it is shown | The developer, in the code | The rights of the reader, at run time |
| The normal type of a field | Plain `SecretString` | `Exposed<PiiString>` |
| `==` | Does not compile: its duration tells how much of a guess is right | Compiles: a lookup needs it |
| Wiped on drop | Yes. `Secret<T>` needs `T: Zeroize` | `PiiString` yes, `Pii<T>` no |
| `Copy` | No | `Pii<T>` yes, if `T` is `Copy` |
| `into_inner()` | No | Yes |
| `Default`, and the traits `ExposeSecret` and `ExposeSecretMut` of `secrecy` | `SecretString` yes | No |
| To and from `secrecy::SecretString` | Yes | No |
| Another crate that does it | `secrecy` | None |

The row "Who decides if it is shown" is the important one. For a secret the
compiler can decide: the code sends the value or it does not. For personal data it
cannot, because the answer depends on the reader. So for personal data the type
can do two things only: stop an accident in the code, and make the developer say
how the field travels. To hide the value from a reader is the work of `Redacted`
and of the schema.

What is the same for both:

- `{:?}` writes `[REDACTED]`.
- `{}` does not compile.
- A plain value cannot be serialized, see 8.6.
- `Exposed<T>` sends the value, and the schema keeps the class.
- `Deserialize` refuses the text `[REDACTED]`, and its error never has the value.
- `${VAR}` in a config is expanded.

### 8.6 A plain `PiiString` in a struct that is serialized

For `SecretString` the team decided: it does not compile. For `PiiString` there
were three options.

| | Option | What `Serialize` of a plain `PiiString` does |
|---|---|---|
| A | The first version of PR 6961 | Writes `[REDACTED]` |
| B | The rule of the secrets | Does not compile. The field is `Exposed<PiiString>`, or it is skipped |
| C | The value travels by default | Writes the real value. No `Exposed` for personal data |

**The decision is option B**, for all four types. The four cases below show why.
The output of option A is real: it comes from the first version of the PR. The
output of `Exposed<PiiString>` is real too. Option C was never implemented.

| # | Case | A: `[REDACTED]` | B: does not compile | C: real value |
|---|---|---|---|---|
| P1 | An event, `Exposed` was forgotten | The value is lost, and the producer gets success | The compiler finds it | The value is sent |
| P2 | An answer for a reader with rights | The reader gets `[REDACTED]` | The compiler finds it | The reader gets the value |
| P3 | A struct is serialized into a log | Hidden | The value is in the log | The value is in the log |
| P4 | A number, `Pii<u16>` | A text where the schema says `integer` | The compiler finds it | The number is sent |

### P1. An event, `Exposed` was forgotten

This is the case of MikeFalcon77's comment on ADR 0008, and of the test
`an_event_with_a_hidden_text_is_delivered_but_a_typed_consumer_refuses_it` of the
Event Broker.

**Plain `PiiString`, option A**

```rust
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct Called {
    phone: PiiString,
}

let sent = serde_json::to_string(&Called { phone: "+49 30 1".into() }).unwrap();
println!("{sent}");
println!("{}", serde_json::from_str::<Called>(&sent).unwrap_err());
```

```text
{"phone":"[REDACTED]"}
invalid personal data: it is the redacted form, not the value at line 1 column 22
```

**`Exposed<PiiString>`**

```rust
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct Called {
    phone: Exposed<PiiString>,
}

let sent = serde_json::to_string(&Called { phone: "+49 30 1".into() }).unwrap();
println!("{sent}");
let received: Called = serde_json::from_str(&sent).unwrap();
println!("{}", received.phone.expose());
println!("{received:?}");
```

```text
{"phone":"+49 30 1"}
+49 30 1
Called { phone: [REDACTED] }
```

**Result.** With option A the producer gets success, and the consumer gets an
error. Then the phone number is gone, and a retry cannot bring it back. With
option B the first struct does not compile, so the developer writes the second
one. With option C the first struct sends the number.

### P2. An answer for a reader with rights

A support engineer may see personal data, so the handler uses
`visible_to(DataClass::Pii)`.

**Plain `PiiString`, option A**

```rust
#[derive(Debug, Serialize, JsonSchema)]
struct User {
    id: u32,
    email: PiiString,
}

let user = User { id: 1, email: "maria@example.com".into() };
println!("{}", Redacted::new(&user));
println!("{}", Redacted::new(&user).visible_to(DataClass::Pii));
```

```text
{"email":"[REDACTED]","id":1}
{"email":"[REDACTED]","id":1}
```

**`Exposed<PiiString>`**

```rust
#[derive(Debug, Serialize, JsonSchema)]
struct User {
    id: u32,
    email: Exposed<PiiString>,
}

let user = User { id: 1, email: "maria@example.com".into() };
println!("{}", Redacted::new(&user));
println!("{}", Redacted::new(&user).mask(Value::Null));
println!("{}", Redacted::new(&user).visible_to(DataClass::Pii));
```

```text
{"email":"[REDACTED]","id":1}
{"email":null,"id":1}
{"email":"maria@example.com","id":1}
```

**Result.** With option A the reader with rights gets `[REDACTED]`: the value is
lost before `Redacted` sees it, and no error says so. With option B the first
struct does not compile. With option C it works without `Exposed`.

### P3. A struct is serialized into a log

The developer writes the struct into a log with `serde_json::to_string`, without
`Redacted`. `User` is the struct of P2.

**Plain `PiiString`, option A**

```rust
let user = User { id: 1, email: PiiString::new("maria@example.com") };
println!("{}", serde_json::to_string(&user).unwrap());
println!("{user:?}");
```

```text
{"id":1,"email":"[REDACTED]"}
User { id: 1, email: [REDACTED] }
```

**`Exposed<PiiString>`**

```rust
let user = User { id: 1, email: "maria@example.com".into() }; // `Exposed<PiiString>`
println!("{}", serde_json::to_string(&user).unwrap());
println!("{user:?}");
println!("{}", Redacted::new(&user));
```

```text
{"id":1,"email":"maria@example.com"}
User { id: 1, email: [REDACTED] }
{"email":"[REDACTED]","id":1}
```

**Result.** This is the one case where option A is better: the plain type hides
the value in every serializer. With options B and C the address is in the log,
if the developer forgets `Redacted`. `{:?}` hides it with every option. The risk
is not new: every struct of P2 that works has it today.

### P4. A number, `Pii<u16>`

**Plain `Pii<u16>`, option A**

```rust
#[derive(Serialize, JsonSchema)]
struct Born {
    birth_year: Pii<u16>,
}

println!("{}", serde_json::to_string(&Born { birth_year: 1990.into() }).unwrap());
```

```text
{"birth_year":"[REDACTED]"}
```

The schema of the same field says:

```json
{ "type": "integer", "x-cf-data-classification": "pii" }
```

**`Exposed<Pii<u16>>`**

```rust
#[derive(Serialize, JsonSchema)]
struct Born {
    birth_year: Exposed<Pii<u16>>,
}

let born = Born { birth_year: 1990.into() };
println!("{}", serde_json::to_string(&born).unwrap());
println!("{}", Redacted::new(&born).mask(Value::Null));
```

```text
{"birth_year":1990}
{"birth_year":null}
```

**Result.** With option A the document does not match its own schema: a text
stands where the schema says `integer`. A client with a typed model cannot read
it. The Event Broker refused such an event. The first version of the PR had the
test `an_event_with_a_hidden_number_is_refused` for it. The test is gone, because
with option B such an event type does not compile. With options B and C the number is
sent, and `Redacted` hides it as `null` for a reader without rights.

### 8.7 Why option B

**The same rule for all four types.** A plain `SecretString`, `Secret<T>`,
`PiiString` or `Pii<T>` cannot be serialized. A field that must have the value is
`Exposed<...>`. `Redacted` and the schema hide it from a reader.

Why:

- Option A helps in P3 only. In P1, P2 and P4 it loses the value or breaks the
  schema, and nothing fails where the mistake is.
- The first version of PR 6961 did not use option A itself. It had 47 fields with
  `Exposed<PiiString>` or `Exposed<Pii<...>>`. The plain fields were in tests, the
  README, the guide and the ADRs only. No gear had one.
- P1 is answered by the compiler, without a change in the Event Broker.
- One sentence is the whole rule: a classified value is serialized through
  `Exposed` only.

Why not option C: `PiiString` and `SecretString` would then do the opposite in
`Serialize`, and nothing in the type of a field would show that the struct sends
real personal data.

What option B costs:

- More to write: a DTO with many personal fields has `Exposed<PiiString>` in each
  one.
- P3: a struct that is serialized without `Redacted` shows the value. The rule for
  a log is: use `{:?}` or `Redacted`.
