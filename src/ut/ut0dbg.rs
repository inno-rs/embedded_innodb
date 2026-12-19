/// Alias for the standard `assert` macro, used for assertions that should always be checked.
///
/// This is used for critical assertions that must be verified in all build configurations,
/// including release builds. Use this for conditions that, if false, would lead to data corruption
/// or other serious issues.
pub(crate) use core::assert as ut_a;
#[cfg(test)]
use std::sync::Once;

#[cfg(all(test, not(miri)))]
use ctor::ctor;
/// Alias for the standard `debug_assert` macro, used for assertions that should only be checked in debug builds.
///
/// This is used for assertions that are important for debugging but might impact performance
/// in release builds. These assertions are only checked in debug builds and are no-ops in release builds.
pub(crate) use debug_assert as ut_ad;
#[cfg(test)]
use tracing_subscriber::EnvFilter;

/// Macro for triggering a panic with a custom error message.
///
/// This macro is used to indicate unrecoverable error conditions in the code.
/// It always triggers a panic with the provided message and optional format arguments.
/// Unlike `ut_a` and `ut_ad`, this macro is explicitly used to terminate execution
/// when an invalid state is detected, regardless of build configuration.
#[macro_export]
macro_rules! ut_panic {
    ($msg:expr $(, $args:tt)* ) => {
        panic!($msg $(, $args)*)
    };
}

/// Macro for unwrapping an Option and panicking with a custom error message if None.
///
/// This macro is used to extract the value from an Option and panic with a specified
/// error message if the Option is None. It's similar to the standard `unwrap()` method
/// but allows for custom error messages with format arguments.
///
/// # Examples
///
/// ```
/// use innodb::some_or_panic;
/// let opt = Some(42);
/// let value = some_or_panic!(opt, "Expected a value");
/// assert_eq!(value, 42);
///
/// // With formatting:
/// let opt: Option<i32> = None;
/// // This would panic with the message: "Missing value for key: example"
/// // let value = some_or_panic!(opt, "Missing value for key: {}", "example");
/// ```
#[macro_export]
macro_rules! some_or_panic {
    // Case 1: only option, no message
    ($opt:expr) => {
        match $opt {
            Some(val) => val,
            None => panic!("Expected Some(_), got None"),
        }
    };

    // Case 2: message only (no formatting args)
    ($opt:expr, $msg:expr) => {
        match $opt {
            Some(val) => val,
            None => panic!("{}", $msg),
        }
    };

    // Case 3: message with formatting args
    ($opt:expr, $fmt:expr, $($arg:tt)+) => {
        match $opt {
            Some(val) => val,
            None => panic!($fmt, $($arg)+),
        }
    };
}

/// Asserts that a boolean expression is `true` at compile-time.
///
/// Rust provides [`const` blocks], which can be used flexibly within methods, but cannot be used
/// directly at the top level. This macro serves as a helper to perform compile-time assertions
/// outside of methods.
///
/// [`const` blocks]: https://doc.rust-lang.org/reference/expressions/block-expr.html#const-blocks
//
// TODO: Introduce `const_assert_eq!()` once `assert_eq!()` can be used in the `const` context.
#[macro_export]
macro_rules! const_assert {
    ($cond:expr $(,)?) => { const _: () = assert!($cond); };
    ($cond:expr, $($arg:tt)+) => { const _: () = assert!($cond, $($arg)*); };
}

/// Static guard to ensure tracing is initialized only once.
///
/// This uses the `Once` type from the standard library to ensure that the tracing
/// initialization code is executed exactly once, even if `init_tracing` is called
/// multiple times from different parts of the code.
#[cfg(test)]
static INIT: Once = Once::new();

/// Initializes the tracing system for logging and diagnostics.
///
/// This function sets up the tracing subscriber with a test writer and TRACE level logging.
/// It uses the `Once` guard to ensure that initialization happens only once, regardless
/// of how many times this function is called.
///
/// Only in this crate's unit tests: a library must not install a global
/// subscriber (the C ABI bridges `tracing` to the `ib_logger_set`
/// callback, and applications choose their own).
#[cfg(test)]
#[cfg_attr(not(miri), ctor)]
fn init_tracing() {
    INIT.call_once(|| {
        tracing_subscriber::fmt()
            .with_env_filter(
                EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| EnvFilter::new("info")),
            )
            .with_test_writer()
            .init();
    });
}
