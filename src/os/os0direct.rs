//! Direct I/O on Linux, for files opened with
//! [`OpenFlags::nocache`](super::os0file::OpenFlags::nocache).
//!
//! With `O_DIRECT` the kernel moves the data between the disk and our memory
//! without its page cache. It wants the offset, the length and the memory of an
//! operation aligned. [`OsFile::way`] says how one can go, for every backend:
//!
//! * If only the memory isn't aligned, through an [`AlignedBuf`], which costs a
//!   copy.
//! * If the offset or the length isn't aligned, the file goes back to the page
//!   cache for good. That happens with compressed pages that are smaller than
//!   a block of the disk.
//!
//! # Not both ways at the same time
//!
//! The cache holds at least 4 KiB. When the kernel writes that back for one
//! small page, it can overwrite a neighbour that was written directly
//! meanwhile. A second descriptor without `O_DIRECT` for the small pages would
//! mix both ways like that all the time. Reading a block, changing the page in
//! it and writing it back has the same problem without a lock for each block.
//!
//! The change to the cache is safe although other operations may be under way:
//!
//! * All pages of a file have one size (16 KiB in `ibdata` files), and the
//!   engine reads and writes whole pages. So the first of them makes the change,
//!   and there was no direct write before it.
//! * Page 0 is read with another length before that, and written when the file
//!   is created. Both use a handle of their own, and the change is that of one
//!   handle.
//! * Growing a file neither reads nor writes through its handle.
//! * A damaged file can end in the middle of a page. The engine doesn't count
//!   that page, and if it reads there nevertheless, that is a short read
//!   ([`OsFile::ends_after`]), not a reason to change.
//! * After `EINVAL` ([`OsFile::leave_direct`]), direct writes of other pages may
//!   still be under way. The cache can hold several pages as one unit (a large
//!   folio). If a cached write has changed that when a direct write of a
//!   neighbour ends, the kernel can't drop it, and the cache could keep the old
//!   neighbour. The calls here are safe on ext4, where a cached write waits for
//!   the lock of the inode, which a synchronous direct write holds until its
//!   end. An asynchronous one can give it back earlier, so the backend with
//!   `io_uring` never changes a file after `EINVAL`. It tries the file out when
//!   it opens it ([`OsFile::try_direct`]), where no other operation runs.
//!
//! The start of the engine and recovery use the data files through the page
//! cache, before the engine opens them for direct I/O. The kernel writes back
//! what the cache has of a range before a direct operation there. It drops that
//! before a direct write and once more after it, so what it has read ahead
//! meanwhile doesn't stay.
//!
//! `O_DIRECT` replaces no fsync: the size of the file and the cache of the disk
//! need one as before.

use std::{
    alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error},
    fmt,
    fs::File,
    io,
    ops::{Deref, DerefMut},
    os::{fd::AsRawFd, unix::fs::FileExt},
    path::Path,
    ptr::NonNull,
    sync::{
        Once,
        atomic::{AtomicBool, Ordering},
    },
};

use super::os0file::OsFile;

/// What direct I/O on a file needs. Both alignments are powers of two.
#[derive(Debug)]
pub(super) struct Direct {
    /// That of the memory.
    mem: usize,
    /// That of offsets and lengths, at least as large.
    block: usize,
    /// Whether the descriptor still has `O_DIRECT`.
    on: AtomicBool,
}

impl Direct {
    pub(super) fn new(mem: usize, block: usize) -> Self {
        Self { mem, block: block.max(mem), on: AtomicBool::new(true) }
    }

