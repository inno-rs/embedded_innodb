//! Random changes of trees with four levels or more, in all page formats,
//! until pages split and merge on several levels at once. Then the trees and
//! all rows are compared with a model.

use std::{
    cmp::Ordering,
    collections::BTreeMap,
    sync::{Arc, mpsc},
    time::Duration,
};

use parking_lot::Mutex;
use rand::{Rng, RngCore, SeedableRng, seq::IteratorRandom};
use rand_chacha::ChaCha8Rng;
use rstest::rstest;

use super::{
    row0env::RowEnv,
    row0ext::BtrExtern,
    row0ins::{InsNode, row_insert_for_client},
    row0row::row_build_row_ref_from_row,
    row0sel::{CurOp, MatchMode, Prebuilt, SrchMode, row_search_for_client},
    row0test::{
        Env, Formats, NORMALIZED, PREFIX, SPACE, TRUNCATED, TYPED,
        validate_extern_pages,
    },
    row0types::{RowTable, col_dtype, data_field, tuple_of},
    row0updn::{UpdNode, row_upd_calc_diff, row_update_for_client},
};
use crate::{
    data::data0types::{DATA_BINARY, DATA_BLOB, DATA_NOT_NULL, DTuple},
    dict::dict0mem::{
        DICT_CLUSTERED, DICT_TF_COMPACT, DICT_TF_FORMAT_SHIFT,
        DICT_TF_FORMAT_ZIP, DICT_TF_ZSSIZE_SHIFT, DICT_UNIQUE, DictTable,
    },
    fut::fut0fut::FilePages,
    innodb::innodb0types::DbErr,
    lock::lock0trx::IsolationLevel,
    page::page0page::page_get_level,
    srv::PageSplit,
    tests::{
        test0event::{Recorder, UndoPlaceFound},
        test0pool::{PoolOpts, pool_from_env},
        test0utils::full_tests,
    },
    trx::trx0purge::TrxPurge,
};

/// The pages of a table.
#[derive(Clone, Copy, Debug)]
enum Pages {
    Redundant,
    Dynamic,
    /// Uncompressed, for the formats that cut separators and what all keys of
    /// a page have in common. Few long keys that begin alike keep the inner
    /// pages full there.
    LongKeys,
    /// Compressed to this many bytes.
    Zip(usize),
}

impl Pages {
    fn zip_size(self) -> usize {
        if let Pages::Zip(n) = self { n } else { 0 }
    }

    fn flags(self) -> u32 {
        let dynamic =
            DICT_TF_COMPACT | (DICT_TF_FORMAT_ZIP << DICT_TF_FORMAT_SHIFT);
        match self {
            Pages::Redundant => 0,
            Pages::Dynamic | Pages::LongKeys => dynamic,
            Pages::Zip(n) => {
                dynamic | ((n / 512).trailing_zeros() << DICT_TF_ZSSIZE_SHIFT)
            }
        }
    }

    /// The lengths of a key and of `b`, so that few records fit on a page.
    fn sizes(self) -> (usize, usize) {
        match self {
            Pages::Zip(1024) => (90, 60),
            Pages::Zip(2048) => (180, 200),
            Pages::Zip(4096) => (400, 300),
            Pages::LongKeys => (1400, 300),
            Pages::Zip(8192) => (900, 300),
            _ => (1700, 300),
        }
    }
}

/// `t(k VARBINARY PRIMARY KEY, s VARBINARY, b BLOB)` with `INDEX (s)`.
async fn create(e: &mut Env, pages: Pages) -> Arc<RowTable> {
    let mut t = DictTable::new("db/t", SPACE, 3, pages.flags());
    t.id = 21;
    let (binary, len) = (DATA_BINARY as u32, pages.sizes().0 as u32);
    for col in ["k", "s"] {
        t.add_col(col, binary, DATA_NOT_NULL as u32, len);
    }
    t.add_col("b", DATA_BLOB as u32, DATA_NOT_NULL as u32, 0);
    let pk = DICT_CLUSTERED | DICT_UNIQUE;
    let indexes: [(_, _, &[_]); 2] =
        [("PRIMARY", pk, &[("k", 0)]), ("by_s", 0, &[("s", 0)])];
    Arc::new(e.create_table(t, &indexes).await)
}

