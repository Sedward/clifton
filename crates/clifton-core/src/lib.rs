//! Pure state machines (sans-I/O): object host, turn execution, gates, alarms.
//!
//! This crate is **sans-I/O**: no `std::fs`, `std::net`, `std::time::{SystemTime, Instant}`,
//! threads, `rand`, or async runtimes. Everything nondeterministic arrives as an [`Event`];
//! everything the outside world must do leaves as a [`Command`]. `clippy.toml` in this crate
//! enforces the rule.
//!
//! The two halves:
//! - [`DurableObject`] and [`Ctx`]: what a user implements and the storage API of a turn.
//! - [`Host`]: the state machine that runs turns and enforces the gates (G2–G6).
//!
//! See `docs/design/m1-interfaces.md`.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod host;
mod object;

pub use clifton_storage::{Batch, Entry, KeyRange, LogRecord, Lsn, ObjectId, Op, Timestamp};
pub use host::{CallError, CallId, Command, Config, Event, Host};
pub use object::{Ctx, DurableObject, ObjectError};
