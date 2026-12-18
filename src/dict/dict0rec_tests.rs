//! System table record tests: golden records written by the 1.0.6 C
//! library and round trips.

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use crate::{
        data::data0types::{DATA_ENGLISH, DATA_INT, DATA_VARCHAR},
        dict::{dict0err::DictErr, dict0mem::*, dict0rec::*},
    };

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// A C record with the bits that belong to its page (next pointer,
    /// heap number, owned count) cleared.
    fn masked(s: &str, origin: usize) -> Vec<u8> {
        let mut b = hex(s);
        b[origin - 2] = 0;
        b[origin - 1] = 0;
        b[origin - 5] = 0;
        b[origin - 4] &= 0x07;
        b[origin - 6] &= 0xF0;
        b
    }

    // The system table records of SYS_FOREIGN and SYS_FOREIGN_COLS in the
    // ibdata1 of a new 1.0.6 database (pages 8, 10, 11 and 12), created by
    // transaction 0x300 with undo records on page 45.
    const SYS_TABLES_FOREIGN: &str = "38b4343028242018110b0000101500d55359535f464f524549474e000000000300800000002d0084000000000000000b000000040000000100000000000000000000000000000000";
    const SYS_TABLES_FOREIGN_COLS: &str = "3db939352d29251d16100000181500745359535f464f524549474e5f434f4c53000000000300800000002d0175000000000000000c000000040000000100000000000000000000000000000000";
    const SYS_COLUMNS_FOREIGN: [&str; 4] = [
        "2b27231f1b19120c080000101300c6000000000000000b00000000000000000300800000002d0097494400000001000000040000000000000000",
        "312d29252119120c08000018130106000000000000000b00000001000000000300800000002d00ac464f525f4e414d4500000001000000040000000000000000",
        "312d29252119120c08000020130146000000000000000b00000002000000000300800000002d00c15245465f4e414d4500000001000000040000000000000000",
        "2f2b27231f19120c08040028130184000000000000000b00000003000000000300800000002d00d64e5f434f4c5300000006000000000000000400000000",
    ];
    const SYS_INDEXES_FOREIGN: [&str; 4] = [
        "332f2b27231d1610080000101300ce000000000000000b000000000000000b000000000300800000002d00eb49445f494e440000000100000003000000000000002e",
        "34302c28241d161008000018130111000000000000000b000000000000000c000000000300800000002d0119464f525f494e440000000100000000000000000000002f",
        "34302c28241d161008000020130154000000000000000b000000000000000d000000000300800000002d01475245465f494e4400000001000000000000000000000030",
        "332f2b27231d161008000028130074000000000000000c000000000000000e000000000300800000002d01e149445f494e4400000002000000030000000000000031",
    ];
    const SYS_FIELDS_FOREIGN: [&str; 5] = [
        "1b19120c080000100b00ae000000000000000b00000000000000000300800000002d01044944",
        "2119120c080000180b00da000000000000000c00000000000000000300800000002d0132464f525f4e414d45",
        "2119120c080000200b0106000000000000000d00000000000000000300800000002d01605245465f4e414d45",
        "1b19120c080000280b012c000000000000000e00000000000000000300800000002d01fa4944",
        "1c19120c080000300b0074000000000000000e00000001000000000300800000002d020f504f53",
    ];

    fn sys(roll_offset: u64) -> SysCols {
        SysCols { trx_id: 0x300, roll_ptr: 0x80_0000_002d_0000 | roll_offset }
    }

    fn encode(rec: &SysRec) -> Vec<u8> {
        rec_encode_redundant(rec).unwrap().0
    }

    /// SYS_FOREIGN(ID, FOR_NAME, REF_NAME, N_COLS) and
    /// SYS_FOREIGN_COLS(ID, POS, FOR_COL_NAME, REF_COL_NAME).
    fn foreign_tables() -> (DictTable, DictTable) {
        let ch = (DATA_VARCHAR as u32, DATA_ENGLISH as u32, 0);
        let int = (DATA_INT as u32, 0, 4);
        let mut f = DictTable::new("SYS_FOREIGN", 0, 4, 0);
        f.id = 11;
        for (n, (m, p, l)) in
            [("ID", ch), ("FOR_NAME", ch), ("REF_NAME", ch), ("N_COLS", int)]
        {
            f.add_col(n, m, p, l);
        }
        let mut c = DictTable::new("SYS_FOREIGN_COLS", 0, 4, 0);
        c.id = 12;
        for (n, (m, p, l)) in [
            ("ID", ch),
            ("POS", int),
            ("FOR_COL_NAME", ch),
            ("REF_COL_NAME", ch),
        ] {
            c.add_col(n, m, p, l);
        }
        (f, c)
    }

    fn index(
        table: &str,
        name: &str,
        id: u64,
        type_: u32,
        fields: &[&str],
    ) -> DictIndex {
        let mut i = DictIndex::new_proto(table, name, 0, type_, fields.len());
        i.id = id;
        for f in fields {
            i.add_field(*f, 0);
        }
        i
    }

    #[test]
    fn golden_sys_tables() {
        let (f, c) = foreign_tables();
        let row = SysTablesRow::from_table(&f);
        assert_eq!(
            encode(&row.to_rec(sys(0x84))),
            masked(SYS_TABLES_FOREIGN, 16)
        );
        let row = SysTablesRow::from_table(&c);
        let golden = masked(SYS_TABLES_FOREIGN_COLS, 16);
        assert_eq!(encode(&row.to_rec(sys(0x175))), golden);
        // Decoding gives the row back.
        let dec = rec_decode_redundant(&golden, 16).unwrap();
        assert_eq!(SysTablesRow::from_rec(&dec).unwrap(), row);
        assert_eq!(SysCols::read(&dec, 1).unwrap(), sys(0x175));
        assert_eq!(dec.fields[sys_tables::CLUSTER_NAME], None);
        assert_eq!(row.table_flags(), Some(0));
    }

    #[test]
    fn golden_sys_columns() {
        let (f, _) = foreign_tables();
        for (i, (g, roll)) in SYS_COLUMNS_FOREIGN
            .iter()
            .zip([0x97, 0xac, 0xc1, 0xd6])
            .enumerate()
        {
            let row = SysColumnsRow::from_table(&f, i);
            let golden = masked(g, 15);
            assert_eq!(encode(&row.to_rec(sys(roll))), golden, "column {i}");
            let dec = rec_decode_redundant(&golden, 15).unwrap();
            assert_eq!(SysColumnsRow::from_rec(&dec).unwrap(), row);
            // Not a binary string type: the precise type is unchanged.
            assert_eq!(row.loaded_prtype(), row.prtype);
        }
    }

    #[test]
    fn golden_sys_indexes_and_fields() {
        let protos = [
            (index("SYS_FOREIGN", "ID_IND", 11, 3, &["ID"]), 11, 0xeb, 46),
            (
                index("SYS_FOREIGN", "FOR_IND", 12, 0, &["FOR_NAME"]),
                11,
                0x119,
                47,
            ),
            (
                index("SYS_FOREIGN", "REF_IND", 13, 0, &["REF_NAME"]),
                11,
                0x147,
                48,
            ),
            (
                index("SYS_FOREIGN_COLS", "ID_IND", 14, 3, &["ID", "POS"]),
                12,
                0x1e1,
                49,
            ),
        ];
        for ((p, table_id, roll, page), g) in
            protos.iter().zip(SYS_INDEXES_FOREIGN)
        {
            let mut row = SysIndexesRow::from_index(*table_id, p);
            assert_eq!(row.page_no, FIL_NULL);
            row.page_no = *page;
            let golden = masked(g, 15);
            assert_eq!(encode(&row.to_rec(sys(*roll))), golden, "{}", p.name);
            let dec = rec_decode_redundant(&golden, 15).unwrap();
            assert_eq!(SysIndexesRow::from_rec(&dec).unwrap(), row);
        }
        let fields = [
            (&protos[0].0, 0, 0x104),
            (&protos[1].0, 0, 0x132),
            (&protos[2].0, 0, 0x160),
            (&protos[3].0, 0, 0x1fa),
            (&protos[3].0, 1, 0x20f),
        ];
        for ((p, i, roll), g) in fields.iter().zip(SYS_FIELDS_FOREIGN) {
            let row = SysFieldsRow::from_index(p, *i);
            let golden = masked(g, 11);
            assert_eq!(encode(&row.to_rec(sys(*roll))), golden);
            assert_eq!(row.decode_pos(*i), Some((*i, 0)));
        }
    }

    #[test]
    fn sys_fields_pos_encoding() {
        // With a prefix field anywhere in the index, every POS is
        // (i << 16) + prefix_len.
        let mut p = DictIndex::new_proto("db/t", "i", 0, 0, 3);
        p.add_field("a", 0);
        p.add_field("b", 10);
        p.add_field("c", 0);
        let pos: Vec<_> =
            (0..3).map(|i| SysFieldsRow::from_index(&p, i).pos).collect();
        assert_eq!(pos, [0, (1 << 16) + 10, 2 << 16]);
        for i in 0..3 {
            let r = SysFieldsRow::from_index(&p, i);
            assert_eq!(r.decode_pos(i), Some((i, p.fields[i].prefix_len)));
        }
        // Field 0 with a prefix: POS = prefix_len.
        let mut p = DictIndex::new_proto("db/t", "i", 0, 0, 1);
        p.add_field("a", 7);
        assert_eq!(SysFieldsRow::from_index(&p, 0).pos, 7);
        assert_eq!(
            SysFieldsRow::from_index(&p, 0).decode_pos(0),
            Some((0, 7))
        );
        // Without prefixes, POS = i.
        let mut p = DictIndex::new_proto("db/t", "i", 0, 0, 2);
        p.add_field("a", 0);
        p.add_field("b", 0);
        assert_eq!(SysFieldsRow::from_index(&p, 1).pos, 1);
        assert_eq!(
            SysFieldsRow::from_index(&p, 1).decode_pos(1),
            Some((1, 0))
        );
        // A POS of another field.
        assert_eq!(SysFieldsRow::from_index(&p, 1).decode_pos(2), None);
        // As in 1.0.6, POS 1 read as field 0 is field 0 with a 1-byte
        // prefix (the formats are ambiguous there).
        assert_eq!(
            SysFieldsRow::from_index(&p, 1).decode_pos(0),
            Some((0, 1))
        );
    }

    #[test]
    fn foreign_rows() {
        let f = DictForeign {
            id: "db/c_ibfk_1".into(),
            n_fields: 2,
            type_: DICT_FOREIGN_ON_DELETE_SET_NULL
                | DICT_FOREIGN_ON_UPDATE_CASCADE,
            foreign_table_name: "db/c".into(),
            foreign_col_names: vec!["x".into(), "y".into()],
            referenced_table_name: "db/p".into(),
            referenced_col_names: vec!["a".into(), "b".into()],
            foreign_index: None,
            referenced_index: None,
        };
        let row = SysForeignRow::from_foreign(&f);
        assert_eq!(row.n_cols, 2 + (6 << 24));
        assert_eq!((row.n_fields(), row.type_()), (2, 6));
        let rec = row.to_rec(SysCols::default());
        assert_eq!(SysForeignRow::from_rec(&rec).unwrap(), row);
        assert_eq!(row.to_for_rec().fields[0].as_deref(), Some(&b"db/c"[..]));
        assert_eq!(
            row.to_ref_rec().fields[1].as_deref(),
            Some(&b"db/c_ibfk_1"[..])
        );
        let c = SysForeignColsRow {
            id: f.id.clone(),
            pos: 1,
            for_col_name: "y".into(),
            ref_col_name: "b".into(),
        };
        assert_eq!(
            SysForeignColsRow::from_rec(&c.to_rec(SysCols::default()))
                .unwrap(),
            c
        );
    }

    #[test]
    fn malformed_records() {
        let r = SysRec::new(vec![Some(vec![1, 2, 3])]);
        assert_eq!(
            SysTablesRow::from_rec(&r).unwrap_err(),
            DictErr::Corruption
        );
        assert_eq!(r.u32(0).unwrap_err(), DictErr::Corruption);
        assert_eq!(r.field(1).unwrap_err(), DictErr::Corruption);
        assert_eq!(
            rec_encode_redundant(&SysRec::new(vec![])).unwrap_err(),
            DictErr::Corruption
        );
        // A truncated buffer.
        let (b, origin) =
            rec_encode_redundant(&SysRec::new(vec![Some(vec![9; 10])]))
                .unwrap();
        assert!(rec_decode_redundant(&b[..b.len() - 1], origin).is_err());
        assert!(rec_decode_redundant(&b, 3).is_err());
    }

    fn field() -> impl Strategy<Value = Option<Vec<u8>>> {
        prop_oneof![
            1 => Just(None),
            8 => prop::collection::vec(any::<u8>(), 0..40).prop_map(Some),
            1 => prop::collection::vec(any::<u8>(), 100..400).prop_map(Some),
        ]
    }

    proptest! {
        #[test]
        fn redundant_round_trip(
            fields in prop::collection::vec(field(), 1..20),
            deleted in any::<bool>(),
        ) {
            let rec = SysRec { deleted, fields };
            let (b, origin) = rec_encode_redundant(&rec).unwrap();
            prop_assert_eq!(rec_decode_redundant(&b, origin).unwrap(), rec.clone());
            // The same bytes as the record layer's REDUNDANT parser sees.
            use crate::rem::rem0rec::{
                rec_get_1byte_offs_flag, rec_get_deleted_flag, rec_get_n_fields_old,
            };
            prop_assert_eq!(rec_get_n_fields_old(&b, origin), rec.fields.len());
            prop_assert_eq!(rec_get_deleted_flag(&b, origin, false), deleted);
            let data: usize = rec.fields.iter().flatten().map(Vec::len).sum();
            prop_assert_eq!(rec_get_1byte_offs_flag(&b, origin), data <= 0x7F);
        }

        #[test]
        fn row_round_trips(
            name in prop::collection::vec(1u8..=255, 1..60),
            id in any::<u64>(),
            n_user in 0usize..100,
            comp in any::<bool>(),
            space in any::<u32>(),
            pos in any::<u32>(),
            mtype in 1u32..12,
            prtype in any::<u32>(),
            len in any::<u32>(),
            trx_id in 0u64..(1 << 48),
            roll_ptr in 0u64..(1 << 56),
        ) {
            let sc = SysCols { trx_id, roll_ptr };
            let mut t = DictTable::new(name.clone(), space, n_user, u32::from(comp));
            t.id = id;
            let row = SysTablesRow::from_table(&t);
            prop_assert_eq!(row.n_user_cols(), n_user);
            prop_assert_eq!(row.table_flags(), Some(u32::from(comp)));
            let enc = rec_encode_redundant(&row.to_rec(sc)).unwrap();
            let dec = rec_decode_redundant(&enc.0, enc.1).unwrap();
            prop_assert_eq!(SysTablesRow::from_rec(&dec).unwrap(), row.clone());
            prop_assert_eq!(SysCols::read(&dec, 1).unwrap(), sc);
            prop_assert_eq!(SysTablesRow::from_rec(&row.to_id_rec()).unwrap_err(), DictErr::Corruption);

            let c = SysColumnsRow { table_id: id, pos, name: name.clone().into(), mtype, prtype, len, prec: 0 };
            let enc = rec_encode_redundant(&c.to_rec(sc)).unwrap();
            let dec = rec_decode_redundant(&enc.0, enc.1).unwrap();
            prop_assert_eq!(SysColumnsRow::from_rec(&dec).unwrap(), c);

            let i = SysIndexesRow { table_id: id, id: !id, name: name.clone().into(), n_fields: pos, type_: mtype, space, page_no: len };
            let enc = rec_encode_redundant(&i.to_rec(sc)).unwrap();
            let dec = rec_decode_redundant(&enc.0, enc.1).unwrap();
            prop_assert_eq!(SysIndexesRow::from_rec(&dec).unwrap(), i);

            let f = SysFieldsRow { index_id: id, pos, col_name: name.into() };
            let enc = rec_encode_redundant(&f.to_rec(sc)).unwrap();
            let dec = rec_decode_redundant(&enc.0, enc.1).unwrap();
            prop_assert_eq!(SysFieldsRow::from_rec(&dec).unwrap(), f);
        }
    }
}
