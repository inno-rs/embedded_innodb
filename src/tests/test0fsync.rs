//! An I/O backend for tests of `innodb_flush_method`: the default backend,
//! counting the fsyncs of each file and recording the flags each file was
//! opened with. It can also hold calls back.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use parking_lot::Mutex;

use crate::{
    innodb::innodb0types::{PageNo, UNIV_PAGE_SIZE},
    os::{
        os0file::{CreateMode, OpenFlags, OsError, OsResult},
        os0io::{
            IoBackend, IoFile, IoFuture, RawBuf, RawIoFuture, StdIoBackend,
        },
    },
};

#[derive(Debug, Default)]
struct State {
    fsyncs: HashMap<PathBuf, usize>,
    flags: HashMap<PathBuf, OpenFlags>,
    dirs: Vec<PathBuf>,
    fail: Option<&'static str>,
    panics: Option<&'static str>,
    held: Option<&'static str>,
    /// How many calls wait.
    n_held: usize,
    /// The reads of pages of tables, as their numbers.
    page_reads: Vec<PageNo>,
    /// The next read of each of these fails.
    fail_reads: HashSet<PageNo>,
}

/// Whether `calls`, for example `write .ibd`, means the call of `what` for
/// `path`.
fn means(calls: Option<&str>, what: &str, path: &Path) -> bool {
    calls.is_some_and(|calls| {
        let (call, end) = calls.split_once(' ').unwrap_or((calls, ""));
        call == what && path.to_str().unwrap().ends_with(end)
    })
}

fn planted(path: &Path) -> OsError {
    OsError::new("test", path, std::io::Error::other("planted"))
}

/// The counting backend. Clones share the counts.
#[derive(Debug, Clone, Default)]
pub(crate) struct FsyncCounter(Arc<Mutex<State>>);

impl FsyncCounter {
    /// The backend as an [`IoBackend`].
    pub(crate) fn backend(&self) -> Arc<dyn IoBackend> {
        Arc::new(self.clone())
    }

    /// fsyncs so far of the files whose name satisfies `f`.
    pub(crate) fn fsyncs(&self, f: impl Fn(&str) -> bool) -> usize {
        let st = self.0.lock();
        st.fsyncs
            .iter()
            .filter(|(p, _)| {
                f(p.file_name().and_then(|n| n.to_str()).unwrap_or(""))
            })
            .map(|(_, n)| n)
            .sum()
    }

    /// fsyncs so far of the redo log files.
    pub(crate) fn log_fsyncs(&self) -> usize {
        self.fsyncs(|n| n.starts_with("ib_logfile"))
    }

    /// fsyncs so far of the data files (system tablespace and `.ibd`).
    pub(crate) fn data_fsyncs(&self) -> usize {
        self.fsyncs(|n| !n.starts_with("ib_logfile"))
    }

    /// The directories synced since the last call, without failed calls.
    pub(crate) fn dir_syncs(&self) -> Vec<PathBuf> {
        std::mem::take(&mut self.0.lock().dirs)
    }

    /// From now on, calls of the method `what` fail: `write`, `size`,
    /// `set_len`, `fsync` or `sync_dir`. `sync_dir /n` means only directories with such
    /// a name.
    pub(crate) fn fail(&self, what: Option<&'static str>) {
        self.0.lock().fail = what;
    }

    /// From now on, calls of `write` or `fsync` panic.
    pub(crate) fn panic(&self, what: Option<&'static str>) {
        self.0.lock().panics = what;
    }

    /// From now on, calls of `open`, `read`, `write` or `fsync` wait until this
    /// is called again. `write .ibd` means only files with such a name.
    pub(crate) fn hold(&self, what: Option<&'static str>) {
        self.0.lock().held = what;
    }

    /// How many calls wait now.
    pub(crate) fn n_held(&self) -> usize {
        self.0.lock().n_held
    }

    /// The pages of tables that were read since the last call.
    pub(crate) fn page_reads(&self) -> Vec<PageNo> {
        std::mem::take(&mut self.0.lock().page_reads)
    }

    /// The next read of each of the pages `pages` of tables fails.
    pub(crate) fn fail_reads(&self, pages: impl IntoIterator<Item = PageNo>) {
        self.0.lock().fail_reads.extend(pages);
    }

    /// How many of the reads that [`fail_reads`](Self::fail_reads) asked for
    /// haven't failed yet.
    pub(crate) fn n_fail_reads(&self) -> usize {
        self.0.lock().fail_reads.len()
    }

    /// The flags the file named `name` was last opened with.
    pub(crate) fn flags(&self, name: &str) -> Option<OpenFlags> {
        let st = self.0.lock();
        st.flags
            .iter()
            .find(|(p, _)| p.file_name().is_some_and(|n| n == name))
            .map(|(_, f)| *f)
    }
}

#[derive(Debug)]
struct CountedFile {
    inner: Arc<dyn IoFile>,
    st: Arc<Mutex<State>>,
}

