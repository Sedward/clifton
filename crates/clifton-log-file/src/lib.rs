//! The local, file-based [`LogStore`](clifton_storage::LogStore) for embedded mode
//! (ARCHITECTURE.md §7.3, M2 design S1, S4–S6). It never touches `std::fs` directly: it is written
//! against the [`Fs`] trait, so the simulator can run it on a simulated disk.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod crc32c;
pub mod file_log;
pub mod fs;
pub mod record;

pub use file_log::{FileLog, FileLogConfig};
pub use fs::{Fs, FsError};
