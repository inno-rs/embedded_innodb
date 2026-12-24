//! Golden-byte tests of the insert buffer record format.

use crate::{
    data::data0types::{
        DATA_BINARY, DATA_BINARY_TYPE, DATA_INT, DATA_NOT_NULL, DATA_UNSIGNED,
        DATA_VARCHAR, DField, DTuple, DType,
    },
    ibuf::{
        ibuf0rec::*,
        ibuf0types::{DATA_ORDER_NULL_TYPE_BUF_SIZE, ibuf_index},
    },
    innodb::innodb0types::UNIV_SQL_NULL,
    rem::{
        rem0rec::{
            rec_convert_dtuple_to_owned, rec_get_converted_size,
            rec_get_n_fields_old,
        },
        rem0types::{DICT_NORMALIZED, FieldDef, IndexDef},
    },
};

const LATIN1: usize = 8 << 16;

/// A secondary index (INT UNSIGNED NOT NULL, VARCHAR(20) latin1 NULL).
fn sec_index(comp: bool) -> IndexDef {
    IndexDef::new(
        21,
        5,
        3,
        comp,
        0,
        2,
        vec![
            FieldDef::new(
                DATA_INT as u16,
                (DATA_NOT_NULL | DATA_UNSIGNED) as u32,
                4,
                comp,
            ),
            FieldDef::new(DATA_VARCHAR as u16, LATIN1 as u32, 20, comp),
        ],
    )
}

fn entry(index: &IndexDef, k: u32, v: Option<&[u8]>) -> DTuple {
    let mut t = DTuple::new(2);
    t.fields[0] = DField {
        data: k.to_be_bytes().to_vec(),
        len: 4,
        ext: false,
        dtype: index.fields[0].dtype(),
    };
    t.fields[1] = DField {
        data: v.map(<[u8]>::to_vec).unwrap_or_default(),
        len: v.map_or(UNIV_SQL_NULL, <[u8]>::len),
        ext: false,
        dtype: index.fields[1].dtype(),
    };
    t
}

/// The ibuf record of `tuple` as a buffer and the record offset.
fn ibuf_rec(tuple: &DTuple) -> (Vec<u8>, usize) {
    rec_convert_dtuple_to_owned(&ibuf_index(), tuple, 0).unwrap()
}

#[test]
fn type_info_store_golden() {
    let t = DType {
        m_type: DATA_VARCHAR as u16,
        len: 20,
        pr_type: LATIN1 | DATA_NOT_NULL | DATA_BINARY_TYPE | 0x0F,
        mb_min_len: 0,
        mb_max_len: 0,
    };
    assert_eq!(
        dtype_new_store_for_order_and_null_size(&t, 0),
        [0x81, 0x0F, 0x00, 20, 0x80, 0x08]
    );
    // A fixed-length prefix replaces the length.
    assert_eq!(
        dtype_new_store_for_order_and_null_size(&t, 7),
        [0x81, 0x0F, 0x00, 7, 0x80, 0x08]
    );
}

#[test]
fn type_info_read_has_the_string_prtype_hack() {
    // A string type comes back with prtype 1 (1.0.6 also loses NOT NULL;
    // we keep it).
    let t = dtype_new_read_for_order_and_null_size(&[
        0x81, 0x0F, 0x00, 20, 0x80, 0x08,
    ]);
    assert_eq!(
        (t.m_type, t.pr_type, t.len),
        (DATA_VARCHAR as u16, 1 | DATA_NOT_NULL, 20)
    );
    let t = dtype_new_read_for_order_and_null_size(&[
        0x81, 0x0F, 0x00, 20, 0x00, 0x08,
    ]);
    assert_eq!((t.m_type, t.pr_type, t.len), (DATA_VARCHAR as u16, 1, 20));
    // Other types keep the low prtype byte, BINARY_TYPE and NOT NULL.
    let t = dtype_new_read_for_order_and_null_size(&[
        0x86, 0x02, 0x00, 4, 0x80, 0x00,
    ]);
    assert_eq!(
        (t.m_type, t.pr_type, t.len),
        (DATA_INT as u16, 0x02 | DATA_BINARY_TYPE | DATA_NOT_NULL, 4)
    );
    // The < 4.1 format.
    let t = dtype_read_for_order_and_null_size(&[0x86, 0x02, 0x01, 0x00]);
    assert_eq!(
        (t.m_type, t.pr_type, t.len),
        (DATA_INT as u16, 0x02 | DATA_BINARY_TYPE, 256)
    );
}

