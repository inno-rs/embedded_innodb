#[cfg(test)]
mod tests {
    use proptest::{collection::vec, option, prelude::*};

    use crate::{
        innodb::innodb0types::PageId,
        log::log0recv::{
            DATA_TRX_ID_LEN, IndexDesc, InsertInfo, InsertRec, MlogBody,
            MlogRecord, ParseError, SysVals, UpdField, UpdVector, encode_addr,
            encode_eight_bytes, encode_insert, encode_mtr_group,
            encode_number, recv_parse_log_rec, recv_parse_mtr_group,
        },
        mach::mach0data::mach_push_compressed,
        mtr::mtr0types::{MLOG_SINGLE_REC_FLAG, MlogType, MlogType::*},
    };

    /// The numbers of a record are put together before they go into the log.
    /// That gives the same bytes as writing one after the other, for each
    /// length of each number.
    #[test]
    fn numbers_together_are_the_same_as_alone() {
        // The shortest and the longest of each length.
        let edges = [7, 14, 21, 28, 32].map(|bits| u32::MAX >> (32 - bits));
        let edges = edges.iter().flat_map(|&e| [e, e.saturating_add(1)]);
        let numbers: Vec<u32> = [0, 1].into_iter().chain(edges).collect();
        // Something is there already, with and without room behind it.
        for room in [0, 100] {
            let start = || {
                let mut out = Vec::with_capacity(3 + room);
                out.extend([1, 2, 3]);
                out
            };
            for &a in &numbers {
                for &b in &numbers {
                    let (mut alone, mut together) = (start(), start());
                    alone.push(MLogInitFilePage as u8);
                    mach_push_compressed(&mut alone, a);
                    mach_push_compressed(&mut alone, b);
                    MlogRecord::new(MLogInitFilePage, a, b, MlogBody::Empty)
                        .encode(&mut together);
                    assert_eq!(together, alone);

                    for cursor_offset in [None, Some(0x1234)] {
                        for n in [0, 5, 63, 64, 9_000] {
                            let data = vec![7u8; n];
                            let info = Some(InsertInfo {
                                info_and_status_bits: 0x20,
                                origin_offset: a,
                                mismatch_index: b,
                            });
                            for info in [None, info] {
                                let mut alone = start();
                                if let Some(off) = cursor_offset {
                                    alone.extend(u16::to_be_bytes(off));
                                }
                                let len = (n as u32) << 1;
                                let len = len | info.is_some() as u32;
                                mach_push_compressed(&mut alone, len);
                                if let Some(i) = &info {
                                    alone.push(i.info_and_status_bits);
                                    mach_push_compressed(&mut alone, a);
                                    mach_push_compressed(&mut alone, b);
                                }
                                alone.extend(&data);
                                let mut together = start();
                                let data = &data[..];
                                let rec =
                                    InsertRec { cursor_offset, info, data };
                                encode_insert(&mut together, &rec);
                                assert_eq!(together, alone);
                            }
                        }
                    }
                }
            }
        }
    }

    /// The short way of a number into the log gives the same bytes, for each
    /// length of the compressed numbers.
    #[test]
    fn numbers_are_encoded_as_records() {
        let edges = [7, 8, 14, 16, 21, 28, 32, 39, 40, 46, 53, 60, 64];
        let mut values = vec![0, 1];
        for bits in edges {
            let top = u64::MAX >> (64 - bits);
            values.extend([top, top - 1, top.wrapping_add(1)]);
        }
        let offset = 0x1234;
        for &page in &values {
            let id =
                PageId { space_id: (page >> 3) as u32, page_no: page as u32 };
            let record = |ty, body| {
                MlogRecord::new(ty, id.space_id, id.page_no, body).to_bytes()
            };
            for &value in &values {
                for (ty, bits) in
                    [(MLog1Byte, 8), (MLog2Bytes, 16), (MLog4Bytes, 32)]
                {
                    let value = (value & (u64::MAX >> (64 - bits))) as u32;
                    let mut out = Vec::new();
                    encode_number(&mut out, ty, id, offset.into(), value);
                    assert_eq!(
                        out,
                        record(ty, MlogBody::NBytes { offset, value })
                    );
                }
                let (to, byte_off) = (value as u32, (value >> 9) as u16);
                let (mut out, mut alone) = (Vec::new(), Vec::new());
                encode_addr(&mut out, id, offset.into(), to, byte_off);
                encode_number(&mut alone, MLog4Bytes, id, offset.into(), to);
                let (at, off) = (usize::from(offset) + 4, byte_off.into());
                encode_number(&mut alone, MLog2Bytes, id, at, off);
                assert_eq!(out, alone);

                let mut out = Vec::new();
                encode_eight_bytes(&mut out, id, offset.into(), value);
                let body = MlogBody::EightBytes { offset, value };
                assert_eq!(out, record(MLog8Bytes, body));
            }
        }
    }

