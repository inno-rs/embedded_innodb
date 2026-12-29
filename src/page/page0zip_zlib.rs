//! The zlib calls of `page/page0zip.c`: a minimal safe wrapper around
//! `deflateInit2` / `deflate` / `deflateEnd`, `inflateInit2` / `inflate` /
//! `inflateEnd` and `compressBound` of the zlib that `libz-sys` links.
//! This module holds the only `unsafe` code of the compressed page codec.
//!
//! The streams are created with exactly the parameters of 1.0.6:
//! `deflateInit2(Z_DEFAULT_COMPRESSION, Z_DEFLATED, UNIV_PAGE_SIZE_SHIFT,
//! MAX_MEM_LEVEL, Z_DEFAULT_STRATEGY)` and
//! `inflateInit2(UNIV_PAGE_SIZE_SHIFT)`. The caller drives them with the
//! same input and output windows and flush modes as 1.0.6, so a build
//! linked against the same zlib as the C library produces the same
//! compressed bytes.
//!
//! Each call takes the input and output windows as slices instead of the
//! persistent `next_in`/`next_out` pointers of `z_stream`; zlib keeps no
//! reference to either between calls (its window and pending output are
//! internal), so this is equivalent.

use std::{
    ffi::{CStr, c_int, c_uint},
    ptr,
};

use libz_sys as z;

pub(crate) use z::{
    Z_BLOCK, Z_BUF_ERROR, Z_FINISH, Z_FULL_FLUSH, Z_NO_FLUSH, Z_OK,
    Z_STREAM_END, Z_SYNC_FLUSH,
};

use crate::innodb::innodb0types::UNIV_PAGE_SIZE_SHIFT;

/// zlib's `MAX_MEM_LEVEL` (zconf.h, without `MAXSEG_64K`).
const MAX_MEM_LEVEL: c_int = 9;

unsafe extern "C" fn zalloc(
    _: z::voidpf,
    items: c_uint,
    size: c_uint,
) -> z::voidpf {
    // SAFETY: plain calloc; zlib frees with `zfree`.
    unsafe { libc::calloc(items as libc::size_t, size as libc::size_t) }
}

unsafe extern "C" fn zfree(_: z::voidpf, p: z::voidpf) {
    // SAFETY: `p` was returned by `zalloc` (or is NULL).
    unsafe { libc::free(p) }
}

fn new_stream() -> Box<z::z_stream> {
    Box::new(z::z_stream {
        next_in: ptr::null_mut(),
        avail_in: 0,
        total_in: 0,
        next_out: ptr::null_mut(),
        avail_out: 0,
        total_out: 0,
        msg: ptr::null_mut(),
        state: ptr::null_mut(),
        zalloc,
        zfree,
        opaque: ptr::null_mut(),
        data_type: 0,
        adler: 0,
        reserved: 0,
    })
}

/// `zlibVersion()` of the linked library.
pub fn zlib_version() -> &'static str {
    // SAFETY: zlibVersion returns a static NUL-terminated string.
    unsafe { CStr::from_ptr(z::zlibVersion()) }.to_str().unwrap_or("?")
}

/// `compressBound()` of the linked library.
pub fn compress_bound(source_len: usize) -> usize {
    // SAFETY: pure function.
    unsafe { z::compressBound(source_len as _) as usize }
}

/// The result of one `deflate()` or `inflate()` call.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Step {
    /// The zlib status (`Z_OK`, `Z_STREAM_END`, `Z_BUF_ERROR`, ...).
    pub status: c_int,
    /// Input bytes consumed.
    pub consumed: usize,
    /// Output bytes produced.
    pub produced: usize,
}

/// A deflate stream (`deflateInit2` .. `deflateEnd`).
pub(crate) struct Deflate {
    strm: Box<z::z_stream>,
}

impl Deflate {
    /// `deflateInit2` with the parameters of `page_zip_compress`.
    pub fn new() -> Self {
        Self::with_params(UNIV_PAGE_SIZE_SHIFT as c_int, MAX_MEM_LEVEL)
    }

    /// `deflateInit2(Z_DEFAULT_COMPRESSION, Z_DEFLATED, window_bits,
    /// mem_level, Z_DEFAULT_STRATEGY)` (`btr_store_big_rec_extern_fields`
    /// uses a 15-bit window and `memLevel` 7).
    pub fn with_params(window_bits: c_int, mem_level: c_int) -> Self {
        let mut strm = new_stream();
        // SAFETY: `strm` is a valid, boxed (non-moving) z_stream with
        // allocator functions; the version string is the library's own.
        let err = unsafe {
            z::deflateInit2_(
                &mut *strm,
                z::Z_DEFAULT_COMPRESSION,
                z::Z_DEFLATED,
                window_bits,
                mem_level,
                z::Z_DEFAULT_STRATEGY,
                z::zlibVersion(),
                std::mem::size_of::<z::z_stream>() as c_int,
            )
        };
        assert_eq!(err, Z_OK, "deflateInit2");
        Deflate { strm }
    }

