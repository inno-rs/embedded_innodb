//! Startup, shutdown and configuration: `ib_init`, `ib_startup`,
//! `ib_shutdown`, `ib_cfg_*`.

use std::{
    ffi::{CString, c_char, c_ulong, c_void},
    sync::{
        OnceLock,
        atomic::{AtomicPtr, Ordering},
    },
};

use innodb::{
    api::{CfgType, CfgValue, Config, DbErr, Error, Result, ShutdownMode},
    os::with_own_thread,
};
use parking_lot::Mutex;

use crate::{
    state::{
        GLOBAL, LOGGER, Logger, block_on, c_enum, cstr, err_guard,
        install_tracing_bridge, invalid, log, out, runtime, shutdown_runtime,
    },
    types::*,
};

/// `DB_ERROR` for configuration calls made before `ib_init`.
fn not_initialized() -> Error {
    Error::with_context(DbErr::Error, "ib_init() has not been called")
}

/// `ib_init`: resets the configuration to the 1.0.6 defaults, resets the
/// logger to stderr and creates the runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_init() -> ib_err_t {
    err_guard("ib_init", || {
        *LOGGER.lock() = Logger::Stderr;
        install_tracing_bridge();
        // The redo self-check of debug builds replays every
        // mini-transaction's log on a copy of its pages; long-running test
        // programs turn it off with INNODB_REDO_VERIFY=0.
        if let Ok(v) = std::env::var("INNODB_REDO_VERIFY") {
            innodb::mtr::mtr0mtr::set_redo_verify(v != "0");
        }
        runtime()?;
        let mut g = GLOBAL.lock();
        g.config = Some(Config::new());
        g.clear_cfg_cache();
        Ok(())
    })
}

/// `ib_cfg_init` (internal in 1.0.6): resets the configuration to the
/// defaults.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cfg_init() -> ib_err_t {
    err_guard("ib_cfg_init", || {
        let mut g = GLOBAL.lock();
        g.config = Some(Config::new());
        g.clear_cfg_cache();
        Ok(())
    })
}

/// `ib_cfg_shutdown` (internal in 1.0.6): drops the configuration.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cfg_shutdown() -> ib_err_t {
    err_guard("ib_cfg_shutdown", || {
        let mut g = GLOBAL.lock();
        g.config = None;
        g.clear_cfg_cache();
        Ok(())
    })
}

/// Held during `ib_startup` and `ib_shutdown`: another one then fails.
static START_STOP: Mutex<()> = Mutex::new(());

/// `ib_startup`. `format` may be NULL (Antelope). An unknown format is
/// `DB_UNSUPPORTED`, as in 1.0.6.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_startup(format: *const c_char) -> ib_err_t {
    err_guard("ib_startup", || {
        let format = if format.is_null() {
            None
        } else {
            // SAFETY: a non-NULL format is a C string.
            match unsafe { cstr(format, "format") } {
                Ok(f) => Some(f),
                Err(_) => {
                    return Err(Error::with_context(
                        DbErr::Unsupported,
                        "format name is not UTF-8",
                    ));
                }
            }
        };
        let starting = START_STOP.try_lock();
        let config = {
            let g = GLOBAL.lock();
            if starting.is_none() || g.engine.is_some() {
                return Err(Error::with_context(
                    DbErr::Error,
                    "ib_startup() called twice",
                ));
            }
            g.config.clone().ok_or_else(not_initialized)?
        };
        let rt = runtime()?;
        let started =
            block_on(&rt, innodb::api::Engine::startup(config, format))?;
        if let Err(e) = &started
            && e.code() == DbErr::Unsupported
            && let Some(f) = format
            && innodb::api::file_format_id(f).is_none()
        {
            log(&format!("InnoDB: format '{f}' unknown."));
        }
        let engine = started?;
        GLOBAL.lock().engine = Some(engine);
        Ok(())
    })
}

/// `ib_shutdown`: shuts the engine down (if one started), then drops the
/// configuration and stops the runtime. Without a started engine this is
/// `DB_SUCCESS`, as in 1.0.6. It is `DB_ERROR` while an `ib_startup` or
/// another `ib_shutdown` runs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_shutdown(flag: ib_shutdown_t) -> ib_err_t {
    err_guard("ib_shutdown", || {
        let mode: ShutdownMode = c_enum(flag)?;
        let Some(_running) = START_STOP.try_lock() else {
            return Err(Error::with_context(
                DbErr::Error,
                "ib_startup() or ib_shutdown() is running",
            ));
        };
        let engine = GLOBAL.lock().stop();
        let result = match engine {
            Some(e) => runtime()
                .and_then(|rt| block_on(&rt, e.shutdown(mode)))
                .and_then(|r| r),
            None => Ok(()),
        };
        {
            let mut g = GLOBAL.lock();
            g.config = None;
            g.clear_cfg_cache();
        }
        shutdown_runtime();
        result
    })
}

