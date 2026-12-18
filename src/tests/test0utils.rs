use std::{
    mem::discriminant,
    sync::{Arc, Mutex, RwLock},
};

use crate::{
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
    innodb::innodb0types::{
        PageId, PageNo, SpaceId, UNIV_PAGE_SIZE, UNIV_SQL_NULL,
    },
    mach::mach0data::mach_write_to_4,
    mtr::mtr0mtr::Mtr,
    page::{
        page0cur::page_cur_tuple_insert,
        page0page::{
            IndexPage, page_create, page_get_infimum_rec, page_get_user_recs,
            page_validate,
        },
    },
    rem::{
        rem0rec::{RecOffsets, rec_get_offsets},
        rem0types::{FieldDef, IndexDef},
    },
    srv::srv0srv::Config,
    sync::sync0rw::ReadWriteLatch,
    ut::ut0dbg::{ut_a, ut_ad},
};

/// A test index page in a block that owns its frame.
pub struct OwningPage {
    /// The block holding the page.
    pub buf_block: Arc<RwLock<BufBlock>>,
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

/// A test index page built with the page cursor: a frame and the
/// index describing its records.
pub struct TestPage {
    /// The page frame.
    pub frame: Vec<u8>,
    /// The record descriptor.
    pub index: IndexDef,
}

impl TestPage {
    /// The user records in key order.
    pub fn user_records(&self) -> Vec<usize> {
        page_get_user_recs(&self.frame).expect("test page is valid")
    }

    /// The `n`th user record.
    pub fn user_record(&self, n: usize) -> usize {
        self.user_records()[n]
    }

    /// The first user record.
    pub fn first_user_record(&self) -> usize {
        self.user_record(0)
    }

    /// The offsets of the record at `rec`.
    pub fn offsets(&self, rec: usize) -> RecOffsets {
        rec_get_offsets(&self.frame, rec, &self.index, usize::MAX)
            .expect("test record is valid")
    }

    /// Checks the page with `page_validate`.
    pub fn validate(&self) {
        page_validate(&self.frame, &self.index)
            .unwrap_or_else(|e| panic!("page_validate: {e}"));
    }
}

/// The record descriptor of an index whose fields have the types of the
/// fields of `tuple` (all fields unique).
pub fn index_def_for(tuple: &DTuple, comp: bool) -> IndexDef {
    let fields = tuple.fields[..tuple.n_fields]
        .iter()
        .map(|f| {
            let t = &f.dtype;
            let len = if f.len == UNIV_SQL_NULL {
                t.len
            } else {
                t.len.max(f.len as u16)
            };
            FieldDef::new(t.m_type, t.pr_type as u32, len, comp)
        })
        .collect::<Vec<_>>();
    let n = fields.len();
    IndexDef::new(1, 0, 3, comp, 0, n, fields)
}

/// Creates a page of the given format holding `n` records with fields of
/// the given types, inserted in list order after each other.
pub fn create_records_fmt(
    n: usize,
    fields: Vec<FieldType>,
    comp: bool,
) -> TestPage {
    let dtuples = create_dtuples(n.max(1), fields);
    let index = index_def_for(&dtuples[0], comp);
    let mut frame = vec![0u8; UNIV_PAGE_SIZE];
    page_create(&mut frame, comp).expect("page sized frame");
    let mut cur = page_get_infimum_rec(&frame);
    for dtuple in dtuples.iter().take(n) {
        cur = page_cur_tuple_insert(&mut frame, cur, &index, dtuple, 0)
            .expect("test insert")
            .expect("test record fits");
    }
    TestPage { frame, index }
}

/// [`create_records_fmt`] for a REDUNDANT page.
pub fn create_records(n: usize, fields: Vec<FieldType>) -> TestPage {
    create_records_fmt(n, fields, false)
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

/// A two-field index for page and B-tree tests: `INT UNSIGNED NOT NULL`
/// key, `VARCHAR(400)` nullable value; one unique field.
pub fn kv_index(comp: bool) -> IndexDef {
    use crate::data::data0types::{
        DATA_INT, DATA_NOT_NULL, DATA_UNSIGNED, DATA_VARCHAR,
    };
    IndexDef::new(
        7,
        0,
        3,
        comp,
        crate::rem::rem0types::DICT_CLUSTERED
            | crate::rem::rem0types::DICT_UNIQUE,
        1,
        vec![
            FieldDef::new(
                DATA_INT as u16,
                (DATA_NOT_NULL | DATA_UNSIGNED) as u32,
                4,
                comp,
            ),
            FieldDef::new(DATA_VARCHAR as u16, 0, 400, comp),
        ],
    )
}

/// A tuple for [`kv_index`].
pub fn kv_tuple(index: &IndexDef, key: u32, val: Option<&[u8]>) -> DTuple {
    let mut t = DTuple::new(2);
    t.fields[0] = DFieldBuilder::default()
        .data(key.to_be_bytes().to_vec())
        .len(4)
        .dtype(index.fields[0].dtype())
        .build()
        .expect("all fields set");
    t.fields[1] = DFieldBuilder::default()
        .data(val.map(<[u8]>::to_vec).unwrap_or_default())
        .len(val.map_or(UNIV_SQL_NULL, <[u8]>::len))
        .dtype(index.fields[1].dtype())
        .build()
        .expect("all fields set");
    t
}

/// A search tuple with the key only.
pub fn kv_key(index: &IndexDef, key: u32) -> DTuple {
    let mut t = kv_tuple(index, key, None);
    t.n_fields_cmp = 1;
    t
}

/// The key of the [`kv_index`] record at `rec` of `frame`.
pub fn kv_rec_key(frame: &[u8], index: &IndexDef, rec: usize) -> u32 {
    let offsets =
        rec_get_offsets(frame, rec, index, usize::MAX).expect("valid record");
    let f = crate::rem::rem0rec::rec_get_nth_field(frame, rec, &offsets, 0)
        .expect("not null");
    u32::from_be_bytes(f.try_into().expect("4 bytes"))
}