/// `s` and `b`.
type Rest = (Vec<u8>, Vec<u8>);
type Model = BTreeMap<Vec<u8>, Rest>;

fn row(t: &RowTable, k: &[u8], (s, b): &Rest) -> DTuple {
    let mut row = t.row_template();
    for (i, v) in [k, s, b].into_iter().enumerate() {
        row.fields[i] = data_field(col_dtype(&t.dict.cols[i]), v);
    }
    row
}

/// One of the tasks that change the table, each with rows of its own.
struct Writer {
    env: RowEnv,
    t: Arc<RowTable>,
    pages: Pages,
    task: u8,
    rng: ChaCha8Rng,
    rows: Model,
}

impl Writer {
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        let mut v = vec![0; n];
        self.rng.fill_bytes(&mut v);
        v
    }

    /// Most keys have nothing in common, and some begin alike.
    fn key(&mut self) -> Vec<u8> {
        let n = self.pages.sizes().0;
        let mut k = self.bytes(n);
        // In the normalised form, a zero takes two bytes.
        k.iter_mut().for_each(|b| *b |= 1);
        if matches!(self.pages, Pages::LongKeys) {
            let group = self.rng.random_range(0..32);
            let mut group = ChaCha8Rng::seed_from_u64(group);
            group.fill_bytes(&mut k[..n - 20]);
            k.iter_mut().for_each(|b| *b |= 1);
        } else if self.rng.random_bool(0.2) {
            k[..n / 2].fill(b'm');
        }
        k[n - 1] = self.task;
        k
    }

    fn value(&mut self) -> Vec<u8> {
        let max = self.pages.sizes().1;
        let n = match self.rng.random_range(0..100) {
            // On two pages of its own.
            0 => 2 * self.pages.zip_size().clamp(1024, 8192),
            1..25 => max,
            _ => self.rng.random_range(0..max / 4),
        };
        self.bytes(n)
    }

    async fn insert(
        &mut self,
        trx: &Arc<crate::trx::trx0trx::Trx>,
        to: &mut Model,
    ) -> Result<(), DbErr> {
        let (k, rest) = (self.key(), (self.key(), self.value()));
        let mut node = InsNode::new(self.t.clone());
        node.row = row(&self.t, &k, &rest);
        row_insert_for_client(&self.env, trx, &mut node).await?;
        to.insert(k, rest);
        Ok(())
    }

    /// Updates the row `k`, or deletes it.
    async fn update(
        &mut self,
        trx: &Arc<crate::trx::trx0trx::Trx>,
        to: &mut Model,
        k: Vec<u8>,
        is_delete: bool,
    ) -> Result<(), DbErr> {
        let mut node = UpdNode::new(self.t.clone());
        let mut io = self.env.io.mtr().await?;
        let found = row(&self.t, &k, &to[&k]);
        let key = row_build_row_ref_from_row(&self.t, &found)?;
        assert!(node.position_on_ref(&mut io, &key).await?);
        drop(io);
        if is_delete {
            node.is_delete = true;
            row_update_for_client(&self.env, trx, &mut node).await?;
            to.remove(&k);
            return Ok(());
        }
        let old = &to[&k];
        let s = match self.rng.random_bool(0.3) {
            true => self.key(),
            false => old.0.clone(),
        };
        let new = (s, self.value());
        let (before, after) = (row(&self.t, &k, old), row(&self.t, &k, &new));
        node.update = row_upd_calc_diff(&self.t, &before, &after);
        row_update_for_client(&self.env, trx, &mut node).await?;
        to.insert(k, new);
        Ok(())
    }

    /// Begins a transaction that updates rows until its undo log has `n_pages`
    /// pages.
    async fn updates(
        &mut self,
        n_pages: usize,
    ) -> Arc<crate::trx::trx0trx::Trx> {
        let level = IsolationLevel::ReadCommitted;
        let trx = self.env.sys.trx_begin(level).await.unwrap();
        let mut to = self.rows.clone();
        let size = || {
            let logs = trx.undo_logs();
            logs.update_undo.as_ref().map_or(0, |u| u.size as usize)
        };
        while size() < n_pages {
            let k = to.keys().choose(&mut self.rng).unwrap().clone();
            self.update(&trx, &mut to, k, false).await.unwrap();
            trx.mark_sql_stat_end();
        }
        self.rows = to;
        trx
    }

    /// One transaction. `inserts` is the share of inserts among the changes
    /// that aren't updates; the others are deletes.
    async fn transaction(&mut self, inserts: f64) -> Result<(), DbErr> {
        let level = IsolationLevel::ReadCommitted;
        let trx = self.env.sys.trx_begin(level).await?;
        let mut to = self.rows.clone();
        for _ in 0..self.rng.random_range(1..12) {
            let old = to.keys().choose(&mut self.rng).cloned();
            let is_insert = self.rng.random_bool(inserts);
            let is_update = self.rng.random_bool(0.25);
            let r = match old {
                Some(k) if is_update || !is_insert => {
                    self.update(&trx, &mut to, k, !is_update).await
                }
                _ => self.insert(&trx, &mut to).await,
            };
            match r {
                Ok(()) => trx.mark_sql_stat_end(),
                // All of it was rolled back.
                Err(DbErr::Deadlock) => return Ok(()),
                // Others had the frames of the small pool for too long. Only
                // the statement was rolled back.
                Err(DbErr::OutOfMemory) => {
                    println!("a statement found no frame");
                    return trx.rollback(&mut self.env.undoer()).await;
                }
                Err(e) => return Err(e),
            }
        }
        if self.rng.random_bool(0.15) {
            return trx.rollback(&mut self.env.undoer()).await;
        }
        trx.commit().await?;
        self.rows = to;
        Ok(())
    }

    /// Transactions until there are about `n` rows, and then some more.
    async fn run(mut self, n: usize) -> Model {
        let mut left = 20;
        while left > 0 {
            let inserts = match n.cmp(&self.rows.len()) {
                Ordering::Greater => 0.9,
                Ordering::Less => 0.05,
                Ordering::Equal => 0.5,
            };
            if self.rows.len().abs_diff(n) < 20 {
                left -= 1;
            }
            self.transaction(inserts).await.unwrap();
        }
        self.rows
    }
}