#[test]
fn entry_build_compact_golden() {
    let index = sec_index(true);
    let e = entry(&index, 0x0102_0304, None);
    let t = ibuf_entry_build(&index, &e, 5, 7);
    assert_eq!(t.n_fields, 6);
    assert!(t.fields.iter().all(|f| f.dtype.m_type == DATA_BINARY as u16
        && f.dtype.pr_type == 0
        && f.dtype.len == 0));
    let (b, rec) = ibuf_rec(&t);
    // The data: space, marker, page, the compact marker + 2 type infos,
    // the INT, and the NULL VARCHAR taking no bytes.
    let data: &[u8] = &[
        0, 0, 0, 5, // space
        0, // marker
        0, 0, 0, 7, // page
        0, // compact
        6, 0x00, 0, 4, 0x80,
        0x00, // INT UNSIGNED NOT NULL (prtype 0x300)
        1, 0x00, 0, 20, 0x00, 0x08, // VARCHAR(20) latin1
        1, 2, 3, 4,
    ];
    assert_eq!(&b[rec..], data);
    assert_eq!(rec_get_n_fields_old(&b, rec), 6);
    // 1-byte end offsets in reverse order before the 6 header bytes; the
    // NULL field has the SQL NULL bit (0x80).
    assert_eq!(&b[rec - 12..rec - 6], &[0x80 | 26, 26, 22, 9, 5, 4]);

    let r = IbufRec::new(&b, rec).unwrap();
    assert_eq!(r.format().unwrap(), IbufRecFormat::New { comp: true });
    assert_eq!(r.space_page().unwrap(), (5, 7));
    let (back, dummy) = r.build_entry().unwrap();
    assert_eq!(back.n_fields, 2);
    assert_eq!(back.fields[0].data, vec![1, 2, 3, 4]);
    assert!(back.fields[1].dfield_is_null());
    assert_eq!(back.fields[0].dtype.pr_type, DATA_NOT_NULL);
    assert_eq!(back.fields[1].dtype.pr_type, 1);
    assert!(dummy.comp);
    assert_eq!(dummy.fields[0].fixed_len, 4);
    assert_eq!(dummy.fields[1].fixed_len, 0);
    assert_eq!(dummy.n_nullable, 1);
    // The entry has the same physical form in the index page as the
    // original: 5 header bytes + 1 null byte + the INT.
    assert_eq!(rec_get_converted_size(&dummy, &back, 0).unwrap(), 10);
    assert_eq!(
        rec_get_converted_size(&index, &e, 0).unwrap(),
        rec_get_converted_size(&dummy, &back, 0).unwrap()
    );
    // + 2 directory bytes, as in the prefix format.
    assert_eq!(r.volume().unwrap(), 12);
}

#[test]
fn entry_build_redundant_golden() {
    let index = sec_index(false);
    let e = entry(&index, 9, Some(b"abc"));
    let (b, rec) = ibuf_rec(&ibuf_entry_build(&index, &e, 0x0A0B_0C0D, 1));
    let data: &[u8] = &[
        0x0A, 0x0B, 0x0C, 0x0D, 0, 0, 0, 0, 1, // space, marker, page
        6, 0x00, 0, 4, 0x80, 0x00, // INT
        1, 0x00, 0, 20, 0x00, 0x08, // VARCHAR
        0, 0, 0, 9, b'a', b'b', b'c',
    ];
    assert_eq!(&b[rec..], data);
    let r = IbufRec::new(&b, rec).unwrap();
    assert_eq!(r.format().unwrap(), IbufRecFormat::New { comp: false });
    let (back, dummy) = r.build_entry().unwrap();
    assert!(!dummy.comp);
    assert_eq!(back.fields[1].data, b"abc");
    // data 7 + 6 header bytes + 2 offsets + 2 directory bytes.
    assert_eq!(r.volume().unwrap(), 7 + 8 + 2);
    assert_eq!(
        r.volume().unwrap(),
        rec_get_converted_size(&index, &e, 0).unwrap() + 2
    );
    // A NULL VARCHAR takes no bytes in a REDUNDANT record either.
    let e = entry(&index, 9, None);
    let (b, rec) = ibuf_rec(&ibuf_entry_build(&index, &e, 1, 1));
    let r = IbufRec::new(&b, rec).unwrap();
    assert_eq!(r.volume().unwrap(), 4 + 8 + 2);
}