    /// `deflate(flush)` with `input` and `output` as the windows.
    pub fn deflate(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        flush: c_int,
    ) -> Step {
        let s = &mut *self.strm;
        s.next_in = input.as_ptr() as *mut u8;
        s.avail_in = input.len() as c_uint;
        s.next_out = output.as_mut_ptr();
        s.avail_out = output.len() as c_uint;
        // SAFETY: the windows are valid for the given lengths for the
        // duration of the call; deflate does not keep them.
        let status = unsafe { z::deflate(s, flush) };
        let step = Step {
            status,
            consumed: input.len() - s.avail_in as usize,
            produced: output.len() - s.avail_out as usize,
        };
        s.next_in = ptr::null_mut();
        s.avail_in = 0;
        s.next_out = ptr::null_mut();
        s.avail_out = 0;
        step
    }

    /// `total_out`.
    pub fn total_out(&self) -> usize {
        self.strm.total_out as usize
    }

    /// `total_in`.
    pub fn total_in(&self) -> usize {
        self.strm.total_in as usize
    }
}

// SAFETY: the stream's state is owned by this value alone (zlib has no
// thread affinity) and `next_in`/`next_out` are cleared after every call,
// so it may move to another thread (a compressed BLOB is written across
// awaits).
unsafe impl Send for Deflate {}
// SAFETY: with a shared reference, one can only read the plain numbers in
// `strm`.
unsafe impl Sync for Deflate {}

impl Drop for Deflate {
    fn drop(&mut self) {
        // SAFETY: initialized by deflateInit2; deflateEnd frees the state
        // (its status only tells whether the stream was finished).
        unsafe {
            z::deflateEnd(&mut *self.strm);
        }
    }
}

/// An inflate stream (`inflateInit2` .. `inflateEnd`).
pub(crate) struct Inflate {
    strm: Box<z::z_stream>,
}

impl Inflate {
    /// `inflateInit2(UNIV_PAGE_SIZE_SHIFT)` as in `page_zip_decompress`.
    pub fn new() -> Self {
        Self::with_window_bits(UNIV_PAGE_SIZE_SHIFT as c_int)
    }

    /// `inflateInit2(window_bits)`; `inflateInit` is a 15-bit window
    /// (`btr_copy_externally_stored_field_prefix_low`).
    pub fn with_window_bits(window_bits: c_int) -> Self {
        let mut strm = new_stream();
        // SAFETY: as in `Deflate::new`.
        let err = unsafe {
            z::inflateInit2_(
                &mut *strm,
                window_bits,
                z::zlibVersion(),
                std::mem::size_of::<z::z_stream>() as c_int,
            )
        };
        assert_eq!(err, Z_OK, "inflateInit2");
        Inflate { strm }
    }

    /// `inflate(flush)` with `input` and `output` as the windows.
    pub fn inflate(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        flush: c_int,
    ) -> Step {
        let s = &mut *self.strm;
        s.next_in = input.as_ptr() as *mut u8;
        s.avail_in = input.len() as c_uint;
        s.next_out = output.as_mut_ptr();
        s.avail_out = output.len() as c_uint;
        // SAFETY: as in `Deflate::deflate`. inflate reads back
        // references from its own window or from output written in this
        // same call, never before `output`.
        let status = unsafe { z::inflate(s, flush) };
        let step = Step {
            status,
            consumed: input.len() - s.avail_in as usize,
            produced: output.len() - s.avail_out as usize,
        };
        s.next_in = ptr::null_mut();
        s.avail_in = 0;
        s.next_out = ptr::null_mut();
        s.avail_out = 0;
        step
    }

    /// `total_in`.
    pub fn total_in(&self) -> usize {
        self.strm.total_in as usize
    }

    /// `msg`: zlib's description of the last error, if any.
    pub fn msg(&self) -> Option<String> {
        let m = self.strm.msg;
        // SAFETY: zlib sets `msg` to NULL or a static NUL-terminated
        // string.
        (!m.is_null())
            .then(|| unsafe { CStr::from_ptr(m) }.to_string_lossy().into())
    }
}

// SAFETY: as for `Deflate`.
unsafe impl Send for Inflate {}

impl Drop for Inflate {
    fn drop(&mut self) {
        // SAFETY: initialized by inflateInit2.
        unsafe {
            z::inflateEnd(&mut *self.strm);
        }
    }
}