    /// Switches direct I/O on for `file`. If the file system refuses, the file
    /// is used with the cache, and the log says so once.
    ///
    /// ref: os/os0file.c `os_file_set_nocache`.
    pub(super) fn start(file: &File, path: &Path) -> Option<Self> {
        if let Err(e) = set_flags(file, |old| old | libc::O_DIRECT) {
            refused(path, &e);
            return None;
        }
        // SAFETY: plain integers, for which zeros are valid.
        let mut s: libc::statx = unsafe { std::mem::zeroed() };
        // SAFETY: an open descriptor, an empty C string, and `s` to write to,
        // all of which outlive the call.
        let r = unsafe {
            libc::statx(
                file.as_raw_fd(),
                c"".as_ptr(),
                libc::AT_EMPTY_PATH,
                libc::STATX_DIOALIGN,
                &mut s,
            )
        };
        if r != 0 || s.stx_mask & libc::STATX_DIOALIGN == 0 {
            // Linux before 6.1, or a file system that doesn't say it.
            return Some(Self::new(4096, 4096));
        }
        let (mem, block) = (s.stx_dio_mem_align, s.stx_dio_offset_align);
        if !mem.is_power_of_two() || !block.is_power_of_two() {
            // Zeros: this file can't do it.
            end(file);
            refused(path, &"not possible for this file");
            return None;
        }
        Some(Self::new(mem as usize, block as usize))
    }
}

/// How a read or write can go, see [`OsFile::way`].
#[derive(Debug)]
pub(crate) enum Way {
    /// With the memory that it has.
    AsIs,
    /// Only with this buffer, which has the length of the operation. The
    /// caller copies before a write, or after a read.
    Bounce(AlignedBuf),
}

impl OsFile {
    /// How to read or write `len` bytes at `offset` with the memory at `ptr`.
    /// Ask before each part of an operation. If the offset or the length isn't
    /// aligned, this sends the file through the page cache from now on.
    pub(crate) fn way(&self, ptr: *const u8, len: usize, offset: u64) -> Way {
        let Some(d) = self.direct_now() else { return Way::AsIs };
        if !offset.is_multiple_of(d.block as u64)
            || !len.is_multiple_of(d.block)
        {
            self.end_direct(d);
            return Way::AsIs;
        }
        match len == 0 || ptr.addr().is_multiple_of(d.mem) {
            true => Way::AsIs,
            false => Way::Bounce(AlignedBuf::new(len, d.mem)),
        }
    }

    /// Whether a read of `n` bytes, fewer than asked for, has met the end of
    /// the file: a direct one stops nowhere else in the middle of a block.
    /// Going on there can give `EINVAL` instead of the end, depending on the
    /// kernel.
    pub(crate) fn ends_after(&self, n: usize) -> bool {
        self.direct_now().is_some_and(|d| !n.is_multiple_of(d.block))
    }

    /// For an operation that failed with `EINVAL`: whether to repeat it, once.
    /// The file was opened for direct I/O then, and some file systems report a
    /// wrong alignment, or none. From now on it goes through the page cache,
    /// which takes any. Several operations can fail together, and all of them
    /// have to be repeated.
    pub(crate) fn leave_direct(&self) -> bool {
        let Some(d) = &self.direct else { return false };
        if self.end_direct(d) {
            refused(&self.path, &"EINVAL for a read or write");
        }
        true
    }

    /// Reads the first block, with memory that is aligned no better than
    /// necessary. If the file system doesn't take what it has reported, the file
    /// goes through the page cache from now on. So does an empty one, because
    /// the kernel can answer without a look at the alignment. The engine has
    /// such a file only while it creates a tablespace.
    pub(super) fn try_direct(&self) {
        if let Some(d) = self.direct_now() {
            let mut buf = AlignedBuf::new(d.mem + d.block, 2 * d.mem);
            // Another error comes again when somebody needs the data.
            if let Err(e) = self.read_direct(&mut buf[d.mem..], 0)
                && e.kind() == io::ErrorKind::UnexpectedEof
            {
                self.end_direct(d);
            }
        }
    }

    /// The needs of direct I/O, as long as the file is used like that.
    fn direct_now(&self) -> Option<&Direct> {
        self.direct.as_ref().filter(|d| d.on.load(Ordering::Acquire))
    }

    /// Whether the file was direct until now.
    fn end_direct(&self, d: &Direct) -> bool {
        // The descriptor first: who finds it off doesn't align any more.
        end(&self.file);
        d.on.swap(false, Ordering::AcqRel)
    }

