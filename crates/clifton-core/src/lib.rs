//! Pure state machines (sans-I/O): object host, turn execution, gates, alarms, recovery, ownership protocol.
//!
//! This crate is **sans-I/O**: no `std::fs`, `std::net`, `std::time::{SystemTime, Instant}`, threads,
//! `rand`, or async runtimes. Everything nondeterministic arrives as an event.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

#[cfg(test)]
mod tests {
    #[test]
    fn it_works() {}
}