/// The rows of the index with the number `index`, in its order.
async fn rows(
    env: &RowEnv,
    t: &Arc<RowTable>,
    index: usize,
) -> Vec<(Vec<u8>, Rest)> {
    let level = IsolationLevel::RepeatableRead;
    let trx = env.sys.trx_begin(level).await.unwrap();
    let mut pb = Prebuilt::new(t.clone(), index);
    pb.need_to_access_clustered = true;
    pb.search_tuple = tuple_of(Vec::new()).into();
    let mut out = Vec::new();
    let mut op = CurOp::MoveTo;
    loop {
        let (mode, any) = (SrchMode::G, MatchMode::Default);
        match row_search_for_client(env, &trx, &mut pb, mode, any, op).await {
            Ok(()) => op = CurOp::Next,
            Err(DbErr::EndOfIndex) => break,
            Err(e) => panic!("{e}"),
        }
        let rec = pb.current().unwrap();
        let mut b = rec.field(4).unwrap().to_vec();
        if rec.is_ext(4) {
            let mut io = env.io.mtr().await.unwrap();
            let mut ext = BtrExtern { io: &mut io, index: &t.clust().def };
            b = ext.ext_full(&b).await.unwrap();
        }
        // Without the encoding of normalised keys.
        let values = t.clust().values(rec).unwrap();
        let get = |i| values.get(i).unwrap().unwrap().to_vec();
        out.push((get(0), (get(3), b)));
        pb.leave_row();
    }
    trx.commit().await.unwrap();
    out
}

/// Compares the table with `model`, checks the trees and the tablespaces, and
/// returns the levels of the indexes.
async fn check(
    e: &Env,
    env: &RowEnv,
    t: &Arc<RowTable>,
    model: &Model,
) -> [usize; 2] {
    for index in [0, 1] {
        let found = rows(env, t, index).await;
        assert!(match index {
            0 => found.is_sorted_by_key(|r| &r.0),
            _ => found.is_sorted_by_key(|r| &r.1.0),
        });
        assert_eq!(found.len(), model.len(), "index {index}");
        assert!(found.into_iter().collect::<Model>() == *model);
    }
    e.validate(t).await;
    let mut io = env.io.mtr().await.unwrap();
    validate_extern_pages(&mut io, t).await;
    let mut levels = [0; 2];
    for (index, levels) in t.indexes.iter().zip(&mut levels) {
        let p = io.page(SPACE, index.def.page).await.unwrap();
        *levels = page_get_level(p) + 1;
    }
    io.commit().await.unwrap();
    levels
}

