# Tablespaces, pages, extents and segments

The chapter [Finding room](../space.html) shows this in motion.

## Tablespaces and files

A **tablespace** is a logical, linearly addressed array of pages identified by a
32-bit *space id*. Space 0 is the **system tablespace**; it may be made of several
files (`ibdata1`, `ibdata2`, ...) concatenated end to end. A file that is added
to the end of `data_file_path` belongs to it from the next start on. When
`file_per_table` is enabled, each table gets its own single-file tablespace
(`dbname/table.ibd`) with a non-zero space id. After a crash, new files get higher
ids than all that the log names behind the last checkpoint, also those of dropped
tables. Otherwise the next recovery could apply the changes of the old file to the
new one.

What counts is the space id in the first page, not the name of the file. A new
file is called `dbname/#ddl-<space id>.ibd` and gets the name of its table only
after the commit. RENAME TABLE renames the file after the commit, too. If the
engine stops in between, the next start renames the file, or deletes it if no
table has its space. 1.0.6 uses the name of the table at once, so after a crash
the left-over file blocks that name. It also can't open a table whose file has
another name.

A page is addressed by `(space_id, page_no)`. The file layer turns that into
"file N, byte offset `page_no_within_file * page_size`".

## Pages

The page is the unit of I/O, caching, latching and logging. Every page, whatever
its type, starts with a 38-byte **FIL header** and ends with an 8-byte **FIL
trailer**. The header records the page's own number, its space id, its type,
prev/next pointers (used by B+tree levels and some lists), the LSN of the last
change, and a checksum; the trailer repeats part of the LSN and an old-style
checksum so torn writes can be detected. See
[FIL header and trailer](../on-disk/fil-page.md).

Important page types in 1.0.6 include index pages (`FIL_PAGE_INDEX`), undo log
pages, segment inode pages, the insert-buffer bitmap and free list pages, the
transaction system page, the file space header page (`FIL_PAGE_TYPE_FSP_HDR`),
extent descriptor pages (`FIL_PAGE_TYPE_XDES`), and BLOB pages for externally
stored columns.

## Extents

Allocating one page at a time would scatter an index all over the file. InnoDB
therefore groups pages into **extents** of 64 contiguous pages (1 MiB at 16 KiB
pages). Each extent has a 40-byte **extent descriptor** (XDES) holding:

- the id of the segment that owns it (if any),
- a list node linking it into one of several lists,
- a state (free, free-fragment, full-fragment, or owned by a segment),
- a bitmap with 2 bits per page, of which only the "free" bit is used.

Descriptors are stored in the space header page (page 0) for the first extents,
and on a dedicated XDES page every `page_size` pages thereafter (every 16384
pages at 16 KiB).

## The space header

Page 0 of every tablespace holds the **FSP header**: the space id, the current
size in pages, the *free limit* (pages beyond it have not been initialised), and
the base nodes of the space-level extent lists:

- `FSP_FREE` — extents with no pages in use,
- `FSP_FREE_FRAG` — extents used for individual "fragment" pages, with some
  pages still free,
- `FSP_FULL_FRAG` — fragment extents with no free pages,
- `FSP_SEG_INODES_FULL` / `FSP_SEG_INODES_FREE` — inode pages that are full / have
  free slots,

plus a counter used to hand out new segment ids.

## Segments

A **segment** (file segment, `fseg`) is a set of pages that grow together. Each
B+tree uses two segments: one for leaf pages and one for non-leaf pages, so that
leaf pages end up physically clustered. Undo logs and rollback segments are
segments too.

A segment is described by an **inode**, stored in a slot of a segment inode page.
The inode holds:

- the segment id,
- three extent lists owned by the segment: `FREE`, `NOT_FULL`, `FULL`,
- a count of used pages in the not-full extents,
- a magic number,
- an array of 32 **fragment page** slots.

The first 32 pages of a segment are allocated one at a time as fragment pages
from the space's `FREE_FRAG` extents. Only after that does the segment start
claiming whole extents for itself. This keeps tiny tables tiny.

A segment is referenced from elsewhere by a 10-byte **segment header**: (space id,
inode page number, byte offset of the inode). The B+tree root page stores the
segment headers for its leaf and non-leaf segments.

## File-based lists

All of these lists (extent lists, inode page lists, undo page lists) are
**doubly linked lists stored inside pages**. A list *base node* (16 bytes) holds a
length and first/last addresses; each *node* (12 bytes) holds prev/next
addresses. An address is a `(page_no, byte_offset)` pair; the space is implied.
Manipulating such a list touches several pages and must be done inside a single
mini-transaction.

## Growing the space

When the free lists run dry, the space is extended: the file is enlarged (page by
page below half an extent, then by one extent at a time, and by four from 32
extents on), the size field
in the header is bumped, and the new extents are initialised and put on
`FSP_FREE` as the free limit advances. The file takes the disk space for
all of its pages when it grows, not when they are written, so a table that finds no
space gets `DB_OUT_OF_FILE_SPACE` at once.