/// `ib_cfg_var_get_type`. `DB_NOT_FOUND` for an unknown name.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cfg_var_get_type(
    name: *const c_char,
    type_: *mut ib_cfg_type_t,
) -> ib_err_t {
    err_guard("ib_cfg_var_get_type", || {
        // SAFETY: C string argument.
        let name = unsafe { cstr(name, "name") }?;
        // SAFETY: out-pointer argument.
        let type_ = unsafe { out(type_, "type") }?;
        *type_ = Config::var_get_type(name)?.as_u32();
        Ok(())
    })
}

/// `set` on the started engine's configuration, or on the one set up by
/// `ib_init`.
fn cfg_set(name: &str, value: CfgValue) -> Result<()> {
    let engine = {
        let mut g = GLOBAL.lock();
        match &g.engine {
            Some(e) => e.clone(),
            None => {
                return match g.config.as_mut() {
                    Some(c) => c.set(name, value),
                    None => Err(not_initialized()),
                };
            }
        }
    };
    engine.cfg_set(name, value)
}

fn cfg_get(name: &str) -> Result<CfgValue> {
    let g = GLOBAL.lock();
    match (&g.engine, &g.config) {
        (Some(e), _) => e.cfg_get(name),
        (None, Some(c)) => c.get(name),
        (None, None) => Err(not_initialized()),
    }
}

// Callback variables. The Rust configuration stores Rust `fn()` pointers;
// the C callback is kept here and called through a trampoline. 1.0.6 has
// one callback variable.
static PRE_ROLLBACK_HOOK: AtomicPtr<c_void> =
    AtomicPtr::new(std::ptr::null_mut());

pub(crate) fn pre_rollback_hook_trampoline() {
    let p = PRE_ROLLBACK_HOOK.load(Ordering::Acquire);
    if !p.is_null() {
        // SAFETY: only ever set from an `ib_cb_t`.
        let f: unsafe extern "C" fn() = unsafe { std::mem::transmute(p) };
        // SAFETY: calling the C callback the user installed.
        with_own_thread(false, || unsafe { f() });
    }
}

/// Storage of a callback variable's C pointer, and its trampoline.
type CallbackSlot = (&'static AtomicPtr<c_void>, fn());

fn callback_slot(name: &str) -> Option<CallbackSlot> {
    name.eq_ignore_ascii_case("pre_rollback_hook")
        .then_some((&PRE_ROLLBACK_HOOK, pre_rollback_hook_trampoline as fn()))
}

/// Non-variadic half of `ib_cfg_set`, called by the C shim with the value
/// it read as the variable's type. Not part of the public API.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn innodb_capi_cfg_set(
    name: *const c_char,
    type_: ib_cfg_type_t,
    num: c_ulong,
    text: *const c_char,
    cb: ib_cb_t,
) -> ib_err_t {
    err_guard("ib_cfg_set", || {
        // SAFETY: C string argument.
        let name = unsafe { cstr(name, "name") }?;
        // `c_ulong` is 64 bits on the supported (LP64) targets.
        #[allow(clippy::unnecessary_cast)]
        let value = match c_enum::<CfgType>(type_)? {
            CfgType::Ibool => CfgValue::Bool(num != 0),
            CfgType::Ulint => CfgValue::Ulint(num as u64),
            CfgType::Ulong => CfgValue::Ulong(num as u64),
            // SAFETY: C string argument.
            CfgType::Text => {
                CfgValue::Text(unsafe { cstr(text, "value") }?.to_owned())
            }
            CfgType::Cb => {
                let slot = callback_slot(name)
                    .ok_or_else(|| invalid("unknown callback variable"))?;
                CfgValue::Callback(cb.map(|_| slot.1))
            }
        };
        let ty = c_enum::<CfgType>(type_)?;
        let r = cfg_set(name, value);
        let key = Config::var_get_name(name)?;
        {
            let mut g = GLOBAL.lock();
            if key == "flush_method" {
                // 1.0.6 clears the value on an invalid method (the method
                // in effect does not change) and stores a valid one.
                g.null_text.retain(|k| *k != key);
                if matches!(&r, Err(e) if e.code() == DbErr::InvalidInput) {
                    g.null_text.push(key);
                }
            }
            if r.is_ok() && ty == CfgType::Ibool {
                g.raw_bool.retain(|(k, _)| *k != key);
                if num > 1 {
                    g.raw_bool.push((key, num as ib_bool_t));
                }
            }
        }
        r?;
        if let (Some((slot, _)), CfgType::Cb) =
            (callback_slot(name), c_enum::<CfgType>(type_)?)
        {
            let p = cb.map_or(std::ptr::null_mut(), |f| f as *mut c_void);
            slot.store(p, Ordering::Release);
        }
        Ok(())
    })
}

