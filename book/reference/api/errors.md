# Error codes

> **Status: implemented.** `innodb::api::DbErr` has all 45 `ib_err_t` codes with their
> exact values, `innodb::api::Error` is a code with some context, and
> `innodb::api::Result<T>` is the result type of the API. Inside the engine there is a
> smaller `DbErr` (`src/innodb/innodb0types.rs`), which becomes an `Error` at the border of
> the API.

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
| `DB_ERROR` | generic failure, and every I/O error except a full disk |
| `DB_OUT_OF_MEMORY` | allocation failed, or [the buffer pool is too small](c-abi.md#the-size-of-the-buffer-pool) for so many tasks |
| `DB_OUT_OF_FILE_SPACE` | the disk is full, or a tablespace could not be extended. No restart is needed once there is space. |
| `DB_LOCK_WAIT` | internal: the thread must wait for a lock |
| `DB_DEADLOCK` | the transaction was chosen as a deadlock victim and rolled back |
| `DB_LOCK_WAIT_TIMEOUT` | a lock wait exceeded the configured timeout |
| `DB_DUPLICATE_KEY` | unique constraint violation |
| `DB_TABLE_NOT_FOUND` | no such table, its file can't be opened, the index of an open cursor was dropped, or a change waited while the table was truncated (then try again) |
| `DB_CANNOT_DROP_CONSTRAINT` | DROP TABLE of a table that a foreign key refers to, or DROP INDEX of an index that a foreign key needs |
| `DB_TABLE_IS_BEING_USED` | `ib_table_create` with the name of a table that exists |
| `DB_TOO_BIG_RECORD` | record does not fit in a page, or its large values don't fit in the redo log |
| `DB_CORRUPTION` | a page or log block failed validation, or the start would lose changes |
| `DB_READONLY` | the variable can't be changed, or a change with `force_recovery` 4 or higher, or with a lower level while DDL is [not rolled back](../concepts/recovery.md#opening-a-damaged-database) |
| `DB_SCHEMA_ERROR` | invalid schema definition |
| `DB_DATA_MISMATCH` | column type does not match the requested accessor |
| `DB_INVALID_INPUT` | bad argument |
| `DB_UNSUPPORTED` | the engine can't do this, or `ib_startup` hasn't run |
| `DB_RECORD_NOT_FOUND` | `ib_cursor_moveto` found no match, or the cursor isn't on a row (any more) |
| `DB_END_OF_INDEX` | cursor moved past the first/last record |

The complete list with numeric values, and which codes each API function can
return, is in
[`docs/compat/API.md`](https://github.com/inno-rs/embedded_innodb/blob/main/docs/compat/API.md).

## What an error leaves behind

- **A statement is all or nothing.** After an error, everything that the statement had done
  is rolled back, and the transaction can go on. `DB_DEADLOCK` rolls back the whole
  transaction, and so does `DB_LOCK_WAIT_TIMEOUT` if `rollback_on_timeout` is set, which is
  the default. If the call has only waited for another call of the same transaction, the
  timeout undoes nothing.
- **A rollback that fails** leaves the transaction open with its locks, for example because the
  disk is full. Nobody sees its changes. `Trx::rollback` has consumed the handle, so the
  engine goes on in the background, as after the drop of a handle. As long as the error may
  pass (a failed read, no free frame, a full disk), it tries again, at first after a second
  and later every minute. If something is damaged, if no file can grow any more after a
  failed write, or if the engine has stopped, the next start rolls the transaction back.
  Only a rollback to a savepoint leaves the next step to you.
- **A commit that fails** has rolled the transaction back, with one exception: if the log
  can't be written, nobody knows whether the commit is on the disk. The next start finds
  all of the transaction or nothing. Every later commit fails, too, even that of a
  transaction that has only read, because the rows that it saw may be lost. You can still
  read, and end the transaction with a rollback. 1.0.6 ends the process instead.
- **`DB_ERROR` from every call** means that the engine has stopped, because a change could
  neither be finished nor be taken back. The next start recovers from the log.
- **A panic in a call** is a bug in the engine. In C it becomes `DB_ERROR`, and in Rust it goes on
  into your code. The transaction can only be rolled back then, and a commit does that and
  returns an error. If the panic came in the middle of a change to a page, or when a commit
  was already in the log, the engine stops. The next start may find such a commit.

The chapter [When something fails](../failures.html) goes through all these cases.

## In Rust

```rust,ignore
#[repr(i32)]
pub enum DbErr {
    Success = 10,
    Error = 11,
    Interrupted = 12,
    // ... every db_err value, same discriminants
}

impl Error {
    pub fn code(&self) -> DbErr;
    pub fn context(&self) -> Option<&str>;   // more detail; never changes the code
}

pub type Result<T> = std::result::Result<T, Error>;
```

`DB_SUCCESS` is `Ok(_)`. The C layer maps `Ok` to `DB_SUCCESS` and `Err(e)` to the number of
`e.code()`. `ib_strerror` returns the same messages as 1.0.6.
