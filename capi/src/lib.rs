//! `libinnodb`: the C library of the Rust port of Embedded InnoDB.
//!
//! This crate only packages [`innodb_capi_abi`] (the implementation of the
//! `ib_*` C ABI and its C shim) as `libinnodb.a` and `libinnodb.so` /
//! `libinnodb.dylib`, named like the original library so that C programs
//! keep linking with `-linnodb`. The header is `capi/include/innodb.h`.

pub use innodb_capi_abi::*;
