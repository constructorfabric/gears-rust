# ToolKit Data Classification

Says which fields of a type are personal or secret, and hides their values in logs, errors, and API answers. It works with every type that has a JSON Schema: normal Rust structs and GTS types.

- `SecretString` and `PiiString` are texts, `Secret<T>` and `Pii<T>` are values of any other type. They hide themselves wherever they are printed, and a struct with such a field cannot be serialized by accident: it does not compile.
- `Exposed` writes the plain value of one field on purpose. The class stays in the schema, so a reader still sees only what they may see.
- `classify::{public, pii, opaque}` marks a field whose type cannot hide itself. A mark alone does not hide anything, so it is the last resort.
- `Redacted` prints and serializes a value and shows only what the reader may see.
- `SchemaClassification` does the same for a JSON document with a schema, and lists the fields without a class.
- `lint_schema` finds mistakes in a schema that is written by hand.

```rust
use toolkit_data_classification::{Exposed, Pii, PiiString, Redacted, SecretString};

#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
struct User {
    birth_year: Exposed<Pii<u16>>,
    email: Exposed<PiiString>,
    id: u32,
    password: Exposed<SecretString>,
}

let user = User { birth_year: 1990.into(), email: "maria@example.com".into(), id: 1, password: "p-123".into() };

assert_eq!(
    Redacted::new(&user).to_string(),
    r#"{"birth_year":"[REDACTED]","email":"[REDACTED]","id":1,"password":"[REDACTED]"}"#
);
assert_eq!(
    format!("{user:?}"),
    "User { birth_year: [REDACTED], email: [REDACTED], id: 1, password: [REDACTED] }"
);
```

**Guide:** [Data classification](../../docs/toolkit_unified_system/17_data_classification.md). Read it before you use the crate: it says what happens to a value in each place.

**Design:** [ADR toolkit/0007](../../docs/adrs/toolkit/0007-toolkit-data-classification.md), [ADR toolkit/0008](../../docs/adrs/toolkit/0008-toolkit-secret-and-pii-strings.md). [Comparison with `secrecy`](docs/secret-string-vs-secrecy.md): why the crate has its own `SecretString`, why a class `pii` is needed, and what `PiiString` adds.

## License

Licensed under Apache-2.0.
