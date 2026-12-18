use std::{
    mem::discriminant,
    sync::{Arc, Mutex, RwLock},
};

use crate::{
    btr::{btr0btr::BTree, btr0cur::BTreeCursor},
    buf::{
        buf0buf::BufPool,
        buf0types::{BUF_GET_ALWAYS, BufBlock, BufPage, Request},
    },
    data::data0types::{
        DATA_NOT_NULL, DField, DFieldBuilder, DTYPE_DECIMAL, DTYPE_DOUBLE,
        DTYPE_FLOAT, DTYPE_INT, DTYPE_INT_UNSIGNED, DTYPE_VARCHAR, DTuple,
        DTupleBuilder, DType,
    },
    dict::dict0types::{Column, Field, Index},
    innodb::innodb0types::DbErr,
    innodb::innodb0types::{
        PageId, PageNo, SpaceId, UNIV_PAGE_SIZE, UNIV_SQL_NULL,
    },
    lock::lock0lock::LockSys,
    mach::mach0data::mach_write_to_4,
    mtr::{
        mtr0mtr::Mtr,
        mtr0types::{FixMode, MemoSlot},
    },
    page::{
        page0cur::{
            PAGE_CUR_LE, PageCur, with_index_page, with_index_page_mut,
        },
        page0page::{IndexPage, PAGE_INFIMUM, page_copy_rec_list_end},
        page0types::Page,
    },
    rem::rem0rec::Record,
    srv::srv0srv::Config,
    sync::sync0rw::ReadWriteLatch,
    ut::{
        ut0dbg::{ut_a, ut_ad},
        ut0rnd::ut_next_seed,
        ut0ut::{all_equal_by, random_string_with_seed},
    },
};

/// A test index page in a block that owns its frame.
pub struct OwningPage {
    /// The block holding the page.
    pub buf_block: Arc<RwLock<BufBlock>>,
}

impl OwningPage {
    /// Runs `f` on the index page under the block's read latch.
    pub fn with_page<R>(
        &self,
        f: impl FnOnce(&IndexPage<&[u8]>) -> Result<R, DbErr>,
    ) -> R {
        with_index_page(&self.buf_block, f).expect("test page is valid")
    }

    /// Runs `f` on the index page under the block's write latch.
    pub fn with_page_mut<R>(
        &self,
        f: impl FnOnce(&mut IndexPage<&mut [u8]>) -> Result<R, DbErr>,
    ) -> R {
        with_index_page_mut(&self.buf_block, f).expect("test page is valid")
    }

    /// A copy of the `n`th user record, owning a snapshot of the page.
    pub fn user_record(&self, n: usize) -> Record<Vec<u8>> {
        let (bytes, off) = self.with_page(|p| {
            Ok((p.as_bytes().to_vec(), p.page_get_user_records()?[n]))
        });
        Record::new_checked(bytes, off).expect("test record is valid")
    }

    /// A copy of the first user record; see [`OwningPage::user_record`].
    pub fn first_user_record(&self) -> Record<Vec<u8>> {
        self.user_record(0)
    }

    /// The user records of the page, in list order.
    pub fn user_records(&self) -> Vec<usize> {
        self.with_page(|p| p.page_get_user_records())
    }
}

/// A test handle on the index page of a block.
///
/// Every call latches the block for that call only; records are addressed
/// by offset. [`BlockPage::record`] returns an owned snapshot.
#[derive(Clone)]
pub struct BlockPage(pub Arc<RwLock<BufBlock>>);

impl BlockPage {
    pub fn of(block: &Arc<RwLock<BufBlock>>) -> Self {
        BlockPage(block.clone())
    }

    /// Creates an empty index page in `block`.
    pub fn create(block: &Arc<RwLock<BufBlock>>, index: &Index) -> Self {
        {
            let mut g = block.write().unwrap();
            IndexPage::page_create(g.page_mut(), index)
                .expect("page sized frame");
        }
        BlockPage(block.clone())
    }

