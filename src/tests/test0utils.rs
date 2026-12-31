use std::{mem::discriminant, sync::Arc};

use crate::{
    btr::{
        btr0btr::{btr_page_alloc, btr_segment_of},
        btr0io::MemBtr,
    },
    buf::pool::PoolImpl,
    data::data0types::{
        DATA_NOT_NULL, DField, DFieldBuilder, DTYPE_DECIMAL, DTYPE_DOUBLE,
        DTYPE_FLOAT, DTYPE_INT, DTYPE_INT_UNSIGNED, DTYPE_VARCHAR, DTuple,
        DTupleBuilder,
    },
    fsp::{
        fsp0ahead::Ahead, fsp0fsp::fseg_alloc_free_page_of,
        fsp0types::Direction,
    },
    innodb::innodb0types::{PageId, UNIV_PAGE_SIZE, UNIV_SQL_NULL},
    mach::mach0data::mach_write_to_4,
    mtr::mtr0stop::Stop,
    page::page0types::NoLog,
    page::{
        page0cur::page_cur_tuple_insert_logged,
        page0key::page_rec_prefix_to_dtuple,
        page0page::{
            page_create, page_create_prefix, page_get_infimum_rec,
            page_get_user_recs, page_validate,
        },
    },
    rem::{
        rem0rec::{RecOffsets, rec_get_offsets},
        rem0types::{FieldDef, IndexDef},
    },
    srv::{KeyFormat, srv0srv::Config},
    ut::ut0dbg::ut_a,
};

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
        cur = page_cur_tuple_insert_logged(
            &mut frame, cur, &index, dtuple, 0, &mut NoLog,
        )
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

/// The formats of an uncompressed index page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Redundant,
    Compact,
    /// COMPACT with prefixes in the directory.
    Prefix,
}

impl Format {
    pub fn comp(self) -> bool {
        self != Format::Redundant
    }

    /// An empty page.
    pub fn new_page(self) -> Vec<u8> {
        let mut p = vec![0u8; UNIV_PAGE_SIZE];
        match self {
            Format::Prefix => page_create_prefix(&mut p),
            _ => page_create(&mut p, self.comp()),
        }
        .expect("page sized frame");
        p
    }
}

/// A leaf of [`kv_index`] in the truncated format, with the rows `keys` below
/// `high`, that leaves out the first `n` bytes of its keys.
#[cfg(test)]
pub fn truncated_leaf(
    keys: std::ops::Range<u32>,
    high: u32,
    n: usize,
) -> Vec<u8> {
    use crate::page::{page0cur::*, page0page::*, page0types::NoLog};
    let mut index = kv_index(true);
    index.type_ |= crate::rem::rem0types::DICT_NORMALIZED;
    let high = high.to_be_bytes();
    let mut p = vec![0; UNIV_PAGE_SIZE];
    page_create_truncated(&mut p).unwrap();
    let low = LowKey { bytes: high[..n].to_vec(), cut: false };
    page_set_limits(&mut p, &index, &low, &high, false).unwrap().unwrap();
    for k in keys {
        let key = kv_key(&index, k);
        let at = page_cur_search(&p, &index, &key, PAGE_CUR_LE).unwrap();
        let row = kv_tuple(&index, k, Some(b"value"));
        page_cur_tuple_insert_logged(&mut p, at, &index, &row, 0, &mut NoLog)
            .unwrap()
            .unwrap();
    }
    assert_eq!(page_get_n_left_out(&p), n);
    page_validate(&p, &index).unwrap();
    p
}