#[test]
fn old_format_record_is_parsed() {
    // < 4.1.x: page number, 4-byte type infos, the fields.
    let mut t = DTuple::new(4);
    let bin = |d: Vec<u8>| {
        let len = d.len();
        let mut f = DField::new(d);
        f.len = len;
        f.dtype.m_type = DATA_BINARY as u16;
        f
    };
    t.fields[0] = bin(vec![0, 0, 0x01, 0x02]);
    t.fields[1] = bin(vec![
        DATA_INT as u8 | 0x80,
        0x00,
        0,
        4, // INT, binary type
        DATA_VARCHAR as u8,
        0,
        0,
        10,
    ]);
    assert_eq!(t.fields[1].len, 2 * DATA_ORDER_NULL_TYPE_BUF_SIZE);
    t.fields[2] = bin(vec![0, 0, 0, 3]);
    t.fields[3] = bin(b"xy".to_vec());
    let (b, rec) = ibuf_rec(&t);
    let r = IbufRec::new(&b, rec).unwrap();
    assert_eq!(r.format().unwrap(), IbufRecFormat::Old);
    assert_eq!(r.space_page().unwrap(), (0, 0x0102));
    let (e, dummy) = r.build_entry().unwrap();
    assert_eq!(e.n_fields, 2);
    assert_eq!(e.fields[0].dtype.pr_type, DATA_BINARY_TYPE);
    assert_eq!(e.fields[1].data, b"xy");
    assert!(!dummy.comp);
    assert_eq!(r.volume().unwrap(), 6 + 8 + 2);
}

#[test]
fn search_tuples() {
    let t = ibuf_new_search_tuple_build(3, 0x10);
    let data: Vec<u8> = t.fields.iter().flat_map(|f| f.data.clone()).collect();
    assert_eq!(data, [0, 0, 0, 3, 0, 0, 0, 0, 0x10]);
    assert_eq!(ibuf_search_tuple_build(0x10).fields[0].data, [0, 0, 0, 0x10]);
}

#[test]
fn malformed_records_are_corruption() {
    let index = sec_index(true);
    let e = entry(&index, 1, None);
    let mut t = ibuf_entry_build(&index, &e, 5, 7);
    // A type info whose length is 2 modulo 6.
    t.fields[3].data.push(0);
    t.fields[3].len += 1;
    let (b, rec) = ibuf_rec(&t);
    let r = IbufRec::new(&b, rec).unwrap();
    assert!(r.format().is_err());
    assert!(r.build_entry().is_err());
}

/// An entry with normalised keys and a restore field keeps its types, and
/// the merge knows that the restore field is not compared.
#[test]
fn normalized_entry_round_trip() {
    for comp in [false, true] {
        let fields =
            vec![4, 0, 0].into_iter().map(FieldDef::encoded).collect();
        let mut index =
            IndexDef::new(21, 5, 3, comp, DICT_NORMALIZED, 2, fields);
        index.restore = true;
        let mut e = DTuple::new(3);
        for (i, v) in [&[1, 2, 3, 4][..], b"\x01a \x02\x20\x01", b"\x02"]
            .into_iter()
            .enumerate()
        {
            e.fields[i] = DField {
                data: v.to_vec(),
                len: v.len(),
                ext: false,
                dtype: index.fields[i].dtype(),
            };
        }
        let (b, rec) = ibuf_rec(&ibuf_entry_build(&index, &e, 5, 7));
        let (back, dummy) =
            IbufRec::new(&b, rec).unwrap().build_entry().unwrap();
        assert_eq!((back.n_fields, back.n_fields_cmp), (3, 2));
        assert!(dummy.restore);
        for i in 0..3 {
            assert_eq!(back.fields[i].data, e.fields[i].data);
            let (a, b) = (&dummy.fields[i], &index.fields[i]);
            assert_eq!((a.mtype, a.fixed_len), (b.mtype, b.fixed_len));
            assert_eq!(a.prtype, b.prtype);
            assert_eq!(a.is_big(), b.is_big());
        }
        assert_eq!(
            rec_get_converted_size(&index, &e, 0).unwrap(),
            rec_get_converted_size(&dummy, &back, 0).unwrap()
        );
    }
}
