//! A disk in memory for the Shuttle tests of the log and the buffer pool.
//!
//! Each operation takes a while, in which the other tasks go on. It knows
//! what is durable: an fsync covers the writes that were done when it began,
//! and nothing else. It reports what it does as the events of
//! [`test0event`](crate::tests::test0event), so the rules of
//! [`test0rules`](crate::tests::test0rules) can be checked afterwards, and it
//! checks these at once:
//!
//! * No two writes to the same place are under way at the same time.
//! * A page isn't replaced by an older image of itself.
//! * Before a page is written home, a copy of it is durable in the
//!   doublewrite buffer.
//! * A copy in the doublewrite buffer is replaced only when the page is
//!   durable at home.
//!
//! The disk itself uses `std` mutexes: they are no part of what is tested,
//! and need no schedules of their own.

use std::{
    collections::BTreeMap,
    fmt, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use shuttle::rand::{Rng, thread_rng};
use shuttle_tokio::task::{spawn, yield_now};

use crate::{
    buf::pool::{
        BufPool, BufPoolConfig, LsnSource, NoRedo, PoolDeps, PoolImpl,
        dblwr::DblwrArea,
        runtime::{BoxFuture, Sleeper, Spawner},
    },
    buf::{
        buf0checksum::buf_flush_init_for_writing,
        buf0zip::buf_flush_init_for_writing_zip,
    },
    fil::{
        fil0fil::Fil,
        fil0types::{FilHeader, FilType},
    },
    fsp::{fsp0io::SysAutoExtend, fsp0types::fsp_page_size},
    innodb::innodb0types::{Lsn, PageId, SpaceId},
    lock::lock0lock::LockSys,
    log::{
        log0block::{
            log_block_checksum_is_ok_or_old_format, log_block_get_data_len,
            log_block_get_hdr_no,
        },
        log0group::{Checkpoint, LogGroupGeometry, recv_find_max_checkpoint},
        log0types::{
            LOG_BLOCK_HDR_SIZE, LOG_BLOCK_SIZE, LOG_BLOCK_TRL_SIZE,
            LOG_FILE_HDR_SIZE, LOG_START_LSN,
        },
    },
    mtr::{
        mtr0env::{PageEnv, PoolStack},
        mtr0mtr::{LogSink, MtrEnv},
    },
    os::{
        os0file::{CreateMode, OsError, OsResult},
        os0io::{IoBackend, IoFile, IoFuture, RawBuf, RawIoFuture},
    },
    tests::{test0event::PageImage, test0pool::zip_space_flags},
    ut::ut0probe::probe,
};

/// The one file of tablespace `space`.
pub(crate) fn data_file(space: SpaceId) -> String {
    if space == 0 { "ibdata1".into() } else { format!("t{space}.ibd") }
}

pub(crate) const LOG_LOST: &str =
    "the log on the disk is not what was appended";
pub(crate) const TWO_WRITES: &str = "two writes to one place at once";
pub(crate) const OLDER_IMAGE: &str = "an older image replaces a newer one";
pub(crate) const NO_COPY: &str = "no durable copy in the doublewrite buffer";
pub(crate) const COPY_REPLACED: &str =
    "the doublewrite copy is replaced, but its page is not durable";

/// The pool's runtime: tasks of Shuttle. There is no clock, so a sleep only
/// lets others go on.
#[derive(Debug)]
pub(crate) struct ShuttleRuntime;

impl Spawner for ShuttleRuntime {
    fn spawn(&self, f: BoxFuture<'static, ()>) {
        drop(spawn(f));
    }
}

impl Sleeper for ShuttleRuntime {
    fn sleep(&self, _: Duration) -> BoxFuture<'static, ()> {
        Box::pin(yield_now())
    }
}

/// Mini-transactions on a pool for tablespaces with these numbers of pages. It
/// only counts LSNs. There are no files, so it must be large enough to keep
/// all pages that a test uses.
pub(crate) fn memory_env(
    spaces: &[(SpaceId, u32)],
    frames: usize,
    autoextend: Option<SysAutoExtend>,
    lock_sys: Option<LockSys>,
) -> PageEnv {
    env_on(Fil::new(10), spaces, |_| 0, frames, autoextend, lock_sys)
}

