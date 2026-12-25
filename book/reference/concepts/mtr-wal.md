# Mini-transactions, WAL and redo

The chapter [Log first](../redo.html) shows this in motion.

## Mini-transactions

A **mini-transaction** (mtr) is the unit of *physical* atomicity: a short
sequence of page modifications that must be all-or-nothing with respect to crash
recovery — for example "split this leaf page, update its neighbours' prev/next
pointers, insert a node pointer into the parent, allocate a page from the
segment". It is *not* a user transaction; a user transaction executes many mtrs.

An mtr:

1. **starts**,
2. fixes and latches pages through the buffer pool, recording each in its
   **memo** (a stack of acquired resources),
3. modifies latched pages and appends a **redo log record** for each change to
   its private log buffer,
4. **commits**.

Commit is the important protocol:

1. If the mtr modified anything, append its log records to the global redo log
   buffer in one go, obtaining a **start LSN** and **end LSN**. (Multiple records
   from one mtr are terminated by `MLOG_MULTI_REC_END`; a single record is marked
   with `MLOG_SINGLE_REC_FLAG`, so recovery applies an mtr entirely or not at
   all.)
2. For each page the mtr dirtied, set its newest modification LSN to the end LSN
   and, if it was clean, its oldest modification LSN to the start LSN and add it to
   the flush list — **while still holding the X-latch**, so that the flush list
   stays ordered.
3. Release all memo entries (latches and fixes) in reverse order.

The mtr does *not* wait for the log to reach disk. Durability of a user
transaction is achieved separately, by flushing the log up to the commit LSN at
transaction commit.

## The LSN

The **log sequence number** is a 64-bit byte offset into the conceptually infinite
redo stream. Every page remembers the LSN of its newest change in its FIL header.
LSNs order everything: flushing, checkpoints and recovery.

## Write-ahead logging

The WAL rule: **a dirty page may be written to its data file only after the redo
log has been flushed up to that page's newest modification LSN.** Together with
the commit-time log flush this gives atomicity and durability: any change on disk
is described by durable redo, and any committed transaction's changes are
recoverable from redo.

## Redo log records

Redo records are *physiological*: addressed physically to a page, but describing
the change logically within it. Each record has a type, the space id and page
number (compressed), and a type-specific body. Examples:

- `MLOG_1BYTE` / `2BYTES` / `4BYTES` / `8BYTES` — write a value at an offset,
- `MLOG_WRITE_STRING` — write a byte string at an offset,
- `MLOG_REC_INSERT`, `MLOG_REC_DELETE`, `MLOG_REC_UPDATE_IN_PLACE`,
  `MLOG_REC_CLUST_DELETE_MARK`, ... — record-level operations, which carry enough
  index information to redo themselves,
- `MLOG_PAGE_CREATE`, `MLOG_PAGE_REORGANIZE`, `MLOG_INIT_FILE_PAGE`,
- undo page operations, and file operations (`MLOG_FILE_CREATE`, rename, delete).

## Log files and checkpoints

The redo log is a fixed set of files (`ib_logfile0`, `ib_logfile1`, ...) used as a
circular buffer, written in 512-byte **log blocks**. Since the files are finite,
old log must be discarded. A **checkpoint** records an LSN such that all pages
modified before it have been flushed; redo older than the checkpoint LSN is no
longer needed. Checkpoint information is written alternately to two slots in the
first log file's header so that one is always intact.

If the log fills up faster than pages are flushed, user threads are made to
wait while the flusher advances the checkpoint ("log margin" / preflush). The chapter
[Room in the log](../log-room.html) shows how this engine keeps enough room for any number
of threads.

See [Redo log format](../on-disk/redo-log.md) for the bytes.