    /// Copies the records from `off` to the end of this page to the end of
    /// the page in `dest`.
    pub fn copy_rec_list_end(
        &self,
        dest: &Arc<RwLock<BufBlock>>,
        off: usize,
        index: &Index,
    ) {
        let src_g = self.0.read().unwrap();
        let mut dst_g = dest.write().unwrap();
        let src = IndexPage::new_checked(src_g.bytes()).expect("src page");
        let mut dst =
            IndexPage::new_checked(dst_g.bytes_mut()).expect("dest page");
        page_copy_rec_list_end(&src, &mut dst, off, index).expect("copy fits");
    }

    /// The heap number of the record at `off`.
    pub fn heap_no(&self, off: usize) -> usize {
        self.with(|p| Ok(p.rec(off)?.rec_get_heap_no()))
    }

    /// Runs `f` on the index page under the block's read latch.
    pub fn with<R>(
        &self,
        f: impl FnOnce(&IndexPage<&[u8]>) -> Result<R, DbErr>,
    ) -> R {
        with_index_page(&self.0, f).expect("test page is valid")
    }

    /// Runs `f` on the index page under the block's write latch.
    pub fn with_mut<R>(
        &self,
        f: impl FnOnce(&mut IndexPage<&mut [u8]>) -> Result<R, DbErr>,
    ) -> R {
        with_index_page_mut(&self.0, f).expect("test page is valid")
    }

    /// Runs `f` on the FIL page under the block's write latch.
    pub fn with_page_mut<R>(
        &self,
        f: impl FnOnce(&mut Page<&mut [u8]>) -> R,
    ) -> R {
        let mut g = self.0.write().unwrap();
        f(&mut g.page_mut())
    }

    /// A snapshot of the FIL page.
    pub fn page(&self) -> Page<Vec<u8>> {
        Page::new_checked(self.0.read().unwrap().bytes().to_vec())
            .expect("page sized frame")
    }

    /// An owned snapshot of the record at `off`.
    pub fn record(&self, off: usize) -> Record<Vec<u8>> {
        let bytes = self.0.read().unwrap().bytes().to_vec();
        Record::new_checked(bytes, off).expect("test record is valid")
    }

    pub fn page_get_infimum_rec(&self) -> usize {
        PAGE_INFIMUM
    }

    pub fn page_get_n_recs(&self) -> usize {
        self.with(|p| Ok(p.page_get_n_recs()))
    }

    pub fn page_validate(&self) -> bool {
        self.with(|p| Ok(p.page_validate()))
    }

    pub fn page_get_data_size(&self) -> usize {
        self.with(|p| Ok(p.page_get_data_size()))
    }

    pub fn page_get_max_insert_size(&self, n_recs: usize) -> usize {
        self.with(|p| Ok(p.page_get_max_insert_size(n_recs)))
    }

    pub fn page_get_user_records(&self) -> Vec<usize> {
        self.with(|p| p.page_get_user_records())
    }

    pub fn page_get_rec_index(&self, off: usize) -> usize {
        self.with(|p| p.page_get_rec_index(off))
    }

    pub fn page_get_rec_size_from_start_to_rec(&self, index: usize) -> usize {
        self.with(|p| p.page_get_rec_size_from_start_to_rec(index))
    }

    pub fn page_get_rec_size_from_rec_to_end(&self, index: usize) -> usize {
        self.with(|p| p.page_get_rec_size_from_rec_to_end(index))
    }

    pub fn page_get_page_id(&self) -> PageId {
        self.with(|p| Ok(p.page_get_page_id()))
    }

    pub fn page_get_space_id(&self) -> SpaceId {
        self.with(|p| Ok(p.page_get_space_id()))
    }

    pub fn page_get_fil_offset(&self) -> PageNo {
        self.with(|p| Ok(p.page_get_fil_offset()))
    }

    /// Field `n` of the record at `off`, as a string.
    pub fn rec_data(&self, off: usize, n: usize) -> String {
        self.with(|p| {
            Ok(p.rec(off)?
                .rec_get_data(n)
                .expect("field exists")
                .data_or_panic())
        })
    }
}