/// Trees grow, shrink, grow again and become empty. `INNODB_LEVELS_SEED`,
/// `INNODB_LEVELS_ROWS`, `INNODB_LEVELS_FRAMES` (180 or more) and
/// `INNODB_LEVELS_TASKS` choose another run, and `INNODB_STRESS` adds pauses.
async fn grow_and_shrink(
    pages: Pages,
    (key_format, page_format): Formats,
    split: PageSplit,
    n_tasks: usize,
    frames: usize,
) {
    let var = |name: &str, or: u64| {
        std::env::var(name).map_or(or, |s| s.parse().unwrap())
    };
    let seed = var("INNODB_LEVELS_SEED", 1);
    // Inner pages keep only a part of long keys that begin alike.
    let rows = if matches!(pages, Pages::LongKeys) { 600 } else { 200 };
    let n = var("INNODB_LEVELS_ROWS", rows) as usize;
    let frames = var("INNODB_LEVELS_FRAMES", frames as u64) as usize;
    let n_tasks = var("INNODB_LEVELS_TASKS", n_tasks as u64) as usize;
    let mut opts = PoolOpts::new(pool_from_env(), frames);
    opts.zip_size = pages.zip_size();
    let mut e = Env::new_pool_with(opts, key_format).await;
    e.page_format = page_format;
    let t = create(&mut e, pages).await;
    let mut env = e.row_env(&[&t]);
    env.page_split = split;
    let purge = TrxPurge::new(&e.sys);
    let mut models = vec![Model::new(); n_tasks];
    let mut seen = Vec::new();
    for (round, size) in [n, n / 20, n / 2, 0].into_iter().enumerate() {
        let tasks: Vec<_> = (0..n_tasks)
            .zip(models)
            .map(|(task, rows)| {
                let seed = seed * 1000 + (round * 10 + task) as u64;
                let rng = ChaCha8Rng::seed_from_u64(seed);
                let (env, t, task) = (env.clone(), t.clone(), task as u8);
                let w = Writer { env, t, pages, task, rng, rows };
                tokio::spawn(w.run(size / n_tasks))
            })
            .collect();
        models = Vec::new();
        for task in tasks {
            models.push(task.await.unwrap());
        }
        purge.run_until_idle(&mut env.purger()).await.unwrap();
        let all: Model = models.clone().into_iter().flatten().collect();
        seen.push((all.len(), check(&e, &env, &t, &all).await));
    }
    println!("rows and levels: {seen:?}");
    // The height depends on the order of the tasks. As in 1.0.6, a page is only
    // merged or lifted when it loses a record. So a few rows can leave one of the
    // trees with three levels.
    let levels = seen.iter().flat_map(|(_, levels)| levels);
    assert!(levels.clone().max() >= Some(&4), "{seen:?}");
    assert!(levels.min() <= Some(&2), "{seen:?}");
}

/// A few cases for each run of the library.
#[rstest]
#[case::dynamic(Pages::Dynamic, TYPED, PageSplit::Old)]
#[case::truncated_in_steps(Pages::LongKeys, TRUNCATED, PageSplit::New)]
#[case::zip_1k(Pages::Zip(1024), NORMALIZED, PageSplit::Old)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn trees_split_and_merge_on_all_levels(
    #[case] pages: Pages,
    #[case] formats: Formats,
    #[case] split: PageSplit,
) {
    grow_and_shrink(pages, formats, split, 3, 192).await;
}