    /// [`read_exact_at`](Self::read_exact_at) for a file opened for direct I/O.
    pub(super) fn read_direct(
        &self,
        buf: &mut [u8],
        offset: u64,
    ) -> io::Result<()> {
        if let Way::Bounce(mut b) = self.way(buf.as_ptr(), buf.len(), offset) {
            self.read_direct(&mut b, offset)?;
            buf.copy_from_slice(&b);
            return Ok(());
        }
        let len = buf.len();
        self.go_on(len, io::ErrorKind::UnexpectedEof, |done| {
            let n =
                self.file.read_at(&mut buf[done..], offset + done as u64)?;
            match done + n < len && self.ends_after(n) {
                true => Ok(0),
                false => Ok(n),
            }
        })
    }

    /// [`write_all_at`](Self::write_all_at) for a file opened for direct I/O.
    pub(super) fn write_direct(
        &self,
        buf: &[u8],
        offset: u64,
    ) -> io::Result<()> {
        if let Way::Bounce(mut b) = self.way(buf.as_ptr(), buf.len(), offset) {
            b.copy_from_slice(buf);
            return self.write_direct(&b, offset);
        }
        self.go_on(buf.len(), io::ErrorKind::WriteZero, |done| {
            let (rest, offset) = (&buf[done..], offset + done as u64);
            if done > 0 {
                // It can have stopped in the middle of a block.
                self.way(rest.as_ptr(), rest.len(), offset);
            }
            self.file.write_at(rest, offset)
        })
    }

    /// Calls `f` with the number of bytes done so far, until these are `len`.
    /// If it does nothing, the error is `nothing`.
    fn go_on(
        &self,
        len: usize,
        nothing: io::ErrorKind,
        mut f: impl FnMut(usize) -> io::Result<usize>,
    ) -> io::Result<()> {
        let mut done = 0;
        let mut repeated = false;
        while done < len {
            match f(done) {
                Ok(0) => return Err(nothing.into()),
                Ok(n) => done += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e)
                    if e.raw_os_error() == Some(libc::EINVAL)
                        && !repeated
                        && self.leave_direct() =>
                {
                    repeated = true;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// Changes the flags of an open file.
fn set_flags(file: &File, change: fn(i32) -> i32) -> io::Result<()> {
    let fd = file.as_raw_fd();
    // SAFETY: only integers, and a descriptor that `file` keeps open.
    let r = unsafe {
        match libc::fcntl(fd, libc::F_GETFL) {
            -1 => -1,
            old => libc::fcntl(fd, libc::F_SETFL, change(old)),
        }
    };
    if r == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// From now on `file` goes through the page cache.
fn end(file: &File) {
    // It can only fail for a descriptor that isn't open.
    let _ = set_flags(file, |old| old & !libc::O_DIRECT);
}

/// Says once that direct I/O doesn't work.
fn refused(path: &Path, why: &dyn fmt::Display) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        tracing::warn!(
            "no O_DIRECT for '{}' ({why}): it goes through the page cache. \
             This is not said again for other files",
            path.display()
        );
    });
}

/// Memory for direct I/O.
#[derive(Debug)]
pub(crate) struct AlignedBuf {
    ptr: NonNull<u8>,
    layout: Layout,
}

// SAFETY: it owns its memory, like a `Box<[u8]>`.
unsafe impl Send for AlignedBuf {}
// SAFETY: as above; `&AlignedBuf` only reads.
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    /// `len` zeros, more than none, aligned to `align`, a power of two.
    fn new(len: usize, align: usize) -> Self {
        assert!(len > 0);
        let layout = Layout::from_size_align(len, align).expect("a layout");
        // SAFETY: the size isn't zero.
        let ptr = unsafe { alloc_zeroed(layout) };
        let Some(ptr) = NonNull::new(ptr) else { handle_alloc_error(layout) };
        Self { ptr, layout }
    }
}

impl Deref for AlignedBuf {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        let (ptr, len) = (self.ptr.as_ptr(), self.layout.size());
        // SAFETY: `new` allocated and initialised that much.
        unsafe { std::slice::from_raw_parts(ptr, len) }
    }
}

impl DerefMut for AlignedBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        let (ptr, len) = (self.ptr.as_ptr(), self.layout.size());
        // SAFETY: as above, and it is borrowed exclusively.
        unsafe { std::slice::from_raw_parts_mut(ptr, len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { dealloc(self.ptr.as_ptr(), self.layout) }
    }
}

#[cfg(test)]
#[path = "os0direct_tests.rs"]
mod tests;