/// Enum representing different field types that can be used in test data.
///
/// This enum is used to specify the type of field to create when generating
/// test data structures.
#[derive(Debug, Clone)]
pub enum FieldType {
    /// Signed 32-bit integer
    Int(Option<i32>),
    IntNullable(Option<i32>),
    /// Unsigned 64-bit integer
    UnsignedInt(Option<u64>),
    /// Binary data
    Binary(Option<Vec<u8>>),
    /// Variable-length string
    String(Option<String>),
    StringNullable,
    /// Decimal number
    Decimal(Option<String>),
    /// Single-precision floating point number
    Float(Option<f32>),
    FloatNullable(Option<f32>),
    /// Double-precision floating point number
    Double(Option<f64>),
    DoubleNullable(Option<f64>),
}

/// Create records.
///
/// # Arguments
///
/// `n`: Number of records.
/// `fields`: Type of field in each record.
///
/// # Returns
///
/// `OwningPage`: A page that contains the newly created records.
pub fn create_records(n: usize, fields: Vec<FieldType>) -> OwningPage {
    let owning_page = create_raw_page();
    create_records_in_page(
        n,
        fields,
        Arc::new(Index::new(PageId::dummy())),
        owning_page.buf_block.clone(),
    );
    owning_page
}

/// Creates and inserts records into a page.
///
/// This function creates a specified number of data tuples with the given field types
/// and inserts them into the provided page. It uses a page cursor to insert each tuple
/// at the appropriate position in the page.
///
/// # Arguments
///
/// * `n` - The number of records to create and insert
/// * `fields` - The field types for each record
/// * `index` - The index associated with the page
/// * `buf_block` - The buffer block containing the page
pub fn create_records_in_page(
    n: usize,
    fields: Vec<FieldType>,
    index: Arc<Index>,
    buf_block: Arc<RwLock<BufBlock>>,
) {
    let dtuples = create_dtuples(n, fields);

    let mut page_cur = PageCur::new(Some(PAGE_INFIMUM), buf_block);

    let mut mtr = Mtr::new();
    for dtuple in dtuples {
        page_cur
            .page_cur_tuple_insert(&dtuple, &index, 0, &mut mtr)
            .expect("test insert");
        page_cur.page_cur_move_to_next().expect("test page is valid");
    }
}

/// Creates a new empty page for testing purposes.
///
/// The page lives in a block that owns its frame; it is created as an empty
/// index page.
///
/// # Returns
///
/// An `OwningPage` holding the block.
// TODO(buf-rewrite): buffer pool types are shared via Arc but are not
// Send/Sync; revisit when the buf layer is rewritten.
#[allow(clippy::arc_with_non_send_sync)]
pub fn create_raw_page() -> OwningPage {
    let buf_block =
        Arc::new(RwLock::new(BufBlock::new_owned(BufPage::dummy())));

    // Set the back-pointer on the block's BufPage.
    {
        let mut g = buf_block.write().unwrap();
        g.buf_block_get_page_mut()
            .set_buf_block_ref(Arc::downgrade(&buf_block));
    }

    let index = Index::new(PageId::dummy());
    {
        let mut g = buf_block.write().unwrap();
        IndexPage::page_create(g.page_mut(), &index)
            .expect("page sized frame");
    }

    OwningPage { buf_block }
}

/// Create a zeroed page buffer for an fseg inode page.
pub fn create_fseg_inode_page() -> Vec<u8> {
    vec![0u8; UNIV_PAGE_SIZE]
}

/// Creates a specified number of data tuples for testing purposes.
///
/// This function generates `n` data tuples, each with fields of the types specified
/// in the `fields` parameter.
/// Each tuple is wrapped in an `OwningDTuple` to ensure
/// the data remains valid for the lifetime of the tuple.
///
/// # Arguments
///
/// * `n` - The number of data tuples to create
/// * `fields` - A vector of field types to include in each tuple
///
/// # Returns
///
/// A vector of `OwningDTuple` instances, each containing a data tuple with
/// fields of the specified types.
pub fn create_dtuples(n: usize, fields: Vec<FieldType>) -> Vec<DTuple> {
    (0..n)
        .map(|_| -> DTuple {
            let dfields: Vec<DField> =
                fields.iter().map(create_dfield).collect();

            DTupleBuilder::default()
                .info_bits(0)
                .n_fields(dfields.len())
                .n_fields_cmp(dfields.len())
                .fields(dfields)
                .build()
                .unwrap()
        })
        .collect()
}

