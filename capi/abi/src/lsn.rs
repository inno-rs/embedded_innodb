//! Reads as of a past LSN and the history kept for them. Extensions, not
//! in 1.0.6.

use innodb::api::HistoryRetention;

use crate::{
    state::{block_on, current, engine, err_guard, out},
    trx::{into_handle, take},
    types::*,
};

/// `ib_trx_begin_at_lsn`: a started read-only transaction that sees the
/// database as of `lsn`. `*ib_trx` is NULL on failure.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_trx_begin_at_lsn(
    lsn: u64,
    ib_trx: *mut ib_trx_t,
) -> ib_err_t {
    err_guard("ib_trx_begin_at_lsn", || {
        // SAFETY: out-pointer argument.
        let ib_trx = unsafe { out(ib_trx, "ib_trx") }?;
        *ib_trx = std::ptr::null_mut();
        let (rt, engine) = current()?;
        let t = block_on(&rt, engine.trx_begin_at_lsn(lsn))??;
        *ib_trx = into_handle(t, rt);
        Ok(())
    })
}

/// `ib_trx_commit_with_lsn`: `ib_trx_commit` that gives the commit LSN, 0
/// if the transaction wrote nothing. The handle is freed whatever the
/// result.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_trx_commit_with_lsn(
    ib_trx: ib_trx_t,
    lsn: *mut u64,
) -> ib_err_t {
    err_guard("ib_trx_commit_with_lsn", || {
        // SAFETY: the caller gives up the handle.
        let t = unsafe { take(ib_trx) }?;
        // SAFETY: out-pointer argument.
        let lsn = unsafe { out(lsn, "lsn") };
        let committed = block_on(&t.rt, t.trx.commit_with_lsn())??;
        *lsn? = committed.unwrap_or(0);
        Ok(())
    })
}

/// `ib_lsn_readable`: the oldest LSN that can be read at and the current
/// one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_lsn_readable(
    oldest: *mut u64,
    current: *mut u64,
) -> ib_err_t {
    err_guard("ib_lsn_readable", || {
        // SAFETY: out-pointer arguments.
        let oldest = unsafe { out(oldest, "oldest") }?;
        // SAFETY: as above.
        let current = unsafe { out(current, "current") }?;
        (*oldest, *current) = engine().readable_lsns()?.into_inner();
        Ok(())
    })
}

/// `ib_history_set_retention`: keeps the history of the last `log_bytes`
/// bytes of log; 0 keeps none, `IB_HISTORY_KEEP_ALL` all until
/// `ib_history_trim`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_history_set_retention(log_bytes: u64) -> ib_err_t {
    err_guard("ib_history_set_retention", || {
        engine().set_history_retention(match log_bytes {
            0 => HistoryRetention::None,
            u64::MAX => HistoryRetention::UntilTrimmed,
            n => HistoryRetention::LogBytes(n),
        })
    })
}

/// `ib_history_trim`: removes the history that only reads as of an LSN
/// before `lsn` need.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_history_trim(lsn: u64) -> ib_err_t {
    err_guard("ib_history_trim", || {
        let (rt, engine) = current()?;
        block_on(&rt, engine.trim_history(lsn))??;
        Ok(())
    })
}