/// `ib_cfg_get`: writes the value as the variable's C type to `*value`
/// (`ib_bool_t`, `ib_ulint_t`, `unsigned long`, `const char*` or
/// `ib_cb_t`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cfg_get(
    name: *const c_char,
    value: *mut c_void,
) -> ib_err_t {
    err_guard("ib_cfg_get", || {
        // SAFETY: C string argument.
        let name = unsafe { cstr(name, "name") }?;
        let v = cfg_get(name)?;
        if value.is_null() {
            return Err(invalid("value is NULL"));
        }
        // SAFETY (all writes below): `value` points to storage of the
        // variable's C type, as the 1.0.6 contract requires.
        match v {
            CfgValue::Bool(b) => {
                // A value other than 0 and 1 reads back as given, as in
                // 1.0.6 (but adaptive_hash_index is computed).
                let key = Config::var_get_name(name)?;
                let raw = GLOBAL
                    .lock()
                    .raw_bool
                    .iter()
                    .find(|(k, _)| *k == key && key != "adaptive_hash_index")
                    .map(|(_, v)| *v);
                let v = match (b, raw) {
                    (true, Some(r)) => r,
                    (true, None) => IB_TRUE,
                    (false, _) => IB_FALSE,
                };
                unsafe { *(value as *mut ib_bool_t) = v };
            }
            CfgValue::Ulint(n) | CfgValue::Ulong(n) => unsafe {
                *(value as *mut c_ulong) = n as c_ulong;
            },
            CfgValue::Text(s) => {
                let key = Config::var_get_name(name)?;
                // 1.0.6 reads data_file_path and log_group_home_dir back
                // as NULL (its getters do not return the parsed value).
                let null =
                    matches!(key, "data_file_path" | "log_group_home_dir")
                        || GLOBAL.lock().null_text.contains(&key);
                let p =
                    if null { std::ptr::null() } else { text_ptr(name, &s)? };
                unsafe { *(value as *mut *const c_char) = p };
            }
            CfgValue::Callback(_) => {
                let p = callback_slot(name)
                    .map_or(std::ptr::null_mut(), |(s, _)| {
                        s.load(Ordering::Acquire)
                    });
                unsafe { *(value as *mut *mut c_void) = p };
            }
        }
        Ok(())
    })
}

/// A C string for a text value that stays valid until the value changes.
fn text_ptr(name: &str, s: &str) -> Result<*const c_char> {
    let key = Config::var_get_name(name)?;
    let mut g = GLOBAL.lock();
    if let Some((_, c)) = g.text.iter().find(|(k, _)| *k == key)
        && c.as_bytes() == s.as_bytes()
    {
        return Ok(c.as_ptr());
    }
    let c = CString::new(s).map_err(|_| invalid("text value contains NUL"))?;
    let p = c.as_ptr();
    g.text.retain(|(k, _)| *k != key);
    g.text.push((key, c));
    Ok(p)
}

/// `ib_cfg_get_all`: `*names` is a `malloc`ed array of static strings;
/// the caller frees it with `free`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ib_cfg_get_all(
    names: *mut *mut *const c_char,
    names_num: *mut u32,
) -> ib_err_t {
    static NAMES: OnceLock<Vec<CString>> = OnceLock::new();
    err_guard("ib_cfg_get_all", || {
        // SAFETY: out-pointer arguments.
        let names = unsafe { out(names, "names") }?;
        // SAFETY: as above.
        let names_num = unsafe { out(names_num, "names_num") }?;
        let all = NAMES.get_or_init(|| {
            Config::get_all()
                .into_iter()
                .map(|n| CString::new(n).expect("no NUL"))
                .collect()
        });
        // SAFETY: plain malloc; the caller frees the array with free().
        let arr =
            unsafe { libc_malloc(all.len() * size_of::<*const c_char>()) }
                as *mut *const c_char;
        if arr.is_null() {
            return Err(Error::new(DbErr::OutOfMemory));
        }
        for (i, n) in all.iter().enumerate() {
            // SAFETY: `arr` has room for `all.len()` pointers.
            unsafe { arr.add(i).write(n.as_ptr()) };
        }
        *names = arr;
        *names_num = all.len() as u32;
        Ok(())
    })
}

unsafe extern "C" {
    #[link_name = "malloc"]
    fn libc_malloc(size: usize) -> *mut c_void;
}
