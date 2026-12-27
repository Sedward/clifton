//! The deterministic simulator (ARCHITECTURE.md §11.2, `docs/design/m2-simulator.md`).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod fs;
pub mod rng;

pub use fs::{FsFaults, FsStats, SimFs};
pub use rng::{Ppm, SimRng};
