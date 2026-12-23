# firebirust-fb5

Firebird database driver for Rust with support for Firebird 3.0 to 5.0.

This is a fork of [firebirust](https://github.com/nakagami/firebirust) with additional features for Firebird 4/5 and performance improvements.

## Features

- Wire protocol versions 13-17 (Firebird 3.0 to 5.0)
- Firebird 4+ types: INT128, TIMESTAMP_TZ, TIME_TZ, DEC64, DEC128
- Wire compression (zlib)
- POST_EVENT notifications
- Connection pooling
- Transaction isolation levels including ReadConsistency (Firebird 4+)
- Async/await on any runtime (tokio, async-std, smol or none), with its own pool

## Supported Firebird Versions

- Firebird 3.0+
- Firebird 4.0+ (full type support)
- Firebird 5.0 (tested)

## Installation

Add to your `Cargo.toml`:
```toml
[dependencies]
firebirust = { git = "https://github.com/joroberto/firebirust-fb5" }
```

## Basic Usage

### Connection

```rust
use firebirust::Connection;

let mut conn = Connection::connect(
    "firebird://SYSDBA:masterkey@localhost/path/to/database.fdb"
).unwrap();
```

### Connection with Options

```rust
// With wire compression
let mut conn = Connection::connect(
    "firebird://SYSDBA:masterkey@localhost/database.fdb?compress=true"
).unwrap();

// With specific auth plugin
let mut conn = Connection::connect(
    "firebird://SYSDBA:masterkey@localhost/database.fdb?auth_plugin_name=Srp256"
).unwrap();
```

#### Rows per request: `fetch_size`

`?fetch_size=N` (1 to 1000, default 400) sets how many rows are asked for in each round trip. `1000` roughly halves the
time of large queries over a network; small queries do not change. Values outside the range are refused when connecting.

After answering, the server reads one more batch of the same size on its own. So a larger value makes `GEN_ID` in a
SELECT list, selectable procedures and the like run further ahead of the rows you have received. If the SQL contains
the word `LOCK` the driver never asks for more than 400.

#### Protocol version: `max_protocol`

The driver offers protocols 13 (Firebird 3) to 19 (Firebird 5.0.3+) and the server picks the newest it knows.
`?max_protocol=N` (13 to 19) limits the offer, for testing or to work around a server.

With protocol 19 every BLOB of up to about 64 KB arrives together with its row, with no request of its own. Larger ones,
and all of them on older servers, are read from the server when the query runs.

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

### Execute SQL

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
).unwrap();
```

### Execute with Parameters

```rust
conn.execute(
    "INSERT INTO users (id, name, email) VALUES (?, ?, ?)",
    (1, "John Doe", "john@example.com"),
).unwrap();

conn.commit().unwrap();
```

Parameters can be numbers, `bool`, dates, `Decimal`, `&str`, `String`, `&[u8]`, `Vec<u8>`, references to any of them,
and `Option` (`None` is NULL). With more than 16 of them, or a list built at run time, pass `&[Param]` or
`&[&dyn ToSqlParam]`.

### Query and Fetch Results

```rust
let mut stmt = conn.prepare("SELECT * FROM users WHERE id = ?").unwrap();
for row in stmt.query((1,)).unwrap() {
    let id: i32 = row.get(0).unwrap();
    let name: String = row.get(1).unwrap();
    println!("User {}: {}", id, name);
}
```

### Query Map

```rust
#[derive(Debug)]
struct User {
    id: i32,
    name: String,
    email: Option<String>,
}

let mut stmt = conn.prepare("SELECT id, name, email FROM users").unwrap();
let users = stmt.query_map((), |row| {
    Ok(User {
        id: row.get(0).unwrap(),
        name: row.get(1).unwrap(),
        email: row.get(2).unwrap(),
    })
}).unwrap();

for user in users {
    println!("{:?}", user.unwrap());
}
```

## Transaction Behavior

### Autocommit Mode (Default)

By default, each INSERT/UPDATE/DELETE statement is automatically committed:

```rust
let mut conn = Connection::connect("firebird://...").unwrap();

