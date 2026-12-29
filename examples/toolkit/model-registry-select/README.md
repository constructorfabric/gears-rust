# Typed `$select` on Model Registry

A consumer that needs an ID and a name declares a struct with those two fields
and gets a `Page` of it, from the local SDK client or over REST:

```rust
#[derive(Projection)]
#[projection(of = ModelFields)]
struct ModelSummary {
    id: Uuid,
    name: String,
}

let page = client.list_models_as::<ModelSummary>(&ctx, &query).await?;
```

- `src/lib.rs`: `ModelFields`, the map from the public JSON fields to
  `ModelEntryV1`, and `ModelListExt`, the extension method.
- `src/remote.rs`: `RemoteModels`, the REST side. It sends
  `$select=id,name` and decodes only those fields.
- `tests/select.rs`: the gear's own router and service behind a local, a
  fixed-endpoint and a directory-resolving client.

Unknown field names and wrong types do not compile. A `$select` already in the
query is refused before the call. A selected field missing from the response is
an error, except where the map says `none_when_omitted`.

The example depends on the Model Registry SDK and changes nothing in it. The
caller picks the local or the remote client itself; ClientHub does not yet.

```bash
cargo test -p model-registry-select
```
