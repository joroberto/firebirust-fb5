# History - firebirust-fb5

## v0.7.0 - 2026-12

The package has its own name and version: `firebirust-fb5` 0.7.0 (`Cargo.toml` still said `firebirust` 0.5.3). In the code the
name is still `firebirust`; in `Cargo.toml` the dependency line changes to `firebirust-fb5 = { ... }`.

### Fixes
- Wire compression is turned on only after the whole accept frame, which the server sends uncompressed.
- The cursor is always closed when reading rows or a BLOB fails; the statement can be executed again.
- A connection whose automatic rollback is refused is marked `is_broken()` at once, in or out of a pool: nobody else could
  end that transaction, and the next commit could confirm its work. A transaction the server no longer knows is fine.
- `execute_batch` with autocommit: when the commit is refused the work is rolled back (it stayed pending and went into the
  commit of the next command).
- A statement whose SQL is refused is freed in the server; it stayed allocated until the connection ended.
- `CHARACTER SET OCTETS` columns (`BINARY`, `VARBINARY`, `GEN_UUID()`) come back as bytes, `CellValue::BlobBinary`. They
  went through text, which merged different values and cut trailing spaces. `get::<Vec<u8>>` now reads them.
- `affected_rows` after a failed execution is `None` (it kept the count of the previous one).
- A statement prepared with `prepare_no_autocommit` and dropped without being executed no longer leaves the transaction
  open.
- With a server that lists a cipher without its nonce (protocols 13 to 15 on Firebird 4+), the next cipher in the list
  is used; the connection used to go on unencrypted.

### Fixes in the values
- INT128 with decimals reads the 16 bytes (it read 8); DECFLOAT(16) and DECFLOAT(34) use the byte order of the server and
  the complete coefficient. What does not fit in `Decimal` is an error, never cut.
- Conversions to `i16`, `i32` and `i64` are checked; `i128` is accepted.
- DATE, TIME and TIMESTAMP out of range, an unknown time zone or a local time that does not exist are errors, not a panic.
- `TIMESTAMP WITH TIME ZONE` as a parameter carries the time and the name of the zone; it was sent empty.
- A text parameter over 65,535 bytes is refused before anything is sent.
- A BLOB that fails to be read is an error; it came back empty.

### Fixes in transactions and results
- `rowcount` is the number of rows inserted, updated or deleted; it was always 0. New `affected_rows`, which tells "none"
  from "the server did not say".
- `SELECT ... FOR UPDATE` opens a cursor and returns its rows. EXECUTE PROCEDURE with output columns and `RETURNING` too.
- Nothing inside an explicit transaction commits by itself.
- The default transaction is READ COMMITTED and starts with the first command; connecting used to open a SNAPSHOT that
  stayed there while the connection was idle.
- New `Connection::hold_snapshot`: every query sees the same instant, read-only, until `commit` or `rollback`.
- The read-only isolation levels really are read-only.

### Fixes in the connection and in the pool
- New options `connect_timeout` and `socket_timeout`, in seconds.
- Handshake, authentication, error codes the driver does not know and malformed data are errors, not a panic. Lengths that
  come from the network have a limit before any memory is reserved.
- After a network failure the connection refuses new commands and `is_broken()` is true.
- Warnings and operating system errors in the answer of the server no longer put the reading out of step.
- `ConnectionPool` never goes over `max_size`; a failed opening and `take` give the place back; a broken, invalidated or
  expired connection does not return to the pool. `Connection` can be sent to another thread.
- A URL without a host or with an invalid `page_size` is an error, and an empty password is accepted; both were a panic.

### New
- New `Statement::query_each`: rows one at a time, with the memory of a single batch.
- New `Statement::execute_many`: many rows in one call, through the native batch of Firebird 4+.
- `&[Param]` is accepted as the list of parameters, with any number of columns.
- `Error` implements `Display` and `std::error::Error`: `?` works in functions that return `Box<dyn Error>`.
- Negative numbers in server messages keep their sign (`SQL error code = -204`, it was 4294967092).
- Server messages end each line with a line break (it was a backslash and an `n`) and an argument that contains `@1` or
  `@2` is shown as it is.
- `String`, `Vec<u8>`, references and `Option` (`None` is NULL) are accepted as parameters.
- `ConnectionPool`: `acquire_timeout(u64::MAX)` waits instead of panicking, and discarding old connections no longer
  holds up the other threads.

### Async, rewritten
`ConnectionAsync`, `StatementAsync` and `TransactionAsync` were a second copy of the protocol, tied to `async-std` and
without the fixes of the synchronous one. They now run the synchronous code in one thread per connection, work on any
runtime, and the `async-std` dependency is gone. Existing code compiles unchanged. What changes:
- Dropping a future halfway no longer corrupts the connection, and nothing is left open in the server. An abandoned
  autocommit command is rolled back, unless its commit had already been sent.