/// The same on the files of `disk`, so that pages can leave the pool. Those
/// that it has already say whether they are compressed.
pub(crate) fn disk_env(
    disk: &ShuttleDisk,
    spaces: &[(SpaceId, u32)],
    frames: usize,
    lock_sys: Option<LockSys>,
) -> PageEnv {
    let fil = Fil::with_backend(10, Default::default(), disk.backend());
    let zip_size = |space| disk.zip_size(space);
    env_on(fil, spaces, zip_size, frames, None, lock_sys)
}

fn env_on(
    fil: Fil,
    spaces: &[(SpaceId, u32)],
    zip_size: impl Fn(SpaceId) -> usize,
    frames: usize,
    autoextend: Option<SysAutoExtend>,
    lock_sys: Option<LockSys>,
) -> PageEnv {
    let fil = Arc::new(fil);
    for &(space, pages) in spaces {
        let name = data_file(space);
        let flags = zip_space_flags(zip_size(space));
        assert!(fil.space_create(&name, space, flags, FilType::FilTablespace));
        assert!(fil.node_create(&name, pages as usize, space, false));
    }
    let mut config = BufPoolConfig::with_frames(frames);
    config.pool_impl = PoolImpl::Hash;
    // The same places in every process, for a replay.
    config.lot_buckets = 1;
    config.hash_shards = 1;
    config.use_checksums = false;
    let lsn = Arc::new(LsnSource::default());
    let deps = PoolDeps {
        fil: fil.clone(),
        wal: Arc::new(NoRedo::new(lsn.clone())),
        doublewrite: None,
        runtime: Arc::new(ShuttleRuntime),
        background_flusher: false,
    };
    let pool = BufPool::new(config, deps).unwrap();
    let env = MtrEnv::new(fil, autoextend, lock_sys);
    let sink = LogSink::NoRedo(lsn);
    PageEnv::from(Arc::new(PoolStack::new(pool, sink, env)))
}

/// Lets the other tasks go on for up to `max` turns.
pub(crate) async fn pause(max: u32) {
    for _ in 0..thread_rng().gen_range(0..=max) {
        yield_now().await;
    }
}

/// The unit of a file: a page of a data file, a block of a log file.
#[derive(Clone)]
struct Unit {
    /// Counts the writes of the disk, to tell old from new.
    no: u64,
    bytes: Arc<[u8]>,
}

#[derive(Default)]
struct FileState {
    /// Of a compressed tablespace.
    zip_size: usize,
    len: u64,
    /// By the number of the unit. What isn't here is zero.
    written: BTreeMap<u64, Unit>,
    durable: BTreeMap<u64, Unit>,
    /// The units of the writes that are under way.
    writing: Vec<std::ops::Range<u64>>,
}

struct State {
    files: BTreeMap<PathBuf, FileState>,
    n_writes: u64,
    /// The pages of which a read fails.
    fails: Arc<dyn Fn(PageId) -> bool + Send + Sync>,
    /// The pages for which the disk is full.
    full: Arc<dyn Fn(PageId) -> bool + Send + Sync>,
    /// The end of the durable log.
    synced_log: Lsn,
}

struct Inner {
    st: StdMutex<State>,
    geometry: LogGroupGeometry,
    dblwr: Option<DblwrArea>,
    /// Looks at every page that is written home.
    check_image: fn(&[u8]),
}

#[derive(Clone)]
pub(crate) struct ShuttleDisk(Arc<Inner>);

impl fmt::Debug for ShuttleDisk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ShuttleDisk")
    }
}

fn is_log(path: &Path) -> bool {
    path.to_str().is_some_and(|p| p.contains("ib_logfile"))
}

impl FileState {
    fn unit_size(&self, path: &Path) -> usize {
        if is_log(path) {
            LOG_BLOCK_SIZE
        } else {
            fsp_page_size(self.zip_size)
        }
    }
}

fn image(page: &[u8]) -> PageImage {
    let h = FilHeader::of(page);
    let page = PageId { space_id: h.space_id.get(), page_no: h.page_no.get() };
    PageImage { page, lsn: h.lsn.get() }
}

