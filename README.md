# firebirust-fb5

Firebird driver for Rust, for Firebird 3.0 to 5.0. It speaks the wire protocol directly: there is no client library to
install, on Windows or Linux.

This is a fork of [firebirust](https://github.com/nakagami/firebirust) with support for the types and protocols of Firebird
4 and 5, a new async version and a long list of fixes and performance improvements.

## Features

- Wire protocol versions 13 to 19 (Firebird 3.0 to 5.0.3+), negotiated automatically
- Synchronous and async/await API, the same for queries and transactions; the async one works on any runtime (tokio,
  async-std, smol or none)
- Connection pool for both
- `query_each`: results of any size with the memory of a single batch of rows
- `execute_many`: many rows in one call, through the native batch of Firebird 4+
- BLOBs of up to about 64 KB delivered together with the row (Firebird 5.0.3+)
- Firebird 4+ types: INT128, DECFLOAT, TIME and TIMESTAMP WITH TIME ZONE
- Isolation levels including Read Consistency (Firebird 4+), lock timeout and read-only transactions
- Encrypted connections (ChaCha and Arc4), SRP authentication and wire compression (zlib)
- Connection and socket timeouts
- `POST_EVENT` notifications
- Schema export as SQL

## Supported Firebird Versions

| Server | Protocol | What it adds |
|--------|----------|--------------|
| Firebird 3.0 | 13 to 15 | everything not listed below |
| Firebird 4.0 | 16 and 17 | native batch in `execute_many`, INT128, DECFLOAT, time zones, Read Consistency |
| Firebird 5.0 | 18 | the same as 4.0 |
| Firebird 5.0.3 and later | 19 | BLOBs of up to about 64 KB arrive with the row |

The tests run on a real Firebird 5.0.4, from Windows and from Linux. Those that read every data type and every BLOB size are
repeated in each protocol, from 13 to 19. Firebird 3.0 and 4.0 servers themselves are not part of the tests. Firebird 2.5 and
earlier are not supported.

## What Changed Since 0.6.0

Version 0.6.0 of this fork is from January 2026. The complete list is in [HISTORY.md](HISTORY.md).

### Performance

Median in ms, on Firebird 5.0.4 over a network with about 3.5 ms of round trip, December 2026. Both versions read and wrote
exactly the same data.

| Test | 0.6.0 | 0.7.0 |
|------|---:|---:|
| Read 1,000 small BLOBs | 7107 | **55** |
| Write 10 BLOBs of 1 MB and read them back | 8465 | **1537** |
| Write 10 BLOBs of 1 MB | 2237 | **718** |
| Insert 20,000 rows (0.6.0: `EXECUTE BLOCK` by hand; now: `execute_many`) | 1434 | **559** |
| 5 joins, 72,132 rows | 1443 | **582** |
| 2 joins, 60,778 rows | 1193 | **492** |
| Open 10 connections | 376 | **333** |
| 300 short queries with 5 joins, reusing the statement | 1161 | 1157 |
| 8 connections, 529,046 rows | 2597 | **2311** |
| The same: processor time | 3969 | **727** |
| Peak memory of the whole run (now with `query_each`) | 348 MB | **22 MB** |
| 100 BLOBs of 40 KB, each one with its own commit | **2285** | 2448 |
| 100 queries outside a transaction, preparing each one | **783** | 1501 |

The last two are slower because of a fix: 0.6.0 kept a transaction open for as long as the connection lived, which hides what
others commit and prevents the server from cleaning old record versions. Now each command outside a transaction starts and
ends its own. For a series of small queries, use `conn.transaction()`: inside it the time is the same as before (775 against
777 ms in the last test).

Large results are faster mainly because the driver now asks for 1000 rows at a time instead of 400 (`fetch_size`, see
[URL Parameters](#url-parameters)).

### Fixes

Data:
- INT128 with decimals and DECFLOAT are exact, or an error when they do not fit; they came back as another value or stopped
  the program.
- `BINARY`, `VARBINARY` and `GEN_UUID()` come back as the same bytes; a conversion to text changed them.
- A BLOB that could not be read is an error; it came back empty.
- `TIMESTAMP WITH TIME ZONE` works as a parameter.
- `SELECT ... FOR UPDATE`, `RETURNING` and `EXECUTE PROCEDURE` with output columns return their rows.
- `rowcount` reports the real number of rows changed; it was always 0.
- An error in the middle of a result has the message of the server; it was "request synchronization error".

Transactions:
- Nothing inside an explicit transaction commits by itself.
- An idle connection no longer keeps a transaction open.
- After a commit refused by the server the work is rolled back, instead of going into the next commit.

Connection:
- Unexpected data from the network, a refused login or an error code the driver does not know are errors, never a panic.
- After a network failure the connection reports `is_broken()`, refuses new commands and does not return to the pool.
- The pool never goes over `max_size`, and a connection that fails to open does not take up a place.
- `connect_timeout` and `socket_timeout` put a limit on a server that does not answer.
- Dropping an async operation halfway no longer corrupts the connection.

### Upgrading from 0.6.0

- The package is now called `firebirust-fb5`: in your `Cargo.toml`, the dependency line `firebirust = { ... }` becomes
  `firebirust-fb5 = { ... }`. The code does not change: it is still `use firebirust::...`.
- The default transaction is Read Committed. It used to be a snapshot opened with the connection: use
  `conn.hold_snapshot()` if several queries have to see the same instant.
- Work inside `conn.transaction()` needs `trans.commit()`.
- A number that does not fit the requested type is an error; it used to be cut.
- A text parameter over 65,535 bytes is refused. To store more than that in a BLOB, pass it as `&[u8]`.
- `BINARY` and `VARBINARY` columns arrive as `CellValue::BlobBinary`.
- `async-std` is no longer a dependency. If your program relied on it, add it to your own `Cargo.toml`.

## Installation

Needs Rust 1.88 or newer. Add to your `Cargo.toml`:

```toml
[dependencies]
firebirust-fb5 = { git = "https://github.com/joroberto/firebirust-fb5" }
```

In the code the name is `firebirust`, as in the examples below.

To always build with the same version of the driver, add `rev = "<commit>"`.

## Connecting

```rust
use firebirust::Connection;

let mut conn = Connection::connect(
    "firebird://SYSDBA:masterkey@localhost/path/to/database.fdb"
)?;
```

The format is `firebird://user:password@host:port/database?option=value&option=value`.

- The port is optional (3050).
- `host/name` is an alias; `host/folder/file.fdb` is the path `/folder/file.fdb`; `host/C:/folder/file.fdb` is a Windows path.
- Special characters in the user name or password go percent-encoded (`@` is `%40`).
- `Connection::create_database` takes the same address and creates the database.
- Text always travels as UTF-8.

### URL Parameters

| Parameter | Default | Description |
|-----------|---------|-------------|
| `role` | none | SQL role |
| `timezone` | the server's | Session time zone (Firebird 4+) |
| `wire_crypt` | `true` | Encrypt the connection |
| `auth_plugin_name` | `Srp256` | Authentication: `Srp256` or `Srp` |
| `compress` | `false` | Compress the connection (zlib) |
| `connect_timeout` | none | Seconds to open the TCP connection, for each address of the host |
| `socket_timeout` | none | Seconds without any data before the connection is given up and becomes `is_broken()` |
| `fetch_size` | `1000` | Rows requested in each round trip, 1 to 1000 |
| `max_protocol` | `19` | Newest protocol to offer, 13 to 19 |
| `page_size` | `4096` | Page size, only for `create_database` |

- After answering, the server reads one more batch of `fetch_size` rows on its own. A smaller value helps when you read only
  the first rows of a query that is slow for each row. SQL that locks rows (`WITH LOCK`) or advances a sequence (`GEN_ID`,
  `NEXT VALUE FOR`) never asks for more than 400 rows, so that it does not run too far ahead of the rows you have received.
  The driver only sees the text of the query: for a view, a function or a selectable procedure with such an effect, choose a
  smaller `fetch_size` if you stop reading halfway.
- `socket_timeout` also counts while the server works on a query that has not returned anything yet: choose a value above
  your slowest one.
- `compress=true` helps with large results and BLOBs over slow connections.

## Executing SQL

```rust
conn.execute_batch(
    r#"
    CREATE TABLE users (
        id INTEGER NOT NULL PRIMARY KEY,
        name VARCHAR(100) NOT NULL,
        email VARCHAR(255),
        created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
    )
    "#,
)?;

conn.execute(
    "INSERT INTO users (id, name, email) VALUES (?, ?, ?)",
    (1, "John Doe", "john@example.com"),
)?;
```

Parameters can be numbers, `bool`, dates, `Decimal`, `&str`, `String`, `&[u8]`, `Vec<u8>`, references to any of them,
and `Option` (`None` is NULL). With more than 16 of them, or a list built at run time, pass `&[Param]` or
`&[&dyn ToSqlParam]`.

To know how many rows were changed, prepare the statement:

```rust
let mut stmt = conn.prepare("UPDATE users SET name = ? WHERE id = ?")?;
stmt.execute(("Jane Doe", 1))?;
println!("{:?}", stmt.affected_rows()); // Some(1); None when the server did not say
```

### Query and Fetch Results

```rust
let mut stmt = conn.prepare("SELECT id, name, email FROM users WHERE id = ?")?;
for row in stmt.query((1,))? {
    let id: i32 = row.get(0)?;
    let name: String = row.get(1)?;
    let email: Option<String> = row.get(2)?; // NULL is None
    println!("User {}: {} {:?}", id, name, email);
}
```

A prepared statement can be executed many times, and that is faster than preparing it again for each query.

### Query Map

```rust
#[derive(Debug)]
struct User {
    id: i32,
    name: String,
    email: Option<String>,
}

let mut stmt = conn.prepare("SELECT id, name, email FROM users")?;
let users = stmt.query_map((), |row| {
    Ok(User {
        id: row.get(0)?,
        name: row.get(1)?,
        email: row.get(2)?,
    })
})?;

for user in users {
    println!("{:?}", user?);
}
```

### Large results: `query_each`

`query` keeps every row in memory. `query_each` hands the rows to a function one at a time and keeps only one batch
(`fetch_size`), whatever the size of the result:

```rust
use std::ops::ControlFlow;

let mut total = 0i64;
let end = conn.prepare("SELECT AMOUNT FROM SALES")?.query_each((), |row| {
    total += row.get::<i64>(0)?;
    Ok(ControlFlow::Continue(()))      // Break(()) stops reading
})?;
println!("{} rows, read to the end: {}", end.rows, end.finished);
```

- With autocommit, reaching the end or stopping commits; an error (from the server or from the function) or a panic
  rolls back. An explicit transaction, a held snapshot, pending work and `prepare_no_autocommit` are left as they are.
- If the server fails halfway, the rows received before the error are delivered and then the error is returned.
- The server may have advanced past the last delivered row: the rest of the current batch AND one more batch. It only
  matters when reading a row has an effect (`GEN_ID`, a procedure that writes). To lock row by row use
  `FOR UPDATE WITH LOCK`.

### Many rows at once: `execute_many`

```rust
let rows = [(1, "one"), (2, "two"), (3, "three")];
let summary = conn.prepare("INSERT INTO T (ID, NAME) VALUES (?, ?)")?.execute_many(rows)?;
println!("{:?}", summary.affected);   // [Some(1), Some(1), Some(1)]
```

- Accepts INSERT, UPDATE, DELETE and EXECUTE PROCEDURE without output columns. From Firebird 4 on the rows travel
  together (native batch); otherwise, or when a value does not fit (a text or BLOB over 32,765 bytes, a column that mixes
  types), they go one at a time, with the same result.
- With autocommit it is all or nothing: one commit at the end, or everything rolled back. It is refused when the
  connection has uncommitted work from other statements. In your own transaction, you commit or roll back.
- It stops at the first refused row. `BatchError` tells the `phase`, the `row` (`None` when the server does not say it, as
  for a text that is not a number in a numeric column), the counts of the rows before it, which
  rows may or may not have run (`unknown`) and what happened to the `transaction`: `RolledBack` (safe to repeat),
  `LeftToCaller` or `Unknown` (the connection was lost: check the database before repeating).
- Rows are tuples of up to 16 values, or `&[Param]` with any number of them. They are all converted in memory before the
  first one is sent: for millions, call it in parts inside a transaction.

## Transactions

### Autocommit (Default)

Each statement executed on the connection commits by itself:

```rust
conn.execute("INSERT INTO users (id, name) VALUES (?, ?)", (2, "Mary"))?;
conn.execute("UPDATE users SET name = ? WHERE id = ?", ("Jane", 1))?;
// already committed
```

### Explicit Transaction

For operations that must happen together or not at all:

```rust
let mut trans = conn.transaction()?;

trans.execute("INSERT INTO users (id, name) VALUES (?, ?)", (3, "John"))?;
trans.execute("INSERT INTO users (id, name) VALUES (?, ?)", (4, "Jane"))?;

trans.commit()?; // or trans.rollback()?
```

A transaction dropped without `commit` is rolled back.

### Several Executions, One Commit

`prepare_no_autocommit` leaves the work pending until `conn.commit()`:

```rust
let mut stmt = conn.prepare_no_autocommit("INSERT INTO logs (id, msg) VALUES (?, ?)")?;
for i in 0..100 {
    stmt.execute((i, format!("Message {}", i)))?;
}
drop(stmt);
conn.commit()?;
```

To insert many rows, `execute_many` is much faster: it does not wait for the server at every row.

### Isolation Levels

```rust
use firebirust::{IsolationLevel, LockWait, TransactionOptions};

let options = TransactionOptions::new()
    .isolation_level(IsolationLevel::Snapshot)
    .lock_wait(LockWait::Timeout(5)); // seconds; also Wait (default) and NoWait
let mut trans = conn.transaction_with_options(options)?;
trans.execute("UPDATE accounts SET balance = balance - 100 WHERE id = 1", ())?;
trans.commit()?;
```

| Level | Description |
|-------|-------------|
| `ReadCommitted` | Read Committed, reading the last committed version (default of `TransactionOptions`) |
| `ReadCommittedNoRecVersion` | Read Committed that waits for uncommitted changes; used by `conn.transaction()` |
| `ReadCommittedReadOnly` | Read Committed read-only |
| `Snapshot` | Snapshot isolation (concurrency) |
| `SnapshotReadOnly` | Snapshot read-only |
| `Serializable` | Serializable isolation (consistency) |
| `ReadConsistency` | Read Consistency (Firebird 4+ only) |

From Firebird 4 on, with the default configuration of the server, the first two behave as `ReadConsistency`.

`conn.hold_snapshot()` makes every query of the connection see the same instant of the database, read-only, until `commit`
or `rollback`. It is meant for copying several tables from a database in use.

## Connection Pooling

```rust
use firebirust::{ConnectionPool, PoolOptions};

let options = PoolOptions::new()
    .max_size(10)
    .connection_lifetime(3600) // seconds; 0 = no limit
    .validate(true)            // test the connection before handing it over
    .acquire_timeout(30);      // seconds waiting for a free connection
let pool = ConnectionPool::new("firebird://SYSDBA:masterkey@localhost/database.fdb", options)?;

let mut conn = pool.get()?;
conn.execute("INSERT INTO logs (id, msg) VALUES (?, ?)", (1000, "Hello"))?;
// the connection goes back to the pool when dropped
```

Whatever was left open in a returned connection is rolled back before anyone else gets it.

## Async/Await

```rust
use firebirust::ConnectionAsync;

async fn example() -> Result<(), Box<dyn std::error::Error>> {
    let mut conn = ConnectionAsync::connect(
        "firebird://SYSDBA:masterkey@localhost/database.fdb"
    ).await?;

    conn.execute("INSERT INTO test (id) VALUES (?)", (1,)).await?; // autocommit

    let mut stmt = conn.prepare("SELECT id FROM test WHERE id > ?").await?;
    for row in stmt.query((0,)).await? {
        println!("{}", row.get::<i32>(0)?);
    }
    drop(stmt);

    let mut trans = conn.transaction().await?;
    trans.execute("DELETE FROM test WHERE id = ?", (1,)).await?;
    trans.commit().await?;
    drop(trans);

    conn.close().await?; // optional: waits for the server to confirm
    Ok(())
}
```

`ConnectionAsync`, `StatementAsync` and `TransactionAsync` have the same methods as the synchronous ones, including
`query_each` and `execute_many`, and run the same code. Each connection has one thread of its own that talks to the
server; the thread of the runtime never touches the network. No runtime is required: tokio, async-std, smol and a
hand-written `block_on` all work. The futures are `Send`, also with `&[&dyn ToSqlParam]`.

Dropping a future halfway (a `tokio::time::timeout`, a `select!`) is safe:

- The connection is ready for the next command. Statements and transactions nobody received are released first.
- An abandoned autocommit command is rolled back, unless its commit had already been sent: then it may have been
  confirmed. After an abandoned `commit`, check the database.
- If there was unconfirmed work from `prepare_no_autocommit`, the abandoned command cannot be rolled back alone. Once
  sent, it finishes and confirms both, as it would without being dropped. (`query_each` never confirms in that case: what
  it wrote, if anything, waits for your `commit`.)
- If that command fails, the next `commit` returns its error once, instead of confirming, and until then every command
  outside an explicit transaction is refused with it. The work stays open: you decide with another `commit` or a
  `rollback`.
- If the server does not answer, the abandoned operation is cut after `socket_timeout` seconds (30 without that option)
  and the connection becomes `is_broken()`. An operation someone is still waiting for is never cut by this.
- Opening the TCP connection cannot be interrupted, so without `connect_timeout` in the URL it has that same limit per
  address.

### Async pool

```rust
use firebirust::{ConnectionPoolAsync, PoolOptions};

let options = PoolOptions::new().max_size(20).acquire_timeout(5);
let pool = ConnectionPoolAsync::new("firebird://SYSDBA:masterkey@localhost/database.fdb", options).await?;

let task = tokio::spawn({
    let pool = pool.clone();
    async move {
        let mut conn = pool.get().await?; // Error::PoolTimeout after 5 seconds
        conn.execute("INSERT INTO test (id) VALUES (?)", (1,)).await
    } // the connection goes back to the pool here
});
```

Waiting is first come, first served, and does not block the runtime. Whatever was left open in a returned connection is
rolled back before anyone else gets it; if the server does not confirm, the connection is discarded. A `get` dropped
while its connection was being opened keeps the slot until it is open, and leaves it in the pool: `max_size` is never
exceeded. `close` ends every `get` in progress at once, even if the server does not answer.

## Event Notifications (POST_EVENT)

```rust
use firebirust::EventAlerter;

let mut alerter = EventAlerter::new("firebird://SYSDBA:masterkey@localhost/database.fdb");
alerter.register(&["my_event", "other_event"])?; // up to 15
alerter.start(|name, count| {
    println!("Event '{}' fired {} times", name, count);
})?;

// ... in another connection: POST_EVENT 'my_event', and then a commit

alerter.stop()?;
```

It uses a connection and a thread of its own.

## Column Metadata

```rust
let mut stmt = conn.prepare("SELECT id, name, email FROM users")?;

for col in stmt.description() {
    println!("{}: {}, nullable: {}", col.name, col.type_name(), col.nullable);
}
println!("{} columns: {:?}", stmt.column_count(), stmt.column_names());
```

### ColumnInfo Fields

| Field | Type | Description |
|-------|------|-------------|
| `name` | String | Column alias or field name |
| `type_code` | u32 | SQL type code |
| `display_size` | Option\<i32\> | Display size (character types) |
| `internal_size` | i32 | Storage size in bytes |
| `precision` | Option\<i32\> | Numeric precision |
| `scale` | i32 | Numeric scale |
| `nullable` | bool | Whether NULL is allowed |
| `field_name` | String | Original field name |
| `table_name` | String | Table name |
| `owner_name` | String | Owner name |

## Schema Export

`extract_ddl` returns the SQL that creates the schema of the database: domains, tables, procedures, triggers and so on.

```rust
let sql: String = conn.extract_ddl()?;
std::fs::write("schema.sql", sql)?;
```

## Supported Data Types

| Firebird Type | Rust Type |
|---------------|-----------|
| SMALLINT, INTEGER, BIGINT | i16, i32, i64 |
| INT128 (Firebird 4+) | i128 |
| NUMERIC, DECIMAL | rust_decimal::Decimal |
| DECFLOAT(16), DECFLOAT(34) (Firebird 4+) | rust_decimal::Decimal |
| FLOAT, DOUBLE PRECISION | f32, f64 |
| CHAR, VARCHAR | String |
| BINARY, VARBINARY (`CHARACTER SET OCTETS`) | Vec\<u8\> |
| BLOB | Vec\<u8\> or String |
| BOOLEAN | bool |
| DATE | chrono::NaiveDate |
| TIME | chrono::NaiveTime |
| TIMESTAMP | chrono::NaiveDateTime |
| TIME WITH TIME ZONE (Firebird 4+) | (chrono::NaiveTime, chrono_tz::Tz), only for reading |
| TIMESTAMP WITH TIME ZONE (Firebird 4+) | chrono::DateTime\<chrono_tz::Tz\> |

- Ask for `Option<T>` when the column can be NULL.
- Converting between integer types is checked: a value that does not fit is an error.
- `Decimal` holds 28 digits. A NUMERIC or DECFLOAT with more than that is an error: use a `CAST` to text in the query.
- The contents of ARRAY columns are not supported.

## Errors

Every function returns `firebirust::Error`, which implements `std::error::Error`. Errors from the server carry the message
and the SQLCODE:

```rust
use firebirust::Error;

match conn.execute("INSERT INTO users (id, name) VALUES (?, ?)", (1, "John")) {
    Err(Error::FirebirdError(e)) => println!("{}: {}", e.sql_code, e.message),
    Err(e) => println!("{e}"),
    Ok(()) => {}
}
```

After an error, `conn.is_broken()` tells whether the connection can still be used.

## Linux with musl: choose the allocator

The memory allocator of musl is slow and makes threads wait for each other. In a program built for
`x86_64-unknown-linux-musl`, with 8 connections reading at the same time, it doubles the time (2326 ms against 1214) and
uses 8 times the processor. The choice belongs to the program, not to the driver:

```toml
[dependencies]
mimalloc = { version = "0.1", default-features = false }
```

```rust,ignore
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;
```

In exchange, peak memory in these tests went from 18 to 50 MB. A program with a single connection can do without it.
Windows is not affected; the `gnu` target was not measured.

## License

MIT License - See LICENSE file for details.

## Credits

- Original project: [nakagami/firebirust](https://github.com/nakagami/firebirust)
- Firebird Foundation: [firebirdsql.org](https://firebirdsql.org/)
