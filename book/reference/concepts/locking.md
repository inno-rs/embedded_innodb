# Locking

The chapter [Locks](../locks.html) explains the idea. This page has the modes and the rules.

InnoDB has two very different kinds of mutual exclusion:

- **Latches** (mutexes and read/write locks) protect in-memory structures and pages
  for short, physical critical sections. They are not visible to users and are not
  subject to deadlock detection; correctness relies on a strict latch order.
- **Locks** protect logical data (tables and rows) for the duration of a
  transaction, and are subject to deadlock detection.

This page is about locks.

## Table locks

Modes: `IS`, `IX`, `S`, `X` and `AUTO_INC`. Before locking rows a transaction
takes an *intention* lock on the table (`IS` for shared row locks, `IX` for
exclusive ones). Compatibility follows the usual matrix: intention locks are
compatible with each other; `S` conflicts with `IX` and `X`; `X` conflicts with
everything.

## Record locks

A record lock is identified by `(space, page_no, heap_no)` — the heap number of
the record in its page. To keep memory small, InnoDB stores one lock struct per
(transaction, page, mode) with a **bitmap** indexed by heap number; setting a bit
locks that record.

Record lock flavours, ORed into the lock mode:

- **record-only** (`LOCK_REC_NOT_GAP`) — locks just the record,
- **gap** (`LOCK_GAP`) — locks the open interval *before* the record, preventing
  inserts there but not locking the record itself,
- **next-key** (the default: record + gap before it) — what a range scan under
  repeatable read takes, preventing phantoms,
- **insert intention** (`LOCK_INSERT_INTENTION`) — a gap lock requested by an
  insert; it waits for conflicting gap/next-key locks but not for other insert
  intentions, so concurrent inserts into the same gap at different positions do
  not block each other.

Locking the supremum record locks the gap at the end of a page. A locking scan locks it
on every page that it reads, and so also the gap after the last row of the table. (1.0.6
leaves these gaps open under repeatable read.)

An update or delete needs an `X` lock on its row. In 1.0.6 the caller of the API has to take
it. This engine takes it by itself if the cursor hasn't, see
[the C ABI](../api/c-abi.md#errors-invalid-arguments-and-panics).

Gap locks never conflict with each other: two transactions can hold `S`-gap and
`X`-gap on the same gap; their purpose is only to stop inserts.

## Lock inheritance on page changes

Because locks are addressed by heap number, any operation that moves records —
page splits, merges, reorganisation, deleting a record whose gap is locked —
must move or inherit the lock bitmaps to the new positions. For example, when a
record is purged, its gap locks are inherited by the next record. (1.0.6 passes only
exclusive locks on, and loses the shared ones.)

## Implicit locks

Inserts do not create lock structs. A freshly inserted record is *implicitly*
locked by the transaction whose id is in its `DB_TRX_ID`, as long as that
transaction is active. If another transaction wants to lock the record, it first
converts the implicit lock into an explicit one on the owner's behalf, then
waits.

## Waiting and deadlock detection

A lock request that conflicts with a granted lock is enqueued in *waiting* state
and the transaction's query thread is suspended. Before suspending, InnoDB runs a
depth-first search on the **waits-for graph**. If it finds a cycle — or the search
exceeds a depth or cost bound, which is treated as a deadlock — one transaction
is chosen as the victim (preferring the one that has modified fewer rows), rolled
back, and gets `DB_DEADLOCK`. Lock wait timeouts produce `DB_LOCK_WAIT_TIMEOUT`.

When locks are released at commit or rollback, waiting requests on the same
records are re-checked in queue order and granted if no longer blocked.