impl ShuttleDisk {
    /// A disk for a new log of `geometry` and a pool with the doublewrite
    /// buffer `dblwr`. `check_image` looks at every page before it is
    /// written home.
    pub(crate) fn new(
        geometry: LogGroupGeometry,
        dblwr: Option<DblwrArea>,
        check_image: fn(&[u8]),
    ) -> Self {
        let st = State {
            files: BTreeMap::new(),
            n_writes: 0,
            fails: Arc::new(|_| false),
            full: Arc::new(|_| false),
            synced_log: LOG_START_LSN,
        };
        let st = StdMutex::new(st);
        Self(Arc::new(Inner { st, geometry, dblwr, check_image }))
    }

    pub(crate) fn backend(&self) -> Arc<dyn IoBackend> {
        Arc::new(self.clone())
    }

    /// Creates the file of `space` with `n_pages` pages, and puts `pages`
    /// into it.
    pub(crate) fn format(
        &self,
        space: SpaceId,
        n_pages: u32,
        pages: impl Iterator<Item = (u32, Arc<[u8]>)>,
    ) {
        self.format_zip(space, n_pages, 0, pages);
    }

    /// The same for a tablespace with compressed pages of `zip_size` bytes, or
    /// 0.
    pub(crate) fn format_zip(
        &self,
        space: SpaceId,
        n_pages: u32,
        zip_size: usize,
        pages: impl Iterator<Item = (u32, Arc<[u8]>)>,
    ) {
        let units: BTreeMap<_, _> = pages
            .map(|(no, bytes)| (u64::from(no), Unit { no: 0, bytes }))
            .collect();
        let file = FileState {
            zip_size,
            len: u64::from(n_pages) * fsp_page_size(zip_size) as u64,
            durable: units.clone(),
            written: units,
            writing: Vec::new(),
        };
        self.0.st.lock().unwrap().files.insert(data_file(space).into(), file);
    }

    fn zip_size(&self, space: SpaceId) -> usize {
        let st = self.0.st.lock().unwrap();
        let file = st.files.get(Path::new(&data_file(space)));
        file.map_or(0, |file| file.zip_size)
    }

    /// From now on, a read of a page fails if `fails` says so.
    pub(crate) fn fail_reads(
        &self,
        fails: impl Fn(PageId) -> bool + Send + Sync + 'static,
    ) {
        self.0.st.lock().unwrap().fails = Arc::new(fails);
    }

    /// From now on, the disk has no space for a page if `full` says so. Such a
    /// write changes nothing, so the page isn't whole until a later one.
    pub(crate) fn fill(
        &self,
        full: impl Fn(PageId) -> bool + Send + Sync + 'static,
    ) {
        self.0.st.lock().unwrap().full = Arc::new(full);
    }

    /// The pages that were ever written to the file of `space`, ready to be put
    /// into a disk on which nothing has an LSN yet.
    pub(crate) fn new_image(&self, space: SpaceId) -> Vec<(u32, Arc<[u8]>)> {
        let st = self.0.st.lock().unwrap();
        let file = &st.files[Path::new(&data_file(space))];
        let page = |(&no, unit): (&u64, &Unit)| {
            let mut page = unit.bytes.to_vec();
            if file.zip_size == 0 {
                let bytes = (&mut page[..]).try_into().unwrap();
                buf_flush_init_for_writing(bytes, 1, false);
            } else {
                buf_flush_init_for_writing_zip(&mut page, 1, false);
            }
            (no as u32, page.into())
        };
        file.written.iter().map(page).collect()
    }

    /// The page as it is after a power failure.
    pub(crate) fn durable_page(&self, id: PageId) -> Arc<[u8]> {
        let st = self.0.st.lock().unwrap();
        let file = &st.files[Path::new(&data_file(id.space_id))];
        file.durable[&id.page_no.into()].bytes.clone()
    }

    /// The end of the log that is left after a power failure.
    pub(crate) fn synced_log(&self) -> Lsn {
        self.0.st.lock().unwrap().synced_log
    }