async fn wait_while_held(st: &Mutex<State>, what: &str, path: &Path) {
    if means(st.lock().held, what, path) {
        st.lock().n_held += 1;
        while means(st.lock().held, what, path) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        st.lock().n_held -= 1;
    }
}

impl CountedFile {
    /// `call`, once `what` isn't held back any more.
    fn held<T: Send + 'static>(
        &self,
        what: &'static str,
        call: impl Future<Output = OsResult<T>> + Send + 'static,
    ) -> IoFuture<'static, T> {
        let (st, path) = (self.st.clone(), self.inner.path().to_owned());
        Box::pin(async move {
            wait_while_held(&st, what, &path).await;
            let panics = means(st.lock().panics, what, &path);
            assert!(!panics, "planned");
            call.await
        })
    }

    fn may_fail<T: Send + 'static>(
        &self,
        what: &str,
        call: impl FnOnce() -> IoFuture<'static, T>,
    ) -> IoFuture<'static, T> {
        if means(self.st.lock().fail, what, self.inner.path()) {
            let e = planted(self.inner.path());
            return Box::pin(std::future::ready(Err(e)));
        }
        call()
    }
}

impl IoFile for CountedFile {
    fn path(&self) -> &Path {
        self.inner.path()
    }

    fn runs_here(&self) -> bool {
        self.inner.runs_here()
    }

    fn read_exact_at(
        &self,
        buf: Vec<u8>,
        offset: u64,
    ) -> IoFuture<'static, Vec<u8>> {
        self.held("read", self.inner.read_exact_at(buf, offset))
    }

    fn write_all_at(
        &self,
        buf: Vec<u8>,
        offset: u64,
    ) -> IoFuture<'static, Vec<u8>> {
        self.may_fail("write", || {
            self.held("write", self.inner.write_all_at(buf, offset))
        })
    }

    unsafe fn read_exact_at_raw(
        &self,
        buf: RawBuf,
        offset: u64,
    ) -> RawIoFuture {
        // SAFETY: forwarded; the caller upholds the raw-read contract.
        let read = unsafe { self.inner.read_exact_at_raw(buf, offset) };
        let is_table =
            self.inner.path().extension().is_some_and(|e| e == "ibd");
        if is_table {
            let page_no = (offset / UNIV_PAGE_SIZE as u64) as PageNo;
            let mut st = self.st.lock();
            st.page_reads.push(page_no);
            if st.fail_reads.remove(&page_no) {
                let e = std::io::Error::other("planted");
                let e = OsError::new("read", self.inner.path(), e);
                return RawIoFuture::from_polled(Box::pin(async move {
                    read.await.and(Err(e))
                }));
            }
        }
        RawIoFuture::from_polled(self.held("read", read))
    }

    unsafe fn write_all_at_raw(
        &self,
        buf: RawBuf,
        offset: u64,
    ) -> RawIoFuture {
        // SAFETY: forwarded; the caller upholds the raw-write contract.
        let write = unsafe { self.inner.write_all_at_raw(buf, offset) };
        RawIoFuture::from_polled(self.held("write", write))
    }

    fn size(&self) -> IoFuture<'static, u64> {
        self.may_fail("size", || self.inner.size())
    }

    fn set_len(&self, size: u64) -> IoFuture<'static, ()> {
        self.may_fail("set_len", || self.inner.set_len(size))
    }

    fn fsync(&self) -> IoFuture<'static, ()> {
        *self
            .st
            .lock()
            .fsyncs
            .entry(self.inner.path().to_path_buf())
            .or_default() += 1;
        self.may_fail("fsync", || self.held("fsync", self.inner.fsync()))
    }

    fn try_lock(&self) -> IoFuture<'static, ()> {
        self.inner.try_lock()
    }

    fn unlock(&self) -> IoFuture<'static, ()> {
        self.inner.unlock()
    }
}

impl IoBackend for FsyncCounter {
    fn open(
        &self,
        path: PathBuf,
        mode: CreateMode,
    ) -> IoFuture<'static, Arc<dyn IoFile>> {
        self.open_with(path, mode, OpenFlags::default())
    }

    fn open_with(
        &self,
        path: PathBuf,
        mode: CreateMode,
        flags: OpenFlags,
    ) -> IoFuture<'static, Arc<dyn IoFile>> {
        let st = self.0.clone();
        Box::pin(async move {
            wait_while_held(&st, "open", &path).await;
            let inner =
                StdIoBackend.open_with(path.clone(), mode, flags).await?;
            st.lock().flags.insert(path, flags);
            Ok(Arc::new(CountedFile { inner, st }) as Arc<dyn IoFile>)
        })
    }

    fn delete(&self, path: PathBuf) -> IoFuture<'static, ()> {
        StdIoBackend.delete(path)
    }

    fn sync_dir(&self, path: PathBuf) -> IoFuture<'static, ()> {
        let st = self.0.clone();
        Box::pin(async move {
            if means(st.lock().fail, "sync_dir", &path) {
                return Err(planted(&path));
            }
            StdIoBackend.sync_dir(path.clone()).await?;
            st.lock().dirs.push(path);
            Ok(())
        })
    }
}
