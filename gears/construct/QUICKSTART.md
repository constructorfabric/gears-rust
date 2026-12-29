# Construct - Quickstart

Record intake for connectors and the profile read for applications and agents. A connector sends one record per request for one tenant; Construct checks it against its GTS type and answers at once with received, repeat or refused. A received record is handed to background processing in the same transaction that keeps its identity: the planner turns it into a plan, the sensitive-data checks and Admission decide what of it is stored, and the profile writer stores it in graph storage. An application or agent then reads the subject's profile by category.

**Processing runs only with a processing identity and a model configured, and with `processing.run_without_sensitive_data_checks: true`,** since no sensitive-data check exists yet and every value Admission lets through is stored. Without all three, a record that passes the checks is answered `202`, its identity is kept, and a content-free drop event is logged; nothing from the record is processed. A resend of the same record is a repeat. Without a processing identity, the profile read answers `501`, which a caller does not retry.

**Features:**
- One authenticated route, `POST /construct/v1/records?tenant=<tenant id>`, with one permission check (`gts.cf.connectors.core.record.v1~` / `send`) for the named tenant
- The record is checked against its GTS type and every type it derives from, through the types registry. The connector record types ship in the SDK, and the gear publishes them to the types registry before it starts
- A repeat of a received record identity (tenant, connector, provenance, version) changes nothing; the identity is kept only once processing took the record
- Records are refused when the connector is off, or when personalization is off or an erasure is under way for the record's subject
- Errors are RFC 9457 Problem responses
- The gear supplies its migrations to the runtime, which runs them on boot
- `GET /construct/v1/subjects/{subject_id}/profile`: the subject's facts by category, for a caller the platform grants the permission to read profiles (`gts.cf.construct.subject.profile.v1~` / `read`), in the caller's tenant or the one named in `tenant`. A category the caller may not read is not listed
- An in-process client, `ConstructClientV1::submit_record` and `read_profile`, runs the same operations
- The gear needs graph storage in its host
- `GET /construct/v1/subjects/{subject_id}/facts`, `GET` and `DELETE …/facts/{fact_id}`: the subject's own facts, paged (`limit` up to 200, `cursor`, `$filter`, `$orderby`), one fact, and its soft delete; owner only, another subject answers `404`
- `GET /construct/v1/subjects/{subject_id}/export`: all of a subject's data in the caller's tenant as a JSON attachment, for the data protection officer
- `POST` and `GET /construct/v1/subjects/{subject_id}/review-requests`: the subject flags one of its facts as incorrect (`{fact_id, comment}`) and lists its requests; a fact under an open request is not served to applications and agents, and no record or agent changes it
- `GET /construct/v1/admin/review-requests` and `POST …/admin/review-requests/{request_id}/resolution`: a reviewer lists the tenant's open requests and resolves one as `rejected` (with a `reason`), `deleted`, or `corrected` (with `property` and `value`); a correction needs `processing.run_without_sensitive_data_checks`, like record processing
- `GET` and `POST /construct/v1/admin/subjects/{subject_id}/facts`, `PUT` and `DELETE …/facts/{fact_id}`: a tenant administrator reads a subject's facts and adds (`{property, value}`, and `links`: `[{kind, to}]` from the new fact to facts the subject holds, such as `belongs_to` from a ticket to a product), edits (`{property, value}`, the fact's own property) or deletes one; an edit or a delete of a fact under review closes its request; an add and an edit need `processing.run_without_sensitive_data_checks`, like a correction
- `POST /construct/v1/subjects/{subject_id}/erasure`: the subject erases everything Construct holds about it; `202` with personalization off and `erasure_in_progress`, which `GET …/settings` shows false once the erasure is done. Graph storage keeps tombstones until it ships a hard delete
- Facts, review requests and record identities older than a tenant's retention period (`retention`, default: kept until deleted) are not served and are removed by a job on the cluster leader
- A tenant the platform's tenant resolver marks deleted is removed by the same job: its rows in Construct's tables go, and graph storage's tenant offboarding removes its graph
- Construct declares its permissions as GTS permission instances: send records, read profiles, manage facts, read or change one's own personalization settings, read, delete or flag one's own facts, erase one's own data, resolve review requests, and export a subject's data. The tenant grants each in its policy engine

Full API documentation: <http://127.0.0.1:8087/cf/docs>

The example server uses the gateway prefix `/cf`. This comes from `gears.api-gateway.config.prefix_path` and is configurable.

## Run it locally

The gear is in this repository under `gears/construct`. The example server links it with its graph storage and the single-user plugins, and `config/quickstart.yaml` already holds their configuration.

1. Construct needs graph storage, which needs PostgreSQL 16 or later with the `vector` extension (pgvector 0.8 or later). Start one in Docker:

   ```bash
   docker run -d --name graph-storage-pg -e POSTGRES_PASSWORD=graph -e POSTGRES_DB=graph_storage -p 5432:5432 pgvector/pgvector:pg17
   ```