    /// The durable bytes of the log from `start` to `end`, without the
    /// headers and trailers of the blocks.
    pub(crate) fn durable_log(&self, start: Lsn, end: Lsn) -> Vec<u8> {
        let st = self.0.st.lock().unwrap();
        let data = LOG_BLOCK_HDR_SIZE as Lsn
            ..(LOG_BLOCK_SIZE - LOG_BLOCK_TRL_SIZE) as Lsn;
        let mut bytes = Vec::new();
        let mut lsn = start;
        while lsn < end {
            let block_lsn = lsn - lsn % LOG_BLOCK_SIZE as Lsn;
            let from = (lsn - block_lsn).max(data.start);
            let to = (end - block_lsn).min(data.end);
            if from < to {
                let block =
                    st.log_block(&self.0.geometry, block_lsn).unwrap_or_else(
                        || panic!("{LOG_LOST}: no block {block_lsn}"),
                    );
                bytes.extend(&block[from as usize..to as usize]);
            }
            lsn = block_lsn + LOG_BLOCK_SIZE as Lsn;
        }
        bytes
    }

    /// The newest checkpoint that is left after a power failure.
    pub(crate) fn durable_checkpoint(&self) -> Option<Checkpoint> {
        let st = self.0.st.lock().unwrap();
        let mut header = vec![0; LOG_FILE_HDR_SIZE];
        let (_, file) = st.files.iter().find(|(path, _)| is_log(path))?;
        for (no, block) in
            header.as_chunks_mut::<LOG_BLOCK_SIZE>().0.iter_mut().enumerate()
        {
            if let Some(unit) = file.durable.get(&(no as u64)) {
                block.copy_from_slice(&unit.bytes);
            }
        }
        recv_find_max_checkpoint(&header).map(|(checkpoint, _)| checkpoint)
    }
}

impl State {
    /// The tablespace whose file is `path`.
    fn space_of(&self, path: &Path) -> Option<SpaceId> {
        (0..8).find(|&space| Path::new(&data_file(space)) == path)
    }

    /// The durable log block that starts at `lsn`.
    fn log_block(&self, g: &LogGroupGeometry, lsn: Lsn) -> Option<&[u8]> {
        let start = LOG_FILE_HDR_SIZE as u64;
        let offset = g.calc_lsn_offset(lsn, LOG_START_LSN, start);
        let (file, offset) = g.file_and_offset(offset);
        let mut logs = self.files.iter().filter(|(path, _)| is_log(path));
        let (_, file) = logs.nth(file as usize)?;
        let block =
            &file.durable.get(&(offset / LOG_BLOCK_SIZE as u64))?.bytes;
        let no = Lsn::from(log_block_get_hdr_no(block));
        // An older block can be there, from before the log wrapped.
        (no == lsn / LOG_BLOCK_SIZE as Lsn + 1
            && log_block_checksum_is_ok_or_old_format(block))
        .then_some(&block[..])
    }

    fn update_synced_log(&mut self, g: &LogGroupGeometry) {
        let size = LOG_BLOCK_SIZE as Lsn;
        let mut start = self.synced_log - self.synced_log % size;
        while let Some(block) = self.log_block(g, start) {
            let len = log_block_get_data_len(block) as Lsn;
            self.synced_log = self.synced_log.max(start + len);
            if len < size {
                break;
            }
            start += size;
        }
    }
}

/// Ends a write, see [`FileState::writing`].
struct WriteEnds<'a> {
    file: &'a Handle,
    units: std::ops::Range<u64>,
}

impl Drop for WriteEnds<'_> {
    fn drop(&mut self) {
        // The file can be gone, and a failed check has poisoned the mutex.
        if let Ok(mut st) = self.file.disk.0.st.lock()
            && let Some(file) = st.files.get_mut(&self.file.path)
        {
            file.writing.retain(|w| *w != self.units);
        }
    }
}

struct Handle {
    disk: ShuttleDisk,
    path: PathBuf,
}

impl Handle {
    /// Runs `f` on the file.
    fn with<R>(&self, f: impl FnOnce(&mut FileState) -> R) -> R {
        f(self.disk.0.st.lock().unwrap().files.get_mut(&self.path).unwrap())
    }

    fn unit_size(&self) -> usize {
        self.with(|file| file.unit_size(&self.path))
    }

    fn units(&self, offset: u64, len: usize) -> std::ops::Range<u64> {
        let size = self.unit_size() as u64;
        assert!(
            offset.is_multiple_of(size) && (len as u64).is_multiple_of(size)
        );
        offset / size..(offset + len as u64) / size
    }

