//! The deterministic simulator (ARCHITECTURE.md §11.2, `docs/design/m2-simulator.md`).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod fs;
pub mod history;
pub mod object;
pub mod process;
pub mod rng;
pub mod sim;

pub use fs::{FsFaults, FsStats, SimFs};
pub use history::{Checker, HistoryEvent, Recovered, Violation};
pub use object::{KvAlarmObj, KvOp, KvResult, Model};
pub use process::{Output, Process, ProcessConfig};
pub use rng::{Ppm, SimRng};
pub use sim::{Outcome, Report, SimConfig, run};