- New: `query_each`, `execute_many`, `transaction_with_options`, `prepare_no_autocommit`, `hold_snapshot`,
  `affected_rows`, `is_broken`, `close`, and the pool `ConnectionPoolAsync`.
- Dropping a connection returns at once; its thread disconnects by itself.
- The only `unsafe` is a call to `CancelIoEx` on Windows, where closing a socket does not wake up a read in progress.
- `ToSqlParam` now requires `Sync`; it only affects who implements it for a type that is not.

### Performance (same results, same API)
- Protocols 18 and 19: BLOBs of up to about 64 KB come with the row. New option `max_protocol` (13 to 19).
- Larger BLOBs: open and first segment in one packet, then four 64 KB requests at a time (it was one of 8 KB).
- BLOBs are written in groups of up to 256 KB per packet, closed together with the last one.
- Values are decoded straight from the receive buffer: a 72,000-row query went from 906 to 125 ms of CPU.
- allocate + prepare, execute + row count and close cursor + commit each travel in one packet.
- The column descriptor is sent only with the first request of each execution.
- New option `fetch_size` (1 to 1000, default 1000; it was always 400). SQL that locks rows or advances a sequence as it is
  read never asks for more than 400.
- `execute_many` sends 128 KB per execution, or 2,000 rows if that is more (it was 12 MB). Beyond 128 KB the server moves
  the batch to its temporary space: 20,000 rows on the same machine went from 574 to 414 ms, over the network from 552 to 508.

### Checked on Linux
The whole suite runs on Linux (x86_64, musl) next to a Firebird 5.0.4, in debug and in release. For programs with many
threads built for musl, see the note about the allocator in the README.

## v0.6.0 - 2026-01