/// Creates data tuples from a chunk of input data.
///
/// This function takes a vector of arrays of field types and converts each array
/// into a data tuple. It first validates that all fields in each row have the same type,
/// then creates a data tuple for each row by mapping each field to a DField.
///
/// # Arguments
///
/// * `input_data` - A vector of arrays of field types, where each array represents a row
///
/// # Returns
///
/// A vector of data tuples created from the input data
///
/// # Panics
///
/// Panics if a row contains fields of different types
pub fn create_dtuples_from_input_data_chunk<const N: usize>(
    input_data: Vec<[FieldType; N]>,
) -> Vec<DTuple> {
    for (i, row) in input_data.iter().enumerate() {
        let expected = discriminant(&row[0]);

        for (j, field) in row.iter().enumerate() {
            ut_a!(
                discriminant(field) == expected,
                "Row {i} has inconsistent field type at column {j}"
            );
        }
    }

    input_data.iter().map(create_dtuple).collect()
}

/// Creates a data tuple from an array of field types for testing purposes.
///
/// This function builds a data tuple (DTuple) by converting each field type in the input array
/// to a data field (DField) using the `create_dfield` function. The resulting DTuple contains
/// all the fields with appropriate test data.
///
/// # Arguments
/// * `fields` - An array of field types that will be converted to data fields
///
/// # Returns
/// * A new DTuple containing the specified fields
pub fn create_dtuple<const N: usize>(fields: &[FieldType; N]) -> DTuple {
    let dfields: Vec<DField> = fields.iter().map(create_dfield).collect();

    DTupleBuilder::default()
        .info_bits(0)
        .n_fields(dfields.len())
        .n_fields_cmp(dfields.len())
        .fields(dfields)
        .build()
        .unwrap()
}

