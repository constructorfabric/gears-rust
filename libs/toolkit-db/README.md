# ToolKit DB

Database abstractions for Gears / ToolKit with optional SeaORM integration.

## Overview

The `cf-gears-toolkit-db` crate provides:

- Typed database configuration / connection options
- SQLx backend support (SQLite / Postgres / MySQL via features)
- SeaORM integration
- Secure-by-default ORM wrapper (see `secure` gear)
- Per-gear migration runner (see `migration_runner` gear)
- `Db::max_connections()`, the size of the connection pool, for a gear that has to
  leave connections to its other work
- `paginate_odata_typed`, an `OData` page query that keeps the type of a database
  error, for a gear that tells an outage from a refused statement
- `DbTx::set_lock_timeout()`, a limit for the wait for locks in one transaction, for
  a gear whose transactions queue for the same row
- `DbTx::set_statement_timeout()`, a limit for the statements of one transaction, for
  a gear that gives a transaction up after some time: the server ends the statement,
  and the connection comes back. It does not hold for the work of a COMMIT

## Features

- `pg`, `mysql`, `sqlite`: enable SQLx backends

## Security Model

Gears cannot access raw database connections. All database operations go through
the `SecureConn` API which enforces tenant isolation at compile time. Migrations
are provided as definitions and executed by the runtime with a privileged connection.

## License

Licensed under Apache-2.0.