// Each statement commits automatically
conn.execute("INSERT INTO users (id, name) VALUES (?, ?)", (1, "John")).unwrap();
conn.execute("UPDATE users SET name = ? WHERE id = ?", ("Jane", 1)).unwrap();
// No explicit commit needed - already committed
```

### Explicit Transaction

For multiple operations that should be atomic:

```rust
let mut conn = Connection::connect("firebird://...").unwrap();

let mut trans = conn.transaction().unwrap();

trans.execute("INSERT INTO users VALUES (?, ?)", (1, "John")).unwrap();
trans.execute("INSERT INTO users VALUES (?, ?)", (2, "Jane")).unwrap();

// Must explicitly commit or rollback
trans.commit().unwrap();
// or: trans.rollback().unwrap();
```

### Batch Insert (No Autocommit)

For bulk inserts, use `prepare_no_autocommit()` to avoid commit overhead on each row:

```rust
let mut conn = Connection::connect("firebird://...").unwrap();

// Prepare without autocommit for better performance
let mut stmt = conn.prepare_no_autocommit("INSERT INTO logs (id, msg) VALUES (?, ?)").unwrap();

for i in 0..10000 {
    stmt.execute((i, format!("Message {}", i))).unwrap();
}

// Single commit at the end
conn.commit().unwrap();
```

This reduces insert time significantly (e.g., from ~9000ms to ~6850ms for 10000 rows).

## Transaction Isolation Levels

```rust
use firebirust::{Connection, IsolationLevel, LockWait, TransactionOptions};

let mut conn = Connection::connect("firebird://...").unwrap();

// Read Committed (default)
let mut trans = conn.transaction().unwrap();

// Snapshot isolation
let options = TransactionOptions::new()
    .isolation_level(IsolationLevel::Snapshot);
let mut trans = conn.transaction_with_options(options).unwrap();

// Read Consistency (Firebird 4+)
let options = TransactionOptions::new()
    .isolation_level(IsolationLevel::ReadConsistency);
let mut trans = conn.transaction_with_options(options).unwrap();

// With lock timeout
let options = TransactionOptions::new()
    .isolation_level(IsolationLevel::ReadCommitted)
    .lock_wait(LockWait::Timeout(5)); // 5 seconds timeout
let mut trans = conn.transaction_with_options(options).unwrap();

// No wait (fail immediately if lock unavailable)
let options = TransactionOptions::new()
    .lock_wait(LockWait::NoWait);
let mut trans = conn.transaction_with_options(options).unwrap();

trans.execute("UPDATE accounts SET balance = balance - 100 WHERE id = 1", ()).unwrap();
trans.commit().unwrap();
```

### Available Isolation Levels

| Level | Description |
|-------|-------------|
| `ReadCommitted` | Read Committed with record versioning (default) |
| `ReadCommittedNoRecVersion` | Read Committed with pessimistic locking |
| `ReadCommittedReadOnly` | Read Committed read-only |
| `Snapshot` | Snapshot isolation (concurrency) |
| `SnapshotReadOnly` | Snapshot read-only |
| `Serializable` | Serializable isolation (consistency) |
| `ReadConsistency` | Read Consistency (Firebird 4+ only) |

## Connection Pooling

```rust
use firebirust::{ConnectionPool, PoolOptions};

let options = PoolOptions {
    min_size: 2,
    max_size: 10,
    connection_lifetime: 3600, // 1 hour, in seconds (0 = infinite)
    validate: true,
    acquire_timeout: 30, // seconds
};

let pool = ConnectionPool::new(
    "firebird://SYSDBA:masterkey@localhost/database.fdb",
    options,
).unwrap();

// Get connection from pool
let mut conn = pool.get().unwrap();

// Use connection
conn.execute("INSERT INTO logs (message) VALUES (?)", ("Hello",)).unwrap();
conn.commit().unwrap();

// Connection is automatically returned to pool when dropped
```

## Event Notifications (POST_EVENT)

```rust
use firebirust::{Connection, EventAlerter};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

let conn = Connection::connect("firebird://...").unwrap();

// Create event alerter
let alerter = EventAlerter::new(&conn, vec!["my_event", "other_event"]).unwrap();

let running = Arc::new(AtomicBool::new(true));
let running_clone = running.clone();

// Start listening with callback
alerter.start(move |event_name, count| {
    println!("Event '{}' fired {} times", event_name, count);
});

