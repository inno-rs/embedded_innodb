# Overview of the storage engine

InnoDB is a page-oriented, write-ahead-logged, multi-versioned B+tree storage
engine. Almost everything in it is one of a handful of ideas applied
consistently:

- **Everything is a page.** Data files are arrays of fixed-size pages (16 KiB in
  Embedded InnoDB 1.0.6). Tables, indexes, undo logs, the transaction system
  header and the data dictionary are all stored in pages.
- **Pages are only modified in memory.** A page is read into the *buffer pool*,
  latched, modified, and later written back by a background flusher.
- **Every modification is logged first.** Changes are grouped into
  *mini-transactions* (mtrs), which append *redo log records* describing physical
  page changes. A changed page may not be written to disk until the redo covering
  its changes is durable (write-ahead logging, WAL).
- **Tables are clustered indexes.** Rows live in the leaf pages of a B+tree keyed
  by the primary key. Secondary indexes store (secondary key, primary key) pairs.
- **Old versions live in undo.** Updates overwrite the row in place and write the
  previous version to an *undo log*. Consistent reads reconstruct older versions
  by following undo pointers, which is how MVCC works.
- **Row locks live in memory.** Record, gap and next-key locks are kept in a lock
  hash table keyed by page and heap number, not on disk.
- **Recovery = redo, then undo.** After a crash, redo is replayed from the last
  checkpoint to bring pages up to date, then transactions that never committed
  are rolled back using their undo logs.

```text
        application
            |
   ib_* API / cursors / tuples
            |
     row operations (insert/update/delete/select)
      |            |              |
  transactions   locks        data dictionary
      |  (undo)                   |
      +------ B+tree (btr) -------+
                  |
          index pages (page, rem)
                  |
     file space management (fsp, fut)
                  |
   mini-transactions (mtr) ---> redo log (log)
                  |
           buffer pool (buf)
                  |
           files (fil, os)
```

[The chapters](../index.html) explain these ideas one after the other. The pages of this part
have the exact rules and the limits. They describe this engine, which behaves as 1.0.6 does.
Where it doesn't, the page says so.