/// The type bits of the indexes of B-tree tests: the formats that
/// `INNODB_PAGE_FORMAT` asks for. The integer key of [`kv_index`] is its own
/// normalised form.
#[cfg(test)]
pub fn format_bits(comp: bool) -> u32 {
    match crate::srv::PageFormat::from_env().index_type() {
        bit if comp && bit != 0 => {
            bit | crate::rem::rem0types::DICT_NORMALIZED
        }
        _ => 0,
    }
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

/// [`kv_index`] as a real clustered index: `key, DB_TRX_ID,
/// DB_ROLL_PTR, value` (redo records of clustered index pages describe
/// the system columns, so B-tree tests whose changes are logged use
/// this).
pub fn kv_index_sys(comp: bool) -> IndexDef {
    use crate::data::data0types::{
        DATA_NOT_NULL, DATA_ROLL_PTR, DATA_SYS, DATA_TRX_ID,
    };
    let mut index = kv_index(comp);
    let val = index.fields.pop().expect("two fields");
    index.fields.push(FieldDef::new(
        DATA_SYS as u16,
        (DATA_TRX_ID | DATA_NOT_NULL) as u32,
        6,
        comp,
    ));
    index.fields.push(FieldDef::new(
        DATA_SYS as u16,
        (DATA_ROLL_PTR | DATA_NOT_NULL) as u32,
        7,
        comp,
    ));
    index.fields.push(val);
    index
}

/// [`kv_index_sys`] with normalised keys and pages in the prefix format. With
/// `long_keys` the keys are those of [`kv_key_bytes`].
pub fn kv_index_prefix(long_keys: bool) -> IndexDef {
    use crate::rem::rem0types::{DICT_NORMALIZED, DICT_PREFIX_PAGES};
    let mut index = kv_index_sys(true);
    index.type_ |= DICT_NORMALIZED | DICT_PREFIX_PAGES;
    if long_keys {
        index.fields[0] = FieldDef::encoded(0);
    }
    index
}

/// The key of a row: `key`, and if the field has no fixed length, more
/// bytes. One key in four has up to 2,500 of them, the others up to 30.
pub fn kv_key_bytes(index: &IndexDef, key: u32) -> Vec<u8> {
    let mut bytes = key.to_be_bytes().to_vec();
    if index.fields[0].col_len == 0 {
        let h = key.wrapping_mul(2_654_435_761) >> 8;
        let len = if h % 4 == 0 { h / 4 % 2500 } else { h % 30 };
        bytes.resize(4 + len as usize, key as u8);
    }
    bytes
}

/// Position of the value field of a [`kv_index`] or [`kv_index_sys`].
pub fn kv_val_field(index: &IndexDef) -> usize {
    if index
        .fields
        .get(1)
        .is_some_and(|f| f.mtype as usize == crate::data::data0types::DATA_SYS)
    {
        3
    } else {
        1
    }
}

/// A tuple for [`kv_index`] or [`kv_index_sys`] (system columns zero).
pub fn kv_tuple(index: &IndexDef, key: u32, val: Option<&[u8]>) -> DTuple {
    let sys = index.fields.get(1).is_some_and(|f| {
        f.mtype as usize == crate::data::data0types::DATA_SYS
    });
    let n = if sys { 4 } else { 2 };
    let mut t = DTuple::new(n);
    let key = kv_key_bytes(index, key);
    t.fields[0] = DFieldBuilder::default()
        .len(key.len())
        .data(key)
        .dtype(index.fields[0].dtype())
        .build()
        .expect("all fields set");
    for i in 1..n - 1 {
        let len = index.fields[i].col_len as usize;
        t.fields[i] = DFieldBuilder::default()
            .data(vec![0; len])
            .len(len)
            .dtype(index.fields[i].dtype())
            .build()
            .expect("all fields set");
    }
    t.fields[n - 1] = DFieldBuilder::default()
        .data(val.map(<[u8]>::to_vec).unwrap_or_default())
        .len(val.map_or(UNIV_SQL_NULL, <[u8]>::len))
        .dtype(index.fields[n - 1].dtype())
        .build()
        .expect("all fields set");
    if sys {
        // row_build_index_entry: an index entry compares on the fields
        // that are unique in the tree (node pointers have only those).
        t.n_fields_cmp = index.n_unique_in_tree().min(n);
    }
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
    let key =
        page_rec_prefix_to_dtuple(frame, rec, index, 1).expect("valid record");
    u32::from_be_bytes(key.fields[0].data[..4].try_into().expect("4 bytes"))
}

/// `btr_page_alloc`, after a dry run of the allocation as in `btr_latch_space`.
pub(crate) fn alloc_page(
    io: &mut MemBtr,
    index: &IndexDef,
    direction: Direction,
    level: usize,
) -> Result<Option<PageId>, Stop> {
    let inode = btr_segment_of(io, index, level)?;
    let mut ahead = Ahead::new(io);
    fseg_alloc_free_page_of(&mut ahead, index.space, inode, 0, direction)?;
    ahead.finish()?;
    btr_page_alloc(io, index, 0, direction, level)
}

/// Runs `fut` to completion on this thread's current-thread runtime: the
/// driver for synchronous tests (and proptest bodies) of async page code.
/// Must not be called from inside a runtime.
pub fn block<F: std::future::Future>(fut: F) -> F::Output {
    thread_local! {
        static RT: tokio::runtime::Runtime =
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime");
    }
    RT.with(|rt| rt.block_on(fut))
}

/// Whether `INNODB_FULL_TESTS` is set: the slow tests that do less in a
/// normal run then run all their seeds, combinations and rounds.
pub fn full_tests() -> bool {
    std::env::var_os("INNODB_FULL_TESTS").is_some()
}

/// The key formats that a slow test runs with `pool`: one, or both in a
/// full run ([`full_tests`]).
pub fn key_formats(pool: PoolImpl) -> &'static [KeyFormat] {
    match pool {
        _ if full_tests() => &[KeyFormat::Typed, KeyFormat::Normalized],
        PoolImpl::Hash => &[KeyFormat::Typed],
        _ => &[KeyFormat::Normalized],
    }
}

/// Runs `f` as in a C call, on a thread that may wait for the disk, if
/// `is_own`.
#[cfg(test)]
pub(crate) async fn on_own_thread<F: std::future::Future>(
    is_own: bool,
    f: F,
) -> F::Output {
    let mut f = std::pin::pin!(f);
    std::future::poll_fn(|cx| {
        crate::os::with_own_thread(is_own, || f.as_mut().poll(cx))
    })
    .await
}
