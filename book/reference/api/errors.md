# Error codes

> **Status: public type implemented.** `innodb::api::DbErr` has all 45
> `ib_err_t` codes with their exact values, `innodb::api::Error` wraps a code
> plus context, and `innodb::api::Result<T>` is the API result type. Inside
> the engine the crate still uses an internal `DbErr` enum
> (`src/innodb/innodb0types.rs`) with a handful of variants (`Error`, `IoError`,
> `TablespaceDeleted`, `TooBigRecord`, `OutOfFileSpace`, `Deadlock`, `LockWait`,
> `Fail(String)`, ...) and many functions still return `Option` or
> `Result<_, String>`. It will be replaced by the type below.

## The `ib_err_t` values

Embedded InnoDB's `ib_err_t` is `enum db_err` from `db0err.h`. Its numeric values
are part of the ABI, so they must be reproduced exactly. Codes start at
`DB_SUCCESS = 10` and continue sequentially, restarting at a few fixed points:
`DB_CLUSTER_NOT_FOUND = 30`, internal partial-failure codes from
`DB_FAIL = 1000`, cursor status codes from `DB_RECORD_NOT_FOUND = 1500`
(`DB_END_OF_INDEX` follows it), and API/schema errors from
`DB_SCHEMA_ERROR = 2000` (`DB_DATA_MISMATCH`, `DB_INVALID_INPUT`, ...).

The most common ones for API users:

| Code | Meaning |
|---|---|
| `DB_SUCCESS` | the call succeeded |
| `DB_ERROR` | generic failure |
| `DB_OUT_OF_MEMORY` | allocation failed |
| `DB_OUT_OF_FILE_SPACE` | tablespace could not be extended |
| `DB_LOCK_WAIT` | internal: the thread must wait for a lock |
| `DB_DEADLOCK` | the transaction was chosen as a deadlock victim and rolled back |
| `DB_LOCK_WAIT_TIMEOUT` | a lock wait exceeded the configured timeout |
| `DB_DUPLICATE_KEY` | unique constraint violation |
| `DB_TABLE_NOT_FOUND` | no such table |
| `DB_TABLE_IS_BEING_USED` | DDL on a table that is open |
| `DB_TOO_BIG_RECORD` | record does not fit in a page, or its large values don't fit in the redo log |
| `DB_CORRUPTION` | a page or log block failed validation |
| `DB_SCHEMA_ERROR` | invalid schema definition |
| `DB_DATA_MISMATCH` | column type does not match the requested accessor |
| `DB_INVALID_INPUT` | bad argument |
| `DB_RECORD_NOT_FOUND` | `ib_cursor_moveto` found no match |
| `DB_END_OF_INDEX` | cursor moved past the first/last record |

The complete list with numeric values, and which codes each API function can
return, is in
[`docs/compat/API.md`](https://github.com/inno-rs/embedded_innodb/blob/main/docs/compat/API.md).

## Rust representation (planned)

```rust,ignore
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorCode {
    Error = 11,
    Interrupted = 12,
    OutOfMemory = 13,
    // ... every non-success db_err value, same discriminants
}

pub struct Error {
    code: ErrorCode,
    context: Option<Box<str>>,   // extra detail for logs; never changes the code
}

impl Error {
    pub fn code(&self) -> ErrorCode;
}

pub type Result<T> = std::result::Result<T, Error>;
```

`DB_SUCCESS` is `Ok(_)`. The C shim maps `Ok` to `DB_SUCCESS` and `Err(e)` to
`e.code() as ib_err_t`. `ib_strerror` returns the same message strings as 1.0.6.

Internal code uses the same `Error` type, so that an error raised deep in `fsp`
(say, `OutOfFileSpace`) reaches the API caller unchanged; panics are reserved for
violated invariants (corruption detected by `ut_a!` in 1.0.6 is reported as
`DB_CORRUPTION` where the original does so).