// In another connection, post an event
// POST_EVENT 'my_event';

// Stop listening
running.store(false, Ordering::SeqCst);
alerter.stop();
```

## Wire Compression

Wire compression reduces network bandwidth using zlib. Enable it via URL parameter:

```rust
let mut conn = Connection::connect(
    "firebird://SYSDBA:masterkey@localhost/database.fdb?compress=true"
).unwrap();
```

Compression is automatically negotiated during connection handshake. It's especially useful for:
- Large result sets
- Slow network connections
- Blob transfers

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

## Column Metadata (Statement Description)

Get detailed metadata about query result columns:

```rust
use firebirust::{Connection, ColumnInfo};

let mut conn = Connection::connect("firebird://...").unwrap();
let mut stmt = conn.prepare("SELECT id, name, salary FROM employees").unwrap();

// Get column metadata (DB-API 2.0 style description)
let columns: Vec<ColumnInfo> = stmt.description();

for col in &columns {
    println!("Column: {}", col.name);
    println!("  Type: {} (code: {})", col.type_name(), col.type_code);
    println!("  Nullable: {}", col.nullable);
    println!("  Table: {}", col.table_name);
    if let Some(precision) = col.precision {
        println!("  Precision: {}, Scale: {}", precision, col.scale);
    }
}

// Execute query and get row count
let rows = stmt.query(()).unwrap();
println!("Rows affected/fetched: {}", stmt.rowcount());

// Simple column info
println!("Column count: {}", stmt.column_count());
println!("Column names: {:?}", stmt.column_names());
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

## Supported Data Types

| Firebird Type | Rust Type |
|---------------|-----------|
| SMALLINT | i16 |
| INTEGER | i32 |
| BIGINT | i64 |
| INT128 | i128 (Firebird 4+) |
| FLOAT | f32 |
| DOUBLE PRECISION | f64 |
| DECIMAL/NUMERIC | rust_decimal::Decimal |
| DEC64/DEC128 | rust_decimal::Decimal (Firebird 4+) |
| CHAR/VARCHAR | String |
| DATE | chrono::NaiveDate |
| TIME | chrono::NaiveTime |
| TIMESTAMP | chrono::NaiveDateTime |
| TIME WITH TIME ZONE | chrono::NaiveTime (Firebird 4+) |
| TIMESTAMP WITH TIME ZONE | chrono::NaiveDateTime (Firebird 4+) |
| BLOB | Vec\<u8\> |
| BOOLEAN | bool |

## URL Parameters

| Parameter | Default | Description |
|-----------|---------|-------------|
| `role` | "" | SQL role name |
| `timezone` | "" | Session timezone |
| `wire_crypt` | "true" | Enable wire encryption |
| `auth_plugin_name` | "Srp256" | Authentication plugin |
| `page_size` | "4096" | Database page size (for create) |
| `compress` | "false" | Enable wire compression |

## Performance

Against the Go driver (`joroberto/firebird-go` `53e5087`), Firebird 5.0.4, median in ms, December 2026. "Network": Windows
client, about 3.5 ms away. "Same machine": Linux client next to the server, which shows the cost of the driver itself.

| Test | Network: Go | Network: Rust | Same machine: Go | Same machine: Rust |
|------|---:|---:|---:|---:|
| 300 short queries with 5 joins | 1149 | 1135 | 66 | 45 |
| 100 queries without reusing `prepare` | 2460 | 1470 | 130 | 100 |
| 8 connections, 529,046 rows | 2098 | 2023 | 1414 | 1214 |
| 5 joins, 72,132 rows | 558 | 549 | 511 | 505 |
| 20,000 rows with `execute_many`: insert / update | 573 / 455 | 508 / 366 | 398 / 253 | 391 / 240 |
| 20,000 rows with `EXECUTE BLOCK`: insert / update | 1409 / 1108 | 1417 / 1095 | 445 / 300 | 416 / 313 |
| Write 10 BLOBs of 1 MB | 2660 | 691 | 344 | 225 |

Best options of each driver. Differences of up to 5% are noise. On Linux the Rust program uses `mimalloc` (see below). The
programs and the full tables are in `cmd/bench-rust` of `escola-firebird-tools`.

### Linux with musl: choose the allocator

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
