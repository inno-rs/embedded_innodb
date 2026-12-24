//! The server layer: configuration, startup and shutdown of an engine
//! instance (`srv/` of Embedded InnoDB 1.0.6).
pub mod srv0conf;
pub mod srv0dict;
pub mod srv0engine;
pub mod srv0srv;
pub mod srv0start;
mod srv0start_tests;

pub use srv0conf::{
    DataFilePath, FlushMethod, KeyFormat, PageFormat, PageSplit, SrvConfig,
};
pub use srv0engine::{Srv, SrvShutdown, SrvStartup, dict_err};
mod srv0engine_tests;