2. Start the server:

   ```bash
   make run GEAR=construct
   ```

   The first build compiles the whole workspace and takes a while.

The config sets up `pg_graph` under `database.servers`, a `graph-storage` section with `embedding_provider: fake`, and a `construct` section, so the DSN above is the one the gear reads. The `fake` provider needs no model files. Its vectors rank nothing, which is fine here: Construct reads and writes facts by key and does not search by vector.

The log shows `Applying migration gear="construct"` for `initial_001`, `m002_subject_settings`, `m003_record_ids`, `m004_record_ids_key_only` and `m005_review_requests`, after graph storage's own migrations. The types registry is part of every example server, so the record types are there.

## Configuration

```yaml
gears:
  construct:
    database:
      server: "sqlite_users"
      file: "construct.db"
    config:
      personalization_default: true  # personalization for a new subject while no settings service answers (default: true)
      connectors_off: []             # connectors that are off, by the subject id (a UUID) of their login (default: none)
      processing_identity: "22222222-0000-4000-8000-000000000001"  # Construct's service account for graph storage (default: none)
      model:                         # the planner's model, an OAGW upstream (default: none, records are dropped)
        upstream_alias: "llm"
        model: "gpt-4.1"
        timeout: 60s
      processing:                    # all optional
        queue_capacity: 256
        workers: 4
        max_rounds: 8
        max_tokens: 50000
        max_reruns: 2
        run_without_sensitive_data_checks: false  # true to process while no sensitive-data check exists
      admission:                     # all optional; the same rules for every tenant
        confidence_floor: 0.6
        max_steps: 100
        max_value_chars: 1000
        # trusted_connectors: [...]  # connector identities as UUIDs; absent: every connector is trusted
        # entity_kinds: [...]        # absent: every entity kind is allowed
      profile_category_check: per_category   # required with processing_identity; one_call only for a policy plugin that answers with category constraints
      retention: {}                  # all optional; empty: data is kept until it is deleted
        # default_days: 365          # the retention period of every tenant not listed
        # tenants: { "<tenant id>": 30 }  # a tenant's own period, in days
      deletion:                      # all optional
        job_interval_secs: 300       # how often the cluster leader runs the marked erasures
        retention_interval_secs: 3600  # how often the cluster leader removes what is past the retention periods
```

Erasures that stopped, retention and tenant exit run on the cluster leader, elected through the platform cluster gear with the cluster profile `construct` (linearizable). `config/quickstart.yaml` and `config/e2e-local.yaml` bind it with the standalone provider. A deployment without that profile runs none of them and says so in a warning, and resolves no election, so the host's readiness does not wait for the profile; an erasure is still marked at once, so the profile read serves nothing about the subject, but one that stopped is not finished.

The model is called through OAGW, so a server with a `model` needs OAGW too: in the example server, add `oagw` to the features: `make run GEAR=construct GEAR_SERVER_EXTRA_FEATURES_construct=oagw`. Without it every model call fails as unavailable (`no OAGW client in ClientHub`), and no record is processed.

An unknown key, a value in `connectors_off`, `processing_identity` or `trusted_connectors` that is not a UUID, a zero queue capacity, worker count, model round count or token count in `processing` (zero reruns is allowed), a queue capacity above 100000, more than 256 workers, more than 10 reruns, more than 64 model rounds, more than 1000000 tokens per record, a model call timeout under 1 second or above 600 seconds, the nil UUID as `processing_identity`, a processing identity without `profile_category_check` or `profile_category_check` without a processing identity, an entity kind that is not a node kind of the profile schema (`person`, `project`, `commitment` and the rest), a confidence floor outside 0 to 1, a step cap outside 1 to 10000, a value cap outside 1 to 100000, a model upstream alias that is not 1 to 63 letters, digits, `-` or `_`, starting with a letter or digit, a model name that is not 1 to 128 printable characters with no space, a retention period outside 1 to 36500 days, a tenant in `retention.tenants` that is not a UUID, or a job or retention interval outside 10 to 86400 seconds stops the gear from starting. The processing identity needs graph storage's read, write, delete and type registration permissions, and the settings read, in every tenant; to remove a deleted tenant, it also needs graph storage's `tenant_offboard` on `gts.cf.core.graph.tenant.v1~` for that tenant, and the host needs a tenant resolver.

## Examples

The example config runs with authentication off: every request gets the default caller, and the static AuthZ plugin allows every tenant. In a real host the route needs a connector's platform bearer token, a request without one is refused with `401`, and the platform must authorize the connector for the named tenant, or the answer is `403`.

### Send a record