/// Creates a data field of the specified type for testing purposes.
///
/// This function generates a data field with appropriate test data based on the
/// specified field type. The field is wrapped in an `OwningDField` to ensure
/// the data remains valid for the lifetime of the field.
///
/// # Arguments
///
/// * `field_type` - The type of field to create
///
/// # Returns
///
/// An `OwningDField` instance containing the newly created field with test data.
pub fn create_dfield(field_type: &FieldType) -> DField {
    match field_type {
        FieldType::Int(i) => {
            // INT (signed 32-bit), value = 0x12345678 = 305419896

            let data = i
                .or(Some(305419896))
                .map(|a| {
                    let mut buf = vec![0u8; a.to_le_bytes().len()];
                    mach_write_to_4(&mut buf, a as u32);
                    buf
                })
                .unwrap();

            let len = data.len();
            let mut typ = DTYPE_INT.clone();
            typ.pr_type |= DATA_NOT_NULL;

            DFieldBuilder::default()
                .data(data)
                .len(len)
                .dtype(typ)
                .build()
                .unwrap()
        }
        FieldType::IntNullable(ni) => {
            let data = ni
                .map(|a| {
                    let mut buf = vec![0u8; a.to_le_bytes().len()];
                    mach_write_to_4(&mut buf, a as u32);
                    buf
                })
                .unwrap_or(vec![]);

            let len = if data.is_empty() { UNIV_SQL_NULL } else { data.len() };
            let mut typ = DTYPE_INT.clone();
            if len != UNIV_SQL_NULL {
                typ.pr_type |= DATA_NOT_NULL;
            }

            DFieldBuilder::default()
                .data(data)
                .len(len)
                .dtype(typ)
                .build()
                .unwrap()
        }
        FieldType::UnsignedInt(ui) => {
            let data = (*ui)
                .map(|a| a.to_le_bytes().to_vec())
                .unwrap_or(vec![1, 0, 0, 0, 0, 0, 0, 0]);
            let len = data.len();
            let mut typ = DTYPE_INT_UNSIGNED.clone();
            typ.pr_type |= DATA_NOT_NULL;

            DFieldBuilder::default()
                .data(data)
                .len(len)
                .dtype(typ)
                .build()
                .unwrap()
        }
        FieldType::Binary(bin) => {
            // BINARY(5), value = 01 02 03 04 05
            let data =
                bin.clone().unwrap_or(vec![0x01, 0x02, 0x03, 0x04, 0x05]);
            let len = data.len();
            let mut typ = DTYPE_VARCHAR.clone();
            typ.pr_type |= DATA_NOT_NULL;

            DFieldBuilder::default()
                .data(data)
                .len(len)
                .dtype(typ)
                .build()
                .unwrap()
        }
        FieldType::StringNullable => {
            let len = UNIV_SQL_NULL;
            let typ = DTYPE_VARCHAR.clone();

            DFieldBuilder::default()
                .data(vec![])
                .len(len)
                .dtype(typ)
                .build()
                .unwrap()
        }
        FieldType::String(s) => {
            let data = s
                .clone()
                .unwrap_or("hello varchar".to_string())
                .as_bytes()
                .to_vec();
            let len = data.len();
            let mut typ = DTYPE_VARCHAR.clone();
            typ.pr_type |= DATA_NOT_NULL;

            DFieldBuilder::default()
                .data(data)
                .len(len)
                .dtype(typ)
                .build()
                .unwrap()
        }
        FieldType::Decimal(d) => {
            let data = d
                .clone()
                .map(|a| a.as_bytes().to_vec())
                .unwrap_or(b"1234.5678".to_vec());

            let len = data.len();
            let mut typ = DTYPE_DECIMAL.clone();
            typ.pr_type |= DATA_NOT_NULL;

            DFieldBuilder::default()
                .data(data)
                .len(len)
                .dtype(typ)
                .build()
                .unwrap()
        }
        FieldType::Float(f) => {
            // FLOAT, value = 3.14f32 → 0x40490FDB (little-endian)
            let data = f
                .map(|a| a.to_le_bytes().to_vec())
                .unwrap_or(vec![0x40, 0x49, 0x0F, 0xDB]);

            let len = data.len();
            let mut typ = DTYPE_FLOAT.clone();
            typ.pr_type |= DATA_NOT_NULL;

            DFieldBuilder::default()
                .data(data)
                .len(len)
                .dtype(typ)
                .build()
                .unwrap()
        }
        FieldType::FloatNullable(f) => {
            let data = f.map(|a| a.to_le_bytes().to_vec()).unwrap_or(vec![]);

            let len = if data.is_empty() { UNIV_SQL_NULL } else { data.len() };
            let mut typ = DTYPE_FLOAT.clone();
            if len != UNIV_SQL_NULL {
                typ.pr_type |= DATA_NOT_NULL;
            }

            DFieldBuilder::default()
                .data(data)
                .len(len)
                .dtype(typ)
                .build()
                .unwrap()
        }
        FieldType::Double(d) => {
            // DOUBLE, value = 3.14f64 → 0x40091EB851EB851F
            let data = d.map(|a| a.to_le_bytes().to_vec()).unwrap_or(vec![
                0x40, 0x09, 0x1E, 0xB8, 0x51, 0xEB, 0x85, 0x1F,
            ]);

            let len = data.len();
            let mut typ = DTYPE_DOUBLE.clone();
            typ.pr_type |= DATA_NOT_NULL;

            DFieldBuilder::default()
                .data(data)
                .len(len)
                .dtype(typ)
                .build()
                .unwrap()
        }
        FieldType::DoubleNullable(d) => {
            let data = d.map(|a| a.to_le_bytes().to_vec()).unwrap_or(vec![]);

            let len = if data.is_empty() { UNIV_SQL_NULL } else { data.len() };
            let mut typ = DTYPE_DOUBLE.clone();
            if !data.is_empty() {
                typ.pr_type |= DATA_NOT_NULL;
            }

            DFieldBuilder::default()
                .data(data)
                .len(len)
                .dtype(typ)
                .build()
                .unwrap()
        }
    }
}

/// Create new fields for index.
///
/// # Arguments
///
/// `n`: The total number of fields.
///
/// # Returns
///
/// `Vec<Field>` containing all the newly created fields.
pub fn create_new_fields(n: usize) -> Vec<Field> {
    let mut fields = Vec::<Field>::new();
    for i in 0..n {
        fields.push(Field {
            col: Arc::new(Mutex::new(Column {
                name: "".to_string(),
                index: 0,
                ord_part: 0,
                dtype: DType {
                    m_type: 0,
                    len: 0,
                    pr_type: 0,
                    mb_min_len: 0,
                    mb_max_len: 0,
                },
            })),
            name: "".to_string(),
            prefix_length: 0,
            fixed_length: 0,
        });
    }

    fields
}