    fn index(comp: bool) -> BoxedStrategy<Option<IndexDesc>> {
        if !comp {
            return Just(None).boxed();
        }
        prop_oneof![
            // Secondary-index style: n_uniq == n.
            vec(any::<u16>(), 1..6).prop_map(|fields| Some(IndexDesc {
                n_uniq: fields.len() as u16,
                fields
            })),
            // Clustered: n_uniq key fields, DB_TRX_ID, DB_ROLL_PTR, rest.
            (vec(any::<u16>(), 1..4), vec(any::<u16>(), 0..4)).prop_map(
                |(key, rest)| {
                    let n_uniq = key.len() as u16;
                    let mut fields = key;
                    fields.push(0x8000 | DATA_TRX_ID_LEN);
                    fields.push(0x8000 | 7);
                    fields.extend(rest);
                    Some(IndexDesc { n_uniq, fields })
                }
            ),
        ]
        .boxed()
    }

    fn page_off() -> impl Strategy<Value = u16> {
        0u16..16384
    }

    fn sys() -> impl Strategy<Value = SysVals> {
        (any::<u32>(), any::<[u8; 7]>(), any::<u64>()).prop_map(
            |(pos, roll_ptr, trx_id)| SysVals { pos, roll_ptr, trx_id },
        )
    }

    fn insert(short: bool) -> impl Strategy<Value = InsertRec> {
        (
            page_off(),
            option::of((any::<u8>(), 0u32..16384, 0u32..16384)),
            vec(any::<u8>(), 0..40),
        )
            .prop_map(move |(off, info, data)| InsertRec {
                cursor_offset: (!short).then_some(off),
                info: info.map(|(b, o, m)| InsertInfo {
                    info_and_status_bits: b,
                    origin_offset: o,
                    mismatch_index: m,
                }),
                data,
            })
    }

