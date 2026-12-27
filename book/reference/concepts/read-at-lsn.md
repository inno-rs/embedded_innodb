# Reading as of an LSN

The chapter [Reading the past](../past.html) explains the idea. This page has the calls and
the limits.

> An extension of this project. Embedded InnoDB 1.0.6 does not have it.

A read-only transaction can be started at a past LSN. Its cursors see the
database as it was then: every transaction that committed at or before that LSN,
and nothing of the later ones.

```rust
engine.set_history_retention(HistoryRetention::LogBytes(1 << 30))?;

let lsn = trx.commit_with_lsn().await?;   // None if it wrote nothing
// ... later changes ...

let past = engine.trx_begin_at_lsn(lsn.unwrap()).await?;
let mut cursor = engine.open_table("db/t", Some(&past)).await?;
cursor.first().await?;                    // the first row as of `lsn`
```

## Which LSNs can be read

Old versions of rows exist only until [purge](purge.md) removes them. The
**history floor** is the oldest LSN for which nothing is missing.
`Engine::readable_lsns` returns the range from the floor to the current LSN.

- Below the floor, `trx_begin_at_lsn` gives `DB_MISSING_HISTORY`.
- Above the current LSN, it gives `DB_INVALID_INPUT`.
- After a restart, the floor is the LSN of the startup. **Don't keep LSNs across
  a restart**: after a crash an LSN may be used again for other changes, and the
  engine can't tell.

By default the floor follows the current LSN closely. To keep more:

| Setting | Keeps |
|---|---|
| `HistoryRetention::None` | nothing extra (default) |
| `HistoryRetention::LogBytes(n)` | the history of at least the last `n` bytes of log |
| `HistoryRetention::UntilTrimmed` | everything, until `Engine::trim_history(lsn)` |

When the limit is reached, the oldest history goes; writers don't wait. An open
transaction always keeps what it needs, whatever the setting.

The history takes space in the system tablespace, which never shrinks. Reads get
slower the more often the rows have changed since the LSN.

## What works

Scans and searches work on every index, with off-page columns, in both key
formats. The transaction can only read:

| Case | Result |
|---|---|
| Writes, locks, DDL | `DB_READONLY` |
| Table or index created after the LSN | `DB_MISSING_HISTORY` |
| Table truncated after the LSN | `DB_MISSING_HISTORY` |
| Dropped table or index | `DB_TABLE_NOT_FOUND` |
| Renamed table | found by its current name |

## From C

| Function | Rust |
|---|---|
| `ib_trx_commit_with_lsn(trx, &lsn)` | `Trx::commit_with_lsn` (`lsn` is 0 if nothing was written) |
| `ib_trx_begin_at_lsn(lsn, &trx)` | `Engine::trx_begin_at_lsn` |
| `ib_lsn_readable(&oldest, &current)` | `Engine::readable_lsns` |
| `ib_history_set_retention(log_bytes)` | `Engine::set_history_retention` (0: none, `IB_HISTORY_KEEP_ALL`: until trimmed) |
| `ib_history_trim(lsn)` | `Engine::trim_history` |

The design is in
[`docs/design/read-at-lsn.md`](https://github.com/inno-rs/inno-rs/blob/main/docs/design/read-at-lsn.md).
