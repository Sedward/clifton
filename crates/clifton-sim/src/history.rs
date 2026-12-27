//! What an outside observer sees during a simulation (M2 design S11), and the hooks through
//! which checkers observe it. Written by the maintainer.

use clifton_core::{CallError, ObjectId, Timestamp};
use clifton_log_file::FileLog;
use clifton_storage::mem::MemEngine;

use crate::fs::SimFs;
use crate::object::{KvOp, KvResult};

/// One observed event, in the order it happened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HistoryEvent {
    /// A client sent a call.
    Invoke {
        /// The call id.
        call: u64,
        /// The target object.
        object: ObjectId,
        /// The request.
        ops: Vec<KvOp>,
        /// Virtual time.
        at: Timestamp,
    },
    /// A client received a reply.
    Reply {
        /// The call id.
        call: u64,
        /// The reply.
        result: Result<Vec<KvResult>, CallError>,
        /// Virtual time.
        at: Timestamp,
    },
    /// The machine lost power. Every call without a reply is lost to its client.
    PowerLoss {
        /// Virtual time.
        at: Timestamp,
    },
    /// The process stopped and started again (after a power loss or a fatal error). Calls without
    /// a reply are lost to their clients.
    Restart {
        /// Virtual time.
        at: Timestamp,
    },
    /// The workload ended and faults were turned off; the sim runs until quiet (G7).
    Quiesce {
        /// Virtual time.
        at: Timestamp,
    },
}

/// The process right after recovery: what the checkers may inspect at a restart.
pub struct Recovered<'a> {
    /// The engine after `recover`.
    pub engine: &'a MemEngine,
    /// The log after `FileLog::open`.
    pub log: &'a FileLog<SimFs>,
}

/// A violation found by a checker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Violation {
    /// The checker's name (e.g. `g4_durable_acks`).
    pub checker: &'static str,
    /// What went wrong, for a person reading a failing seed.
    pub message: String,
}

/// A checker: observes the run through these hooks and reports violations. Hooks are called by
/// the simulator at the moments named; all have default no-op implementations.
pub trait Checker {
    /// The checker's name.
    fn name(&self) -> &'static str;

    /// Called after every history event is recorded. `fs` is the disk at that moment.
    fn on_event(&mut self, history: &[HistoryEvent], fs: &SimFs) -> Result<(), Violation> {
        let _ = (history, fs);
        Ok(())
    }

    /// Called after every restart, once recovery is done and before any new input.
    fn on_recovered(
        &mut self,
        history: &[HistoryEvent],
        recovered: &Recovered<'_>,
    ) -> Result<(), Violation> {
        let _ = (history, recovered);
        Ok(())
    }

    /// Called once at the end, after the quiet phase, with the final recovered state (the sim
    /// ends with a clean shutdown and one last recovery).
    fn at_end(
        &mut self,
        history: &[HistoryEvent],
        recovered: &Recovered<'_>,
    ) -> Result<(), Violation> {
        let _ = (history, recovered);
        Ok(())
    }
}
