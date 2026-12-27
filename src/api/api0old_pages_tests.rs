//! Pages in the prefix format that an older build has written stay readable
//! (docs/design/prefix-compression.md). `fixtures/prefix_pages.bin` is a
//! database of the last build whose separators were whole keys. The engine
//! was running when its files were copied: some pages exist only in the log,
//! some splits aren't finished, and one transaction is open.

use std::{collections::BTreeMap, path::Path};

use rstest::rstest;

use super::{
    api0prefix_tests::{create, create_index, schema, start, types},
    api0truncated_tests, *,
};
use crate::{
    rem::rem0types::{DICT_PREFIX_PAGES, DICT_TRUNCATED_PAGES},
    srv::{KeyFormat, PageFormat, PageSplit},
    tests::test0rules::{Plant, plant},
};

const FILES: [&str; 4] = ["ibdata1", "ib_logfile0", "ib_logfile1", "db/t.ibd"];

/// `k` and the length of `b` of the row `id`. All `k` begin with the same 60
/// bytes, and there are ten groups with 100 more bytes in common.
fn row(id: u32) -> (Vec<u8>, usize) {
    let group = [b'a' + (id % 10) as u8; 100];
    let k = [&[b'c'; 60], &group[..], format!("{id:06}").as_bytes()].concat();
    (k, 100 + id as usize % 300)
}

/// The rows in the fixture: `id` and the length of `b`.
fn rows() -> BTreeMap<u32, usize> {
    (0..700).filter(|id| id % 7 != 3).map(|id| (id, row(id).1)).collect()
}

async fn put(c: &mut Cursor<'_>, id: u32) {
    let (k, b) = row(id);
    let mut t = c.clust_read_tuple_create();
    t.write_u32(0, id).unwrap();
    t.col_set_value(1, Some(&k)).unwrap();
    t.col_set_value(2, Some(&vec![b'b'; b])).unwrap();
    c.insert_row(&t).await.unwrap();
}

async fn delete(c: &mut Cursor<'_>, id: u32) {
    c.set_lock_mode(LckMode::X).await.unwrap();
    let mut key = c.clust_search_tuple_create();
    key.write_u32(0, id).unwrap();
    assert_eq!(c.moveto(&key, SrchMode::Ge).await.into_result().unwrap(), 0);
    c.delete_row().await.unwrap();
}