Fork from [nakagami/firebirust](https://github.com/nakagami/firebirust) with Firebird 4/5 support.

### Bug Fixes

#### utils.rs
- **f32_to_bytes / f64_to_bytes**: Fixed endianness for Firebird wire protocol
  - Before: `to_le_bytes()` (LittleEndian - incorrect)
  - After: `to_be_bytes()` (BigEndian - correct for Firebird)

- **bytes_to_naive_time**: Fixed function call
  - Before: `from_hms_micro_opt()` (incorrect unit)
  - After: `from_hms_nano_opt()` (correct unit)

- **convert_time**: Fixed nanosecond calculation for BLR format
  - Before: `nanosecond * 10` (caused overflow, wrong conversion)
  - After: `nanosecond / 100000` (correct conversion to 1/10000 second units)

#### param.rs
- **Param::Short (SMALLINT)**: Fixed BLR type code
  - Before: BLR code `8` (blr_long/INTEGER)
  - After: BLR code `7` (blr_short/SMALLINT)

#### xsqlvar.rs
- **SQL_TYPE_SHORT**: Fixed value reading
  - Before: `bytes_to_bint16()` (wrong function)
  - After: `bytes_to_bint32() as i16` (correct, Firebird sends 4 bytes)

- **TIMESTAMP_TZ_EX / TIME_TZ_EX**: Added support for extended timezone types (Firebird 4+)
  - Added `SQL_TYPE_TIMESTAMP_TZ_EX` (32748)
  - Added `SQL_TYPE_TIME_TZ_EX` (32750)

#### cellvalue.rs
- **CellValueToVal<i64>**: Extended type conversion support
  - Added: Int128 to i64 conversion
  - Added: Decimal to i64 conversion

- **CellValueToVal<f64>**: Extended type conversion support
  - Added: Float, Decimal, Short, Long, Int64 to f64 conversion

- **CellValueToVal<f32>**: Extended type conversion support
  - Added: Double, Decimal, Short, Long, Int64 to f32 conversion

#### transaction.rs
- **Transaction state tracking**: Fixed commit/rollback flag
  - Transactions now properly track committed state to avoid double commit/rollback

#### wirechannel.rs
- **Connection closed detection**: Added EOF handling
  - Returns proper error when server closes connection unexpectedly

### Performance Improvements

#### wirechannel.rs - TCP/Network Optimizations
- **TCP_NODELAY**: Disabled Nagle's algorithm for low-latency operations
  - Reduces latency for small packets (protocol messages)

- **BufReader/BufWriter**: Added buffered I/O with 32KB buffers
  - Buffer size matches fbclient's MAX_DATA_HW
  - Reduces system call overhead

- **VecDeque**: Changed read buffer from Vec to VecDeque
  - Before: `Vec::remove(0)` - O(n) for each byte
  - After: `VecDeque::drain()` - O(1) amortized

- **Read buffer**: Increased from 4096 to 8192 bytes per read

#### wireprotocol.rs
- **BUFFER_LEN**: Increased from 1024 to 8192 bytes
  - Reduces network round-trips for large result sets

### New Features

#### param.rs
- **From<String> for Param**: Added conversion from owned String
  - Allows using String directly in parameters without borrowing

- **ToSqlParam for NaiveDateTime**: Added direct timestamp parameter support
  - Allows inserting timestamps without manual conversion

#### Transaction Isolation Levels (transaction.rs)
- **IsolationLevel enum**:
  - `ReadCommitted` - Read Committed with record versioning (default)
  - `ReadCommittedNoRecVersion` - Read Committed with pessimistic locking
  - `ReadCommittedReadOnly` - Read Committed read-only
  - `Snapshot` - Snapshot isolation (concurrency)
  - `SnapshotReadOnly` - Snapshot read-only
  - `Serializable` - Serializable isolation (consistency)
  - `ReadConsistency` - Read Consistency (Firebird 4+ only)

- **LockWait enum**:
  - `Wait` - Wait for locks (default)
  - `NoWait` - Fail immediately if lock unavailable
  - `Timeout(u32)` - Wait with timeout in seconds

- **TransactionOptions struct**: Configure transactions with builder pattern
- **Connection::transaction_with_options()**: Start transaction with custom isolation

#### Connection Pooling (pool.rs) - NEW FILE
- **ConnectionPool**: Thread-safe connection pool with Mutex
- **PoolOptions**:
  - `min_size` - Minimum connections to maintain (default: 0)
  - `max_size` - Maximum connections (default: 10)
  - `connection_lifetime` - Max connection age in seconds (0 = infinite)
  - `validate` - Validate connection before use
  - `acquire_timeout` - Timeout to acquire connection (default: 30s)
- **PoolGuard**: RAII guard for automatic connection return

#### Wire Compression (compression.rs) - NEW FILE
- **WireCompressor**: Zlib-based compression using flate2 crate
- Activation via URL: `?compress=true`
- Automatic negotiation during connection handshake
- Order: compress first, then encrypt

#### Event Notifications (alerter.rs) - NEW FILE
- **EventAlerter**: Listen for POST_EVENT notifications
- Supports up to 15 simultaneous events (MAX_EVENTS)
- Dedicated thread with callback function
- Methods: `queue_events()`, `wait_for_event()`, `cancel_events()`

#### Column Metadata (statement.rs)
- **ColumnInfo struct**:
  - `name` - Column alias or field name
  - `type_code` - SQL type code
  - `type_name()` - Human-readable type name
  - `display_size` - Display size for character types
  - `internal_size` - Storage size in bytes
  - `precision` - Numeric precision
  - `scale` - Numeric scale
  - `nullable` - Whether NULL is allowed
  - `field_name` - Original field name
  - `table_name` - Table name
  - `owner_name` - Owner name

- **Statement::description()**: Returns Vec<ColumnInfo> for all columns
- **Statement::rowcount()**: Returns number of rows affected/fetched

#### Protocol Support (wireprotocol.rs)
- **Protocol versions 13-17**: Support for Firebird 3.0 to 5.0
- **PFLAG_COMPRESS**: Compression flag in protocol negotiation
- **op_que_events / op_cancel_events**: Event queue operations
- **wait_for_event()**: Event waiting with timeout
- **op_transaction_with_options()**: Custom transaction parameters
- **build_tpb()**: Transaction Parameter Block builder

### Dependencies
- Added `flate2 = "1.0"` for wire compression

### Compatibility
- Firebird 3.0+ (protocol v13+)
- Firebird 4.0+ (full type support including INT128, TIMESTAMP_TZ, TIME_TZ, DEC64, DEC128)
- Firebird 5.0 (tested, protocol v17)

### Files Changed
| File | Type | Description |
|------|------|-------------|
| src/alerter.rs | NEW | POST_EVENT support |
| src/compression.rs | NEW | Wire compression (zlib) |
| src/pool.rs | NEW | Connection pooling |
| src/cellvalue.rs | FIX | Type conversions |
| src/conn_params.rs | FEAT | compress option |
| src/connection.rs | FEAT | Events, transaction options |
| src/error.rs | FEAT | PoolError type |
| src/lib.rs | FEAT | Exports, TPB constants |
| src/param.rs | FIX | SMALLINT BLR, From<String> |
| src/statement.rs | FEAT | ColumnInfo, description(), rowcount() |
| src/transaction.rs | FEAT | IsolationLevel, LockWait |
| src/utils.rs | FIX | Endianness, time conversion |
| src/wirechannel.rs | PERF | TCP_NODELAY, buffers, compression |
| src/wireprotocol.rs | FEAT | Events, compression, protocol v13-17 |
| src/xsqlvar.rs | FIX | SMALLINT, timezone types |
| Cargo.toml | DEP | flate2 |