    async fn read(&self, offset: u64, buf: &mut [u8]) -> OsResult<()> {
        pause(2).await;
        let units = self.units(offset, buf.len());
        if let Some(page) = self.home(units.start) {
            let fails = self.disk.0.st.lock().unwrap().fails.clone();
            if fails(page) {
                let e = io::Error::other("a bad sector");
                return Err(OsError::new("read", &self.path, e));
            }
        }
        let unit_size = self.unit_size();
        self.with(|file| {
            for (no, out) in units.zip(buf.chunks_exact_mut(unit_size)) {
                match file.written.get(&no) {
                    Some(unit) => out.copy_from_slice(&unit.bytes),
                    None => out.fill(0),
                }
            }
        });
        pause(1).await;
        Ok(())
    }

    async fn write(&self, offset: u64, buf: &[u8]) -> OsResult<()> {
        pause(1).await;
        let units = self.units(offset, buf.len());
        self.with(|file| {
            let mut others = file.writing.iter();
            assert!(
                !others.any(|w| w.start < units.end && units.start < w.end),
                "{TWO_WRITES}: {} of {:?}",
                units.start,
                self.path
            );
            assert!(offset + buf.len() as u64 <= file.len);
            file.writing.push(units.clone());
        });
        let pages: Vec<_> = if is_log(&self.path) {
            Vec::new()
        } else {
            buf.chunks_exact(self.unit_size()).map(image).collect()
        };
        // If the write is dropped, it has not happened.
        let _ends = WriteEnds { file: self, units: units.clone() };
        for (place, new) in units.clone().zip(&pages) {
            self.check_page(place, new);
        }
        if !pages.is_empty() && self.home(units.start).is_some() {
            (self.disk.0.check_image)(buf);
        }
        let file = self.path.clone();
        if let Some(page) = self.home(units.start) {
            let full = self.disk.0.st.lock().unwrap().full.clone();
            if full(page) {
                pause(2).await;
                let e = io::ErrorKind::StorageFull.into();
                return Err(OsError::new("write", &self.path, e));
            }
        }
        probe!(locked, DiskWrite { file, offset, len: buf.len(), pages });
        pause(2).await;

        let mut st = self.disk.0.st.lock().unwrap();
        st.n_writes += 1;
        let no = st.n_writes;
        let file = st.files.get_mut(&self.path).unwrap();
        let unit_size = file.unit_size(&self.path);
        for (unit, bytes) in units.zip(buf.chunks_exact(unit_size)) {
            file.written.insert(unit, Unit { no, bytes: bytes.into() });
        }
        Ok(())
    }

    /// The page that belongs at `place`, unless that is in the log or in the
    /// doublewrite buffer.
    fn home(&self, place: u64) -> Option<PageId> {
        let page_no = place as u32;
        let st = self.disk.0.st.lock().unwrap();
        let space_id = st.space_of(&self.path)?;
        let copy =
            self.disk.0.dblwr.is_some_and(|a| a.contains(space_id, page_no));
        (!copy).then_some(PageId { space_id, page_no })
    }

    /// Checks the write of `new` to page `place`.
    fn check_page(&self, place: u64, new: &PageImage) {
        let home = self.home(place);
        let st = self.disk.0.st.lock().unwrap();
        let written = st.files[&self.path].written.get(&place);
        let old = written.map(|unit| image(&unit.bytes));
        let Some(home) = home else {
            // What is a copy of a page here is replaced.
            let Some(copy) = old else { return };
            let file = data_file(copy.page.space_id);
            let Some(file) = st.files.get(Path::new(&file)) else {
                return; // The tablespace was dropped.
            };
            let home = file.durable.get(&copy.page.page_no.into());
            let home = home.map(|unit| image(&unit.bytes));
            assert!(
                home.is_some_and(|home| home.lsn >= copy.lsn),
                "{COPY_REPLACED}: {copy:?}, {home:?}"
            );
            return;
        };
        assert_eq!(new.page, home);
        assert!(
            old.is_none_or(|old| old.lsn <= new.lsn),
            "{OLDER_IMAGE}: {old:?}, {new:?}"
        );
        if let Some(area) = self.disk.0.dblwr {
            let mut copies = st.files[Path::new(&data_file(0))]
                .durable
                .iter()
                .filter(|&(&no, _)| area.contains(0, no as u32));
            assert!(
                copies.any(|(_, copy)| image(&copy.bytes) == *new),
                "{NO_COPY}: {new:?}"
            );
        }
    }

