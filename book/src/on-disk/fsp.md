# FSP header, extent descriptors and inodes

## File list structures

These building blocks appear throughout:

```text
 file address (6)          list base node (16)              list node (12)
 +--------+----+           +--------+--------+--------+     +--------+--------+
 |page_no |off |           |  len   | first  |  last  |     |  prev  |  next  |
 |   4    | 2  |           |   4    |   6    |   6    |     |   6    |   6    |
 +--------+----+           +--------+--------+--------+     +--------+--------+

 segment header (10): space id (4) | inode page no (4) | inode byte offset (2)
```

## FSP header (page 0, offset 38)

```text
 page off  hdr off  len  field
 --------  -------  ---  -------------------------------------------------
       38        0    4  FSP_SPACE_ID
       42        4    4  FSP_NOT_USED
       46        8    4  FSP_SIZE              current size in pages
       50       12    4  FSP_FREE_LIMIT        pages >= this are not initialised
       54       16    4  FSP_SPACE_FLAGS
       58       20    4  FSP_FRAG_N_USED       used pages in FREE_FRAG extents
       62       24   16  FSP_FREE              base: free extents
       78       40   16  FSP_FREE_FRAG         base: partially used fragment extents
       94       56   16  FSP_FULL_FRAG         base: full fragment extents
      110       72    8  FSP_SEG_ID            next segment id to assign
      118       80   16  FSP_SEG_INODES_FULL   base: inode pages with no free slot
      134       96   16  FSP_SEG_INODES_FREE   base: inode pages with free slots
      150      112       end of header (FSP_HEADER_SIZE = 112)
```

## Extent descriptors

Immediately after the header (page offset 150) come the extent descriptors,
40 bytes each, one per 64-page extent covered by this page. Page 0 describes
pages `0 .. 16383`; an `XDES` page at page `n * 16384` describes the next 16384
pages with the same layout (its FSP header area is unused).

```text
 off  len  field
 ---  ---  -------------------------------------------------------------
   0    8  XDES_ID         id of the owning segment (if state = FSEG)
   8   12  XDES_FLST_NODE  list node (in FSP_FREE / FREE_FRAG / FULL_FRAG,
                           or in the segment's FREE / NOT_FULL / FULL list)
  20    4  XDES_STATE      1 FREE, 2 FREE_FRAG, 3 FULL_FRAG, 4 FSEG
  24   16  XDES_BITMAP     2 bits per page x 64 pages
  40       end
```

Within the bitmap, page *i* of the extent uses bits `2i` (free bit: 1 = free) and
`2i + 1` (clean bit, unused). Bits are numbered from the least significant bit of
byte 0.

## Segment inode pages

An `INODE` page holds an inode-page list node at offset 38 (linking it into
`FSP_SEG_INODES_FULL` or `FREE`) and then an array of 192-byte inodes from offset
50 — 85 inodes per 16 KiB page.

```text
 off  len  field
 ---  ---  -------------------------------------------------------------
   0    8  FSEG_ID              segment id (0 = slot unused)
   8    4  FSEG_NOT_FULL_N_USED used pages in the NOT_FULL extents
  12   16  FSEG_FREE            base: extents of this segment, all pages free
  28   16  FSEG_NOT_FULL        base: partially used extents
  44   16  FSEG_FULL            base: full extents
  60    4  FSEG_MAGIC_N         97937874
  64  128  FSEG_FRAG_ARR        32 x 4-byte fragment page numbers (FIL_NULL = empty)
 192       end
```

## Walking an allocation

Allocating a page for the leaf segment of an index, in bytes:

1. Read the segment header from the root page (`PAGE_BTR_SEG_LEAF`), giving the
   inode page and offset.
2. If the inode's fragment array has fewer than 32 used slots, take a page from
   an extent on `FSP_FREE_FRAG` (or move an extent from `FSP_FREE` there), flip its
   free bit, bump `FSP_FRAG_N_USED`, and store the page number in a free fragment
   slot.
3. Otherwise take a page from an extent on `FSEG_NOT_FULL` (or move one from
   `FSEG_FREE`, or claim a new extent from `FSP_FREE` and set its `XDES_ID` and
   state `FSEG`), flip the bit and bump `FSEG_NOT_FULL_N_USED`; move the extent to
   `FSEG_FULL` if it filled up.
4. Initialise the new page (`MLOG_INIT_FILE_PAGE`).

Every one of those field changes is a redo record in the same mtr.