    fn body(ty: MlogType) -> BoxedStrategy<MlogBody> {
        let comp = ty.is_compact();
        match ty {
            MLog1Byte => (page_off(), 0u32..=0xFF)
                .prop_map(|(offset, value)| MlogBody::NBytes { offset, value })
                .boxed(),
            MLog2Bytes => (page_off(), 0u32..=0xFFFF)
                .prop_map(|(offset, value)| MlogBody::NBytes { offset, value })
                .boxed(),
            MLog4Bytes => (page_off(), any::<u32>())
                .prop_map(|(offset, value)| MlogBody::NBytes { offset, value })
                .boxed(),
            MLog8Bytes => (page_off(), any::<u64>())
                .prop_map(|(offset, value)| MlogBody::EightBytes {
                    offset,
                    value,
                })
                .boxed(),
            MLogWriteString => (0u16..16000, vec(any::<u8>(), 0..300))
                .prop_map(|(offset, data)| MlogBody::WriteString {
                    offset,
                    data,
                })
                .boxed(),
            MLogRecInsert | MLogCompRecInsert => (index(comp), insert(false))
                .prop_map(|(index, rec)| MlogBody::RecInsert { index, rec })
                .boxed(),
            MLogRecClustDeleteMark | MLogCompRecClustDeleteMark => {
                (index(comp), any::<u8>(), any::<u8>(), sys(), 0u16..=16384)
                    .prop_map(|(index, flags, val, sys, offset)| {
                        MlogBody::ClustDeleteMark {
                            index,
                            flags,
                            val,
                            sys,
                            offset,
                        }
                    })
                    .boxed()
            }
            MLogRecSecDeleteMark | MLogCompRecSecDeleteMark => {
                (index(comp), any::<u8>(), 0u16..=16384)
                    .prop_map(|(index, val, offset)| MlogBody::SecDeleteMark {
                        index,
                        val,
                        offset,
                    })
                    .boxed()
            }
            MLogRecUpdateInPlace | MLogCompRecUpdateInPlace => (
                index(comp),
                any::<u8>(),
                sys(),
                0u16..=16384,
                any::<u8>(),
                vec(
                    (any::<u32>(), option::of(vec(any::<u8>(), 0..20)))
                        .prop_map(|(field_no, data)| UpdField {
                            field_no,
                            data,
                        }),
                    0..5,
                ),
            )
                .prop_map(|(index, flags, sys, offset, info_bits, fields)| {
                    MlogBody::UpdateInPlace {
                        index,
                        flags,
                        sys,
                        offset,
                        update: UpdVector { info_bits, fields },
                    }
                })
                .boxed(),
            MLogRecDelete | MLogCompRecDelete => (index(comp), 0u16..=16384)
                .prop_map(|(index, offset)| MlogBody::RecDelete {
                    index,
                    offset,
                })
                .boxed(),
            MLogListEndDelete
            | MLogListStartDelete
            | MLogCompListEndDelete
            | MLogCompListStartDelete => (index(comp), any::<u16>())
                .prop_map(|(index, offset)| MlogBody::ListDelete {
                    index,
                    offset,
                })
                .boxed(),
            MLogListEndCopyCreated | MLogCompListEndCopyCreated => {
                (index(comp), vec(insert(true), 0..5))
                    .prop_map(|(index, recs)| MlogBody::ListEndCopyCreated {
                        index,
                        recs,
                    })
                    .boxed()
            }
            MLogPageReorganize | MLogCompPageReorganize => index(comp)
                .prop_map(|index| MlogBody::PageReorganize { index })
                .boxed(),
            MLogRecMinMark | MLogCompRecMinMark => any::<u16>()
                .prop_map(|offset| MlogBody::MinMark { offset })
                .boxed(),
            MLogUndoInsert => vec(any::<u8>(), 0..200)
                .prop_map(|data| MlogBody::UndoInsert { data })
                .boxed(),
            MLogUndoInit => any::<u32>()
                .prop_map(|undo_type| MlogBody::UndoInit { undo_type })
                .boxed(),
            MLogUndoHdrCreate | MLogUndoHdrReuse => any::<u64>()
                .prop_map(|trx_id| MlogBody::UndoHdr { trx_id })
                .boxed(),
            MLogFileCreate | MLogFileDelete | MLogFileCreate2
            | MLogFileRename => {
                let rename = ty == MLogFileRename;
                let c2 = ty == MLogFileCreate2;
                (any::<u32>(), vec(1u8..=255, 1..30), vec(1u8..=255, 1..30))
                    .prop_map(move |(flags, mut name, mut new)| {
                        name.push(0);
                        new.push(0);
                        MlogBody::FileOp {
                            flags: if c2 { flags } else { 0 },
                            name,
                            new_name: rename.then_some(new),
                        }
                    })
                    .boxed()
            }
            MLogPageSetHighKey => (0u8..2, vec(any::<u8>(), 0..40), 5u16..9)
                .prop_map(|(flags, mut data, header)| {
                    if data.len() <= header.into() {
                        data.clear();
                    }
                    let header = if data.is_empty() { 0 } else { header };
                    MlogBody::SetHighKey { flags, header, data }
                })
                .boxed(),
            MLogPageSetLimits => (
                index(true),
                0u8..2,
                vec(any::<u8>(), 0..40),
                prop::option::of(vec(any::<u8>(), 0..40)),
            )
                .prop_map(|(index, unfinished, high, low)| {
                    MlogBody::SetLimits {
                        index,
                        flags: 2 + unfinished + 4 * u8::from(low.is_none()),
                        n_left_out: 0,
                        high,
                        low: low.unwrap_or_default(),
                    }
                })
                .boxed(),
            _ => Just(MlogBody::Empty).boxed(),
        }
    }

    fn page_types() -> Vec<MlogType> {
        MlogType::ALL
            .into_iter()
            .filter(|t| {
                !matches!(
                    t,
                    MLogMultiRecEnd
                        | MLogDummyRecord
                        | MLogZipWriteNodePtr
                        | MLogZipWriteBlobPtr
                        | MLogZipWriteHeader
                        | MLogZipPageCompress
                )
            })
            .collect()
    }

    fn record() -> impl Strategy<Value = MlogRecord> {
        proptest::sample::select(page_types()).prop_flat_map(|ty| {
            (any::<u32>(), 0u32..=0x8FFF_FFFF, body(ty)).prop_map(
                move |(space, page_no, body)| {
                    MlogRecord::new(ty, space, page_no, body)
                },
            )
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2048))]

        #[test]
        fn record_round_trip(rec in record(), tail in vec(any::<u8>(), 0..4)) {
            let mut bytes = rec.to_bytes();
            let n = bytes.len();
            bytes.extend(tail);
            let (got, len) = recv_parse_log_rec(&bytes).unwrap();
            prop_assert_eq!(len, n);
            prop_assert_eq!(got, rec);
        }