/// One transaction with `work` on `table`.
async fn change(e: &Engine, table: &str, work: impl AsyncFnOnce(&mut Cursor)) {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table(table, Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    work(&mut c).await;
    drop(c);
    trx.commit().await.unwrap();
}

/// Writes the fixture. It has to run in the older build.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "makes the fixture"]
async fn write_the_fixture() {
    let dir = tempfile::tempdir().unwrap();
    let mut e =
        start(dir.path(), PageFormat::Prefix, KeyFormat::Normalized).await;
    create(&e, &schema("db/t", TblFmt::Dynamic)).await.unwrap();
    create_index(&e, "db/t", "by_k", "k", 500).await.unwrap();
    // The ids come in no order.
    let ids: Vec<u32> = (0..700).map(|i| i * 237 % 700).collect();
    for (i, ids) in ids.chunks(50).enumerate() {
        if i == 12 {
            // A new log is shorter. From here on, the changes are only in it.
            e.shutdown(ShutdownMode::Normal).await.unwrap();
            for log in &FILES[1..3] {
                std::fs::remove_file(dir.path().join(log)).unwrap();
            }
            e = start(dir.path(), PageFormat::Prefix, KeyFormat::Normalized)
                .await;
            plant(Some(Plant::SplitsLeftBehind));
        }
        change(&e, "db/t", async |c| {
            for &id in ids {
                put(c, id).await;
            }
        })
        .await;
    }
    change(&e, "db/t", async |c| {
        for id in (0..700).filter(|id| id % 7 == 3) {
            delete(c, id).await;
        }
    })
    .await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    for id in 5000..5010 {
        put(&mut c, id).await;
    }
    // Its commit writes the log of the open transaction, too.
    create(&e, &schema("db/other", TblFmt::Dynamic)).await.unwrap();
    pack(dir.path());
    drop(c);
    trx.rollback().await.unwrap();
    plant(None);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Each file: the length and the compressed length (4 bytes), and the bytes.
fn pack(dir: &Path) {
    let mut out = vec![];
    for name in FILES {
        let file = std::fs::read(dir.join(name)).unwrap();
        let mut len = file.len() as libz_sys::uLong + 100_000;
        let mut z = vec![0; len as usize];
        // SAFETY: both buffers have the lengths that are passed.
        let r = unsafe {
            libz_sys::compress2(
                z.as_mut_ptr(),
                &mut len,
                file.as_ptr(),
                file.len() as libz_sys::uLong,
                9,
            )
        };
        assert_eq!(r, libz_sys::Z_OK);
        out.extend((file.len() as u32).to_be_bytes());
        out.extend((len as u32).to_be_bytes());
        out.extend(&z[..len as usize]);
    }
    std::fs::write("src/api/fixtures/prefix_pages.bin", out).unwrap();
}

/// The files of the fixture in `dir`.
fn unpack(dir: &Path) {
    let mut z = &include_bytes!("fixtures/prefix_pages.bin")[..];
    std::fs::create_dir(dir.join("db")).unwrap();
    for name in FILES {
        let size = |at: usize| {
            u32::from_be_bytes(z[at..at + 4].try_into().unwrap()) as usize
        };
        let mut file = vec![0; size(0)];
        let (data, rest) = z[8..].split_at(size(4));
        z = rest;
        let mut len = file.len() as libz_sys::uLong;
        // SAFETY: both buffers have the lengths that are passed.
        let r = unsafe {
            libz_sys::uncompress(
                file.as_mut_ptr(),
                &mut len,
                data.as_ptr(),
                data.len() as libz_sys::uLong,
            )
        };
        assert_eq!((r, len as usize), (libz_sys::Z_OK, file.len()));
        std::fs::write(dir.join(name), file).unwrap();
    }
}

/// Reads the table through both indexes, in both directions.
async fn check(e: &Engine, rows: &BTreeMap<u32, usize>) {
    for type_ in types(e, "db/t").await {
        let bits = type_ & (DICT_PREFIX_PAGES | DICT_TRUNCATED_PAGES);
        assert_eq!(bits, DICT_PREFIX_PAGES);
    }
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let clust = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut by_k: Vec<u32> = rows.keys().copied().collect();
    by_k.sort_by_key(|id| row(*id).0);
    for (name, want) in
        [("PRIMARY", rows.keys().copied().collect()), ("by_k", by_k)]
    {
        let mut c = clust.open_index_using_name(name).await.unwrap();
        c.set_cluster_access();
        let mut t = clust.clust_read_tuple_create();
        for forwards in [true, false] {
            let mut ids = vec![];
            let mut r =
                if forwards { c.first().await } else { c.last().await };
            while r.is_ok() {
                c.read_row(&mut t).await.unwrap();
                let id = t.read_u32(0).unwrap().unwrap();
                assert_eq!(t.col_get_value(1).unwrap().unwrap(), row(id).0);
                assert_eq!(t.col_get_len(2).unwrap(), Some(rows[&id]));
                ids.push(id);
                r = if forwards { c.next().await } else { c.prev().await };
            }
            assert_eq!(r.unwrap_err(), DbErr::EndOfIndex);
            if !forwards {
                ids.reverse();
            }
            assert_eq!(ids, want, "{name}, forwards: {forwards}");
        }
    }
    drop(clust);
    trx.commit().await.unwrap();
}

/// This build recovers the database, reads its pages and changes them. That
/// finishes the splits, and merges pages whose limits are whole keys.
#[rstest]
#[tokio::test]
async fn pages_of_an_older_build(
    #[values(PageFormat::Prefix, PageFormat::Truncated)] format: PageFormat,
    #[values(PageSplit::Old, PageSplit::New)] split: PageSplit,
) {
    let dir = tempfile::tempdir().unwrap();
    unpack(dir.path());
    let mut rows = rows();
    let e = api0truncated_tests::start(dir.path(), format, split).await;
    check(&e, &rows).await;
    let new = (0..700).filter(|id| id % 7 == 3).chain(700..1000);
    change(&e, "db/t", async |c| {
        for id in new {
            put(c, id).await;
            rows.insert(id, row(id).1);
        }
    })
    .await;
    check(&e, &rows).await;
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();

    let e = api0truncated_tests::start(dir.path(), format, split).await;
    change(&e, "db/t", async |c| {
        for id in (0..1000).filter(|id| id % 20 != 0) {
            delete(c, id).await;
            rows.remove(&id);
        }
    })
    .await;
    api0truncated_tests::purge(&e).await;
    check(&e, &rows).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
