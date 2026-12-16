# fsp: space management

See [Tablespaces, pages, extents and segments](../concepts/tablespaces.md) for
concepts and [FSP header, extent descriptors and inodes](../on-disk/fsp.md) for
bytes.

## Current state

`src/fsp/fsp0fsp.rs` is large and in two halves:

- **Layout views (keep).** `FspHeaderPage`, `ExtentDescriptor`, `FSegInode` and
  `FSegInodePage` are typed views over page bytes: get/set the FSP header fields,
  compute descriptor positions (`xdes_calc_descriptor_index`), read and flip XDES
  bitmap bits, count used/free pages, find free fragment slots, walk inode page
  lists, plus helpers to parse and write file-list base nodes and nodes.
- **Allocation logic (rewrite on top of the new mtr).** `Fsp` (holding
  `Arc<BufPool>` and `Arc<Mutex<Fil>>`) implements header initialisation,
  `try_extend_data_file`, extent allocation from `FSP_FREE`,
  `fseg_alloc_free_page_general`, page freeing and list maintenance. These paths
  fetch pages through the current `BufPool::get` and write through raw frames, so
  they are not redo-logged and inherit the buffer pool issues described in
  [buf](buf.md).

The module-level doc comment in `fsp0fsp.rs` describes header fields as
little-endian; that is incorrect for 1.0.6, where all fields are big-endian.

## Target design

- Views become `FspHeader<'g>`, `Xdes<'g>`, `Inode<'g>` borrowing from a page guard
  for reads, and from a `PageWriter` for writes, so every field update emits redo.
- All space-level operations take `&mut Mtr` and an X-latched FSP header page; the
  space latch (`fil_space_t::latch` in C) is acquired first in latch order.
- Operations, matching 1.0.6 semantics:
  - `fsp_header_init(space, size, mtr)`
  - `fsp_alloc_free_extent`, `fsp_alloc_free_page`, `fsp_free_page`,
    `fsp_free_extent`
  - `fseg_create(space, page, byte_offset, mtr) -> SegHeader`
  - `fseg_alloc_free_page_general(seg, hint, direction, mtr) -> PageNo`, honouring
    the "first 32 pages are fragment pages" rule and hint/direction heuristics
  - `fseg_free_page`, `fseg_free_step` (incremental segment drop)
  - space extension with the 1.0.6 growth policy and `fsp_reserve_free_extents`
    for operations that must not run out of space midway (B+tree splits).