/// All formats, in a full run.
#[rstest]
#[case::redundant(Pages::Redundant, TYPED, PageSplit::Old)]
#[case::dynamic(Pages::Dynamic, TYPED, PageSplit::Old)]
#[case::prefix(Pages::LongKeys, PREFIX, PageSplit::Old)]
#[case::prefix_in_steps(Pages::LongKeys, PREFIX, PageSplit::New)]
#[case::truncated(Pages::LongKeys, TRUNCATED, PageSplit::Old)]
#[case::truncated_in_steps(Pages::LongKeys, TRUNCATED, PageSplit::New)]
#[case::zip_1k(Pages::Zip(1024), TYPED, PageSplit::Old)]
#[case::zip_1k_normalized(Pages::Zip(1024), NORMALIZED, PageSplit::Old)]
#[case::zip_2k(Pages::Zip(2048), NORMALIZED, PageSplit::Old)]
#[case::zip_4k(Pages::Zip(4096), TYPED, PageSplit::Old)]
#[case::zip_8k(Pages::Zip(8192), NORMALIZED, PageSplit::Old)]
#[case::zip_16k(Pages::Zip(16384), TYPED, PageSplit::Old)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn trees_of_all_formats_split_and_merge(
    #[case] pages: Pages,
    #[case] formats: Formats,
    #[case] split: PageSplit,
    #[values(1, 3)] n_tasks: usize,
    #[values(192, 2048)] frames: usize,
) {
    if full_tests() {
        grow_and_shrink(pages, formats, split, n_tasks, frames).await;
    }
}

/// If an update doesn't fit on its compressed page, it latches all that a split
/// needs, and then tries once more without one. Right before that, another
/// transaction commits. Its undo segment is now the first cached one, and its
/// page is latched. The update has found a place for its undo record already.
///
/// A commit latches the undo page of the last one, too. Here that one had a long
/// log, whose segment isn't cached. Otherwise it would be the page that the
/// update has latched, and the commit would wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn an_update_finds_the_place_of_its_undo_record_once() {
    let pages = Pages::Zip(1024);
    let mut opts = PoolOpts::new(pool_from_env(), 1024);
    opts.zip_size = pages.zip_size();
    let mut e = Env::new_pool_with(opts, TYPED.0).await;
    let t = create(&mut e, pages).await;
    let env = e.row_env(&[&t]);
    let mut writers = [0, 1, 2, 3].map(|task| Writer {
        env: env.clone(),
        t: t.clone(),
        pages,
        task,
        rng: ChaCha8Rng::seed_from_u64(task.into()),
        rows: Model::new(),
    });
    for w in &mut writers {
        while w.rows.len() < 40 {
            w.transaction(1.0).await.unwrap();
        }
    }
    let events = Recorder::default();
    let _listening = events.listen();
    let n_commits = Arc::new(Mutex::new(0));
    let purge = TrxPurge::new(&e.sys);
    for _ in 0..12 {
        purge.run_until_idle(&mut env.purger()).await.unwrap();
        // Each has an undo segment of its own.
        let last = writers[1].updates(1).await;
        let cached = writers[2].updates(1).await;
        let long = writers[3].updates(2).await;
        cached.commit().await.unwrap();
        long.commit().await.unwrap();
        let last = Arc::new(Mutex::new(Some(last)));
        let (env, commit, n) = (env.clone(), last.clone(), n_commits.clone());
        let (began, commits) = mpsc::channel();
        let _paused = events.pause_at(move |found: &UndoPlaceFound| {
            if !found.in_tree {
                return false;
            }
            let Some(trx) = commit.lock().take() else { return false };
            let (env, (tell, told)) = (env.clone(), mpsc::channel());
            let task = tokio::spawn(async move {
                let page = trx
                    .undo_logs()
                    .update_undo
                    .as_ref()
                    .map(|u| u.hdr_page_no);
                trx.commit().await.unwrap();
                let mut m = env.io.mtr().await.unwrap();
                m.page(0, page.unwrap()).await.unwrap();
                let _ = tell.send(());
                tokio::time::sleep(Duration::from_millis(20)).await;
                m.commit().await.unwrap();
            });
            began.send(task).unwrap();
            // The commit may need a page of the update, and then it waits.
            let time = Duration::from_millis(100);
            let told = || told.recv_timeout(time);
            if tokio::task::block_in_place(told).is_ok() {
                *n.lock() += 1;
            }
            false
        });
        writers[0].updates(1).await.commit().await.unwrap();
        for task in commits.try_iter() {
            task.await.unwrap();
        }
        let left = last.lock().take();
        if let Some(trx) = left {
            trx.commit().await.unwrap();
        }
    }
    let n = *n_commits.lock();
    println!("{n} commits came in between");
    assert!(n > 5, "only {n} commits came in between");
    purge.run_until_idle(&mut env.purger()).await.unwrap();
    let all: Model = writers.into_iter().flat_map(|w| w.rows).collect();
    check(&e, &env, &t, &all).await;
}