        #[test]
        fn truncated_record_is_incomplete(rec in record()) {
            let bytes = rec.to_bytes();
            for cut in 0..bytes.len() {
                match recv_parse_log_rec(&bytes[..cut]) {
                    Err(ParseError::Incomplete) => {}
                    // A shorter record of the same type may parse when a
                    // length field is cut, never past the cut.
                    Ok((_, len)) => prop_assert!(len <= cut),
                    Err(e) => prop_assert!(false, "{e:?} at cut {cut}"),
                }
            }
        }

        #[test]
        fn group_round_trip(recs in vec(record(), 1..5)) {
            let bytes = encode_mtr_group(&recs);
            let g = recv_parse_mtr_group(&bytes).unwrap();
            prop_assert_eq!(g.len, bytes.len());
            let mut want = recs.clone();
            if want.len() == 1 {
                want[0].single_rec = true;
            } else {
                want.push(MlogRecord::multi_rec_end());
            }
            prop_assert_eq!(g.records, want);
        }

        #[test]
        fn parser_is_total(bytes in vec(any::<u8>(), 0..64)) {
            if let Ok((_, len)) = recv_parse_log_rec(&bytes) {
                prop_assert!(len <= bytes.len());
            }
            if let Ok(g) = recv_parse_mtr_group(&bytes) {
                prop_assert!(g.len <= bytes.len());
            }
        }
    }

    // Byte-level goldens, from the reference writers in mtr/mtr0log.c
    // (`mlog_write_ulint`, `mlog_write_dulint`, `mlog_log_string`).
    #[test]
    fn simple_record_bytes() {
        let r = MlogRecord::new(
            MLog4Bytes,
            0,
            5,
            MlogBody::NBytes { offset: 38, value: 0xFFFF_FFFF },
        );
        assert_eq!(
            r.to_bytes(),
            [4, 0, 5, 0, 38, 0xF0, 0xFF, 0xFF, 0xFF, 0xFF]
        );
        let r = MlogRecord::new(
            MLog2Bytes,
            0x1234,
            0x10_0000,
            MlogBody::NBytes { offset: 24, value: 0x45BF },
        );
        assert_eq!(
            r.to_bytes(),
            [2, 0x92, 0x34, 0xD0, 0x00, 0x00, 0, 24, 0xC0, 0x45, 0xBF]
        );
        let r = MlogRecord::new(
            MLog8Bytes,
            1,
            2,
            MlogBody::EightBytes { offset: 16, value: 0x1_0000_2000 },
        );
        assert_eq!(r.to_bytes(), [8, 1, 2, 0, 16, 1, 0, 0, 0x20, 0]);
        let r = MlogRecord::new(
            MLogWriteString,
            0,
            0,
            MlogBody::WriteString { offset: 100, data: b"ab".to_vec() },
        );
        assert_eq!(r.to_bytes(), [30, 0, 0, 0, 100, 0, 2, b'a', b'b']);
        assert_eq!(
            encode_mtr_group(&[MlogRecord::new(
                MLogInitFilePage,
                0,
                3,
                MlogBody::Empty
            )]),
            [29 | MLOG_SINGLE_REC_FLAG, 0, 3]
        );
    }

    #[test]
    fn corrupt_and_unsupported_inputs() {
        // Unknown type 28 (MLOG_LSN is debug-only in 1.0.6).
        assert!(matches!(
            recv_parse_log_rec(&[28, 0, 0]),
            Err(ParseError::Corrupt(_))
        ));
        // Page number above 0x8FFFFFFF.
        assert!(matches!(
            recv_parse_log_rec(&[29, 0, 0xF0, 0x90, 0, 0, 0]),
            Err(ParseError::Corrupt(_))
        ));
        // MLOG_1BYTE with a value above 0xFF.
        assert!(matches!(
            recv_parse_log_rec(&[1, 0, 0, 0, 0, 0x81, 0x00]),
            Err(ParseError::Corrupt(_))
        ));
        // MLOG_ZIP_WRITE_HEADER: 2 data bytes missing; an empty write.
        assert_eq!(
            recv_parse_log_rec(&[50, 0, 0, 1, 2]),
            Err(ParseError::Incomplete)
        );
        assert!(matches!(
            recv_parse_log_rec(&[50, 0, 0, 1, 0]),
            Err(ParseError::Corrupt(_))
        ));
        // A flagged record inside a multi-record group.
        let mut g = MlogRecord::new(MLogInitFilePage, 0, 1, MlogBody::Empty)
            .to_bytes();
        g.extend([29 | MLOG_SINGLE_REC_FLAG, 0, 2, 31]);
        assert!(matches!(
            recv_parse_mtr_group(&g),
            Err(ParseError::Corrupt(_))
        ));
    }
}