    async fn fsync(&self) {
        let begun = self.with(|file| file.written.clone());
        pause(20).await;
        let homes: Vec<_> = begun
            .keys()
            .copied()
            .filter(|&no| self.home(no).is_some())
            .collect();
        let mut st = self.disk.0.st.lock().unwrap();
        let file = st.files.get_mut(&self.path).unwrap();
        let mut pages = Vec::new();
        for (no, unit) in begun {
            if file.durable.get(&no).is_some_and(|d| d.no >= unit.no) {
                continue;
            }
            if homes.contains(&no) {
                pages.push(image(&unit.bytes));
            }
            file.durable.insert(no, unit);
        }
        probe!(locked, FileSynced { file: self.path.clone(), pages });
        if is_log(&self.path) {
            st.update_synced_log(&self.disk.0.geometry);
            probe!(locked, LogSynced { up_to: st.synced_log });
        }
    }
}

struct ShuttleFile(Arc<Handle>);

impl fmt::Debug for ShuttleFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ShuttleFile({:?})", self.0.path)
    }
}

impl IoFile for ShuttleFile {
    fn path(&self) -> &Path {
        &self.0.path
    }

    fn runs_here(&self) -> bool {
        true
    }

    fn read_exact_at(
        &self,
        mut buf: Vec<u8>,
        offset: u64,
    ) -> IoFuture<'static, Vec<u8>> {
        let h = self.0.clone();
        Box::pin(async move {
            h.read(offset, &mut buf).await?;
            Ok(buf)
        })
    }

    fn write_all_at(
        &self,
        buf: Vec<u8>,
        offset: u64,
    ) -> IoFuture<'static, Vec<u8>> {
        let h = self.0.clone();
        Box::pin(async move {
            h.write(offset, &buf).await?;
            Ok(buf)
        })
    }

    unsafe fn read_exact_at_raw(
        &self,
        buf: RawBuf,
        offset: u64,
    ) -> RawIoFuture {
        let h = self.0.clone();
        RawIoFuture::from_polled(Box::pin(async move {
            // SAFETY: the caller guarantees that `buf` is valid for writes
            // and not used by others until this future completes; it is
            // only used here, while the future is polled.
            let buf = unsafe {
                std::slice::from_raw_parts_mut(buf.as_ptr(), buf.len())
            };
            h.read(offset, buf).await
        }))
    }

    unsafe fn write_all_at_raw(
        &self,
        buf: RawBuf,
        offset: u64,
    ) -> RawIoFuture {
        let h = self.0.clone();
        RawIoFuture::from_polled(Box::pin(async move {
            // SAFETY: the caller guarantees that `buf` is valid for reads
            // until this future completes; it is only used here, while the
            // future is polled.
            let buf =
                unsafe { std::slice::from_raw_parts(buf.as_ptr(), buf.len()) };
            h.write(offset, buf).await
        }))
    }

    fn size(&self) -> IoFuture<'static, u64> {
        let len = self.0.with(|file| file.len);
        Box::pin(async move { Ok(len) })
    }

    fn set_len(&self, size: u64) -> IoFuture<'static, ()> {
        self.0.with(|file| file.len = size);
        Box::pin(async { Ok(()) })
    }

    fn fsync(&self) -> IoFuture<'static, ()> {
        let h = self.0.clone();
        Box::pin(async move {
            h.fsync().await;
            Ok(())
        })
    }
}

impl IoBackend for ShuttleDisk {
    fn open(
        &self,
        path: PathBuf,
        _: CreateMode,
    ) -> IoFuture<'static, Arc<dyn IoFile>> {
        self.0.st.lock().unwrap().files.entry(path.clone()).or_default();
        let handle = Handle { disk: self.clone(), path };
        let file: Arc<dyn IoFile> = Arc::new(ShuttleFile(Arc::new(handle)));
        Box::pin(async move { Ok(file) })
    }

    fn delete(&self, path: PathBuf) -> IoFuture<'static, ()> {
        self.0.st.lock().unwrap().files.remove(&path);
        Box::pin(async { Ok(()) })
    }

    /// Names are durable at once.
    fn sync_dir(&self, _: PathBuf) -> IoFuture<'static, ()> {
        Box::pin(async { Ok(()) })
    }
}