/// Function to add some pages to the buffer pool.
///
/// This function initializes the buffer pool with a specified number of pages,
/// creates pages with unique space and page IDs, and verifies that the pages
/// can be retrieved from the buffer pool.
///
/// # Arguments
///
/// `space_id` - The space ID to use for creating pages
/// * `buf_pool` - The buffer pool to add blocks to
/// * `count` - The number of blocks to add to the buffer pool
/// * `free_page_count` - The number of free pages
///
pub fn create_blocks_in_buf_pool(
    space_id: SpaceId,
    buf_pool: Arc<BufPool>,
    count: usize,
    free_page_count: usize,
) {
    let mut mtr = Mtr::new();
    mtr.start();

    // Add some pages, and then retry creating.
    let total_pages = count + free_page_count;
    buf_pool.open((total_pages) * UNIV_PAGE_SIZE);
    ut_ad!(buf_pool.get_free_list_size() == total_pages);
    ut_ad!(buf_pool.get_curr_size() == total_pages);

    for i in 0..count as PageNo {
        let resp = buf_pool.create(space_id, i, &mut mtr);
        ut_ad!(resp.is_some());
    }

    ut_ad!(buf_pool.get_free_list_size() == free_page_count);

    let mut prev_frame_address: Option<usize> = None;
    for i in 0..count as PageNo {
        let buf_block = buf_pool.get(Request {
            rw_latch: ReadWriteLatch::NoLatch,
            page_id: PageId { space_id, page_no: i },
            mode: BUF_GET_ALWAYS,
            mtr: &mut mtr,
        });

        if let Some(frame_address) = prev_frame_address {
            let current_address =
                buf_block.as_ref().unwrap().read().unwrap().frame_addr();
            ut_ad!(current_address == frame_address + UNIV_PAGE_SIZE);
        }

        prev_frame_address
            .replace(buf_block.as_ref().unwrap().read().unwrap().frame_addr());

        ut_ad!(
            buf_block.is_some(),
            "Failed to get page for space_id: {}, page_no: {}",
            i,
            i
        );
    }
}

/// Fills a buffer block with uniform data for testing purposes.
///
/// This function populates a buffer block with a large number of records containing
/// random string data. It creates a B-tree cursor, positions it at the infimum record,
/// generates random string data, creates data tuples from this data, and inserts them
/// into the B-tree using optimistic insert.
///
/// # Arguments
/// * `btree` - The B-tree to insert records into
/// * `buf_block` - The buffer block to fill with data
/// * `buf_pool` - The buffer pool for managing pages
/// * `lock_sys` - The lock system for managing locks
/// * `seed` - A seed value for random string generation
///
pub fn fill_block_with_uniform_data(
    btree: Arc<BTree>,
    buf_block: Arc<RwLock<BufBlock>>,
    buf_pool: Arc<BufPool>,
    lock_sys: Arc<Mutex<LockSys>>,
    seed: u64,
) {
    let record = PAGE_INFIMUM;
    ut_ad!(
        with_index_page(&buf_block, |p| Ok(p.page_validate()))
            .unwrap_or(false)
    );

    let mut btr_cur = BTreeCursor::new(
        btree.clone(),
        btree.get_index().clone(),
        buf_pool,
        lock_sys,
    );
    btr_cur.position(record, buf_block.clone());

    let low_limit = 0;
    let up_limit = 725;
    let mut input: Vec<[FieldType; 1]> = vec![];
    let mut current_seed = seed;
    for _ in low_limit..up_limit {
        let str = random_string_with_seed(15, current_seed);
        input.push([FieldType::String(Some(str))]);

        current_seed = ut_next_seed(current_seed);
    }

    let mut dtuples = create_dtuples_from_input_data_chunk(input);

    let mut mtr = Mtr::new();
    mtr.start();
    mtr.memo_push(MemoSlot::PageFix(
        PageId { space_id: 0, page_no: 0 },
        FixMode::Exclusive,
    ));

    for dtuple in dtuples.iter_mut() {
        btr_cur
            .search_to_nth_level(0, dtuple, PAGE_CUR_LE, 0, &mut mtr)
            .expect("test search");

        let result = btr_cur.optimistic_insert(0, dtuple, 0, &mut mtr);

        if result.is_err() {
            break;
        }
    }

    let sizes = with_index_page(&buf_block, |p| {
        p.page_get_user_records()?
            .into_iter()
            .map(|off| Ok(p.rec(off)?.rec_offs_size()))
            .collect::<Result<Vec<_>, DbErr>>()
    })
    .expect("test page is valid");

    ut_ad!(all_equal_by(&sizes, |a: &usize, b: &usize| a == b));
}