```bash
curl -s -X POST "http://127.0.0.1:8087/cf/construct/v1/records?tenant=00000000-df51-5b42-9538-d2b56b7ee953" \
  -H "Content-Type: application/json" \
  -d '{"type":"gts.cf.connectors.core.record.v1~cf.construct.chat.message.v1~","provenance":"chat_engine/thread-42/msg-7","version":"2026-09-10T09:13:00Z","observed_at":"2026-09-10T09:13:05Z","subject_id":"5d1f2c3a-8b4e-4c6d-9a1b-2c3d4e5f6a7b","payload":{"source":"chat_engine","message_id":"msg-7","thread_id":"thread-42","role":"user","text":"Which of these two papers contradict each other?"}}'
```

Response `202`:

```json
{"outcome":"received"}
```

The log shows the drop event, without the record's content:

```text
record dropped event="record_dropped" tenant_id=00000000-df51-5b42-9538-d2b56b7ee953 subject_id=5d1f2c3a-8b4e-4c6d-9a1b-2c3d4e5f6a7b connector=11111111-6a88-4768-9dfc-6bcd5187d9ed record_key=ec8d74b4e17e2460d53844da5611d8930e4cd83f8152997413b3c973059be4ad record_type=gts.cf.connectors.core.record.v1~cf.construct.chat.message.v1~ stage="planner" reason="no_planner"
```

The same request again answers `200`, and no second drop event is written:

```json
{"outcome":"repeat"}
```

### Errors

All errors are `application/problem+json`. A refused record is `422`; its field violation names the place in the record (a JSON pointer, or `(record)` for the record as a whole), the broken rule and a reason code, and `resource_name` names the record's type.

| Request | Status |
|---|---|
| The record breaks its type, for example `"role":"system"` | `422`, reason `SCHEMA_VIOLATION` |
| The record names a type the types registry does not know | `422`, reason `UNKNOWN_TYPE` |
| The record carries an `id` | `422`, reason `ID_IN_PUSH` |
| The connector is listed in `connectors_off` | `422`, reason `CONNECTOR_OFF` |
| Personalization is off, or an erasure is under way, for the subject | `422`, reason `PERSONALIZATION_OFF` or `ERASURE_IN_PROGRESS` |
| The record was observed before the tenant's retention period began | `422`, reason `PAST_RETENTION` |
| No `tenant` query parameter, or not a UUID | `400`, reason `invalid_query_string` |
| A body that is not valid JSON | `400` |
| No `Content-Type: application/json` header | `415` |
| The connector has no permission for the tenant | `403`, reason `ACCESS_DENIED` |
| The types registry, the settings service or the policy service does not answer | `503` |

The same record with `"role":"system"` answers `422`:

```json
{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~","title":"Invalid Argument","status":422,"detail":"Request validation failed","instance":"/construct/v1/records","context":{"field_violations":[{"field":"/payload/role","description":"enum","reason":"SCHEMA_VIOLATION"}],"resource_type":"gts.cf.connectors.core.record.v1~","resource_name":"gts.cf.connectors.core.record.v1~cf.construct.chat.message.v1~"}}
```

### Read a profile

The static AuthZ plugin of this example does not check who may name a tenant: any caller reads the profiles of the tenant it names in `tenant`. A real host needs a policy plugin that authorizes the caller for that tenant.

```bash
curl -s "http://127.0.0.1:8087/cf/construct/v1/subjects/5d1f2c3a-8b4e-4c6d-9a1b-2c3d4e5f6a7b/profile?tenant=00000000-df51-5b42-9538-d2b56b7ee953"
```

Response `200`, once a record was processed:

```json
{"subject_id":"5d1f2c3a-8b4e-4c6d-9a1b-2c3d4e5f6a7b","categories":[{"entity_kind":"skill","facts":[{"fact_id":"construct:00000000-df51-5b42-9538-d2b56b7ee953:0b7c...","property":"skills","value":{"name":"Rust"},"origin":{"kind":"connector"},"stored_at":"2026-09-10T09:13:07Z","produced_at":"2026-09-10T09:13:05Z"}]}]}
```

A subject without facts answers `{"subject_id":"…","categories":[]}`; a subject the caller may not act for answers `404`.

## Troubleshooting

| Issue | Solution |
|-------|----------|
| The gear does not start | Check that the config has no unknown key and that every entry in `connectors_off` is a UUID. |
| A received record changes nothing | Without `processing_identity`, `model` and `processing.run_without_sensitive_data_checks: true`, every received record is dropped, with a drop event in the log and a start-up warning naming what is missing. With them, look for a drop event naming the stage and the reason. |
| The profile read answers `501` | No `processing_identity` is configured. |
| The profile read answers `503` | Graph storage, the settings service or the policy service cannot answer. |
| `404` on `/cf/construct/...` | The example server was started without `--features construct`. |
| Every record is `UNKNOWN_TYPE` | The record's `type` is not one of the registered connector record types; the SDK registers the base and five derived types. |
