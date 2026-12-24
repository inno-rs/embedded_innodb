//! Models of the page split described in `docs/design/blink-split.md`,
//! checked with [Stateright](https://docs.rs/stateright).
//!
//! * [`tree`]: the pages, the threads and the crash. What is on the pages,
//!   and what searches and scans find there.
//! * [`latches`]: who waits for whom. Only the order of the latches.
//!
//! See `spec/README.md` for how to run them, and for what they leave out.

pub mod latches;
pub mod runs;
pub mod tree;