/// Fills a buffer block with uniform data for testing purposes, but also makes it fragmented in the process.
///
/// To make the block fragmented, we add two records and delete one of them.
/// Since the deleted record space goes back to free list, the block becomes fragmented.
///
/// # Arguments
/// * `btree` - The B-tree to insert records into
/// * `buf_block` - The buffer block to fill with data
/// * `buf_pool` - The buffer pool for managing pages
/// * `lock_sys` - The lock system for managing locks
/// * `seed` - A seed value for random string generation
///
pub fn make_block_fragmented(
    btree: Arc<BTree>,
    buf_block: Arc<RwLock<BufBlock>>,
    buf_pool: Arc<BufPool>,
    lock_sys: Arc<Mutex<LockSys>>,
    seed: u64,
) {
    let record = PAGE_INFIMUM;
    ut_ad!(
        with_index_page(&buf_block, |p| Ok(p.page_validate()))
            .unwrap_or(false)
    );

    let mut btr_cur = BTreeCursor::new(
        btree.clone(),
        btree.get_index().clone(),
        buf_pool.clone(),
        lock_sys,
    );
    btr_cur.position(record, buf_block.clone());

    let low_limit = 0;
    let up_limit = 725;
    let mut input: Vec<[FieldType; 1]> = vec![];
    let mut current_seed = seed;
    for i in low_limit..up_limit {
        let str = random_string_with_seed((i + 1) % 100, current_seed);
        input.push([FieldType::String(Some(str))]);

        current_seed = ut_next_seed(current_seed);
    }

    let mut dtuples = create_dtuples_from_input_data_chunk(input);

    let mut mtr = Mtr::new();
    mtr.start();
    mtr.memo_push(MemoSlot::PageFix(
        PageId { space_id: 0, page_no: 0 },
        FixMode::Exclusive,
    ));

    for (i, dtuple) in dtuples.iter_mut().enumerate() {
        btr_cur
            .search_to_nth_level(0, dtuple, PAGE_CUR_LE, 0, &mut mtr)
            .expect("test search");

        let result = btr_cur.optimistic_insert(0, dtuple, 0, &mut mtr);

        // we delete every other rec to make it fragmented
        if i % 2 == 0 {
            let user_records = || {
                with_index_page(&buf_block, |p| p.page_get_user_records())
                    .expect("test page is valid")
            };
            let old_recs = user_records();

            let mut page_cur = PageCur::new(None, buf_block.clone());
            page_cur.page_cur_move_to_next().expect("test page is valid");

            page_cur.page_cur_delete_rec(None).expect("test delete");

            let new_recs = user_records();

            ut_ad!(old_recs.len() == new_recs.len() + 1);
        }

        if result.is_err() {
            break;
        }
    }
}

/// Creates a fresh, per-test temporary directory and a server `Config`
/// whose `data_home` and `log_dir` point into it, so tests that create
/// files never collide with each other (or with other `cargo test` runs).
///
/// The directory is removed when the returned `TempDir` is dropped, so
/// keep it alive for as long as files in it are used.
pub fn temp_data_home() -> (tempfile::TempDir, Arc<Config>) {
    let dir = tempfile::tempdir().expect("failed to create temp dir");
    // `Fil::make_ibd_filename` concatenates data_home and the file name.
    let home = format!("{}/", dir.path().display());
    let config = Config {
        data_home: home.clone(),
        log_dir: home,
        ..Default::default()
    };
    (dir, Arc::new(config))
}
