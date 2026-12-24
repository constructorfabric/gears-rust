# Transactions in users-info

[Gear initialization](users-info/src/gear.rs) converts the provider supplied by
`GearCtx` once. The [services](users-info/src/domain/service/mod.rs) share it
and use `DomainError` for both database failures and business rules.

```rust
type DbProvider = AsyncDBProvider<DomainError>;
let db = Arc::new(DbProvider::from(ctx.db_required()?));
```

[User creation and updates](users-info/src/domain/service/users.rs) resolve
authorization before opening a transaction. An update first looks up the
tenant ID for the policy decision. Inside the transaction it reads the latest
user under the authorized scope and rejects a change of tenant.

The async closure borrows the repository, scope and new user so each attempt
uses the same ID and input. This excerpt shows the email check and write.

```rust
self.db
    .transaction_with_retry(TxConfig::serializable(), async |tx| {
        if self.repo.email_in_use(tx, &user.email).await? {
            return Err(DomainError::email_already_exists(user.email.clone()));
        }
        self.repo.create(tx, &scope, &user).await
    })
    .await?;
```

The [repository](users-info/src/infra/storage/users_sea_repo.rs) checks IDs
and emails across tenants and returns only a conflict flag. The email index
covers `(tenant_id, email)`. To enforce the global rule, all writers must
perform the same check and write in a serializable transaction.

[`DomainError`](users-info/src/domain/error.rs) preserves the underlying
`DbError` and delegates `HasRetrySource` to it. This lets the provider retry
contention in a fresh transaction, including failures from scoped queries.
Validation failures and access denials stop immediately. After the retry
budget is exhausted the caller receives the last error.

Each repository call in the closure uses `tx` because the task-local guard
rejects `conn()` there. The service sends notifications and publishes events
after commit. A domain error rolls back the transaction.

## Explicit read-only and read-write transactions

Pass either configuration to `transaction_with_config` or `transaction_with_retry`.

```rust
use toolkit_db::secure::TxConfig;

let read_only = TxConfig::read_only();
let read_write = TxConfig::read_write();
```

Both helpers keep the database's default isolation level. To request
read-write access with serializable isolation, combine the two settings.

```rust
use toolkit_db::secure::{TxAccessMode, TxConfig};

let serializable_write = TxConfig {
    access_mode: Some(TxAccessMode::ReadWrite),
    ..TxConfig::serializable()
};
```

`TxConfig::serializable()` sets isolation and leaves `access_mode: None`,
which uses the database default. `Some(TxAccessMode::ReadWrite)` explicitly
requests write access. SQLite uses the mode to choose how a transaction
begins and does not enforce a ban on writes for `ReadOnly`.

The [SQLite tests](users-info/src/domain/service/tests_tenant_scoping.rs)
use a read-only transaction to verify that a rolled-back insert left no row.

```rust
let persisted = provider
    .transaction_with_config(read_only, async |tx| {
        repo.get(tx, &scope, user_id).await
    })
    .await?;
assert!(persisted.is_none());
```

## Optional SQLite write locking

SQLite defaults to `deferred`. If concurrent writes contend, merge this
SQLite-only setting into the existing gear configuration.

```yaml
gears:
  users-info:
    database:
      params:
        transaction_mode: "immediate"
```

With `immediate`, create and update request the write lock at `BEGIN IMMEDIATE`,
before checking uniqueness. They can wait up to `busy_timeout` for another
writer. `TxConfig::read_only()` still starts a deferred transaction.
