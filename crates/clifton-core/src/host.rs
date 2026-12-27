//! The object host: a sans-I/O state machine that runs turns and enforces the gates.

use std::fmt;

use clifton_storage::{LogRecord, Lsn, ObjectId, ReadView, StorageError, Timestamp};

use crate::object::{DurableObject, ObjectError};

/// Identifies one call. Chosen by the driver, unique per host lifetime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CallId(pub u64);

/// Host settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// The class this host serves. Calls to other classes fail with
    /// [`CallError::WrongClass`]. (One class per host in M1.)
    pub class: String,
    /// Delay before retrying a failed alarm turn, in milliseconds (G7).
    pub alarm_retry_ms: u64,
}

/// Something that happened outside the core.
#[derive(Debug)]
pub enum Event<Req> {
    /// A client called `object` with `request`.
    Call {
        /// The driver's id for this call; the reply carries it.
        call: CallId,
        /// The target object.
        object: ObjectId,
        /// The message.
        request: Req,
    },
    /// Every record of `object` with an LSN up to and including `upto` is durable.
    Synced {
        /// The object.
        object: ObjectId,
        /// The highest durable LSN.
        upto: Lsn,
    },
    /// Syncing `object`'s log failed. Durability of its pending records is unknown.
    SyncFailed {
        /// The object.
        object: ObjectId,
        /// What went wrong.
        error: StorageError,
    },
    /// The engine applied `object`'s record at `lsn`.
    Applied {
        /// The object.
        object: ObjectId,
        /// The applied LSN.
        lsn: Lsn,
    },
    /// The engine failed to apply `object`'s record at `lsn`.
    ApplyFailed {
        /// The object.
        object: ObjectId,
        /// The LSN that failed.
        lsn: Lsn,
        /// What went wrong.
        error: StorageError,
    },
    /// The driver finished a [`Command::Reload`]: the engine now holds exactly the
    /// object's durable log.
    Reloaded {
        /// The object.
        object: ObjectId,
    },
    /// The injected clock advanced to `now`. Time never goes backwards in events
    /// (the driver clamps a jumping clock).
    Tick {
        /// The current time.
        now: Timestamp,
    },
}

/// Something the core asks the outside world to do.
#[derive(Debug, PartialEq)]
pub enum Command<Resp> {
    /// Append `record` to the log and sync it, then report `Synced` or `SyncFailed`.
    /// The driver may combine several appends into one sync (group commit).
    Append(LogRecord),
    /// Apply a durable record to the engine, then report `Applied` or `ApplyFailed`.
    /// Per object, the driver must apply in LSN order. May be deferred.
    Apply(LogRecord),
    /// Deliver a reply to the caller. Emitted only after the gate opens (G5).
    Reply {
        /// The call being answered.
        call: CallId,
        /// The outcome.
        result: Result<Resp, CallError>,
    },
    /// Make the engine reflect exactly the durable log of `object` (re-read it and
    /// apply what is missing), then report `Reloaded`.
    Reload {
        /// The object.
        object: ObjectId,
    },
    /// Send a `Tick` at or after `at`. A later `WakeAt` replaces earlier ones.
    WakeAt(Timestamp),
}

/// Why a call failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallError {
    /// The handler (or activation) returned an error. Nothing was written.
    Object(ObjectError),
    /// The handler panicked. Nothing was written.
    Panicked,
    /// The commit failed and **may or may not** have taken effect (the log sync
    /// failed). Retry with an idempotency key (M5).
    Indeterminate,
    /// The object is reloading after a storage failure. Nothing was written; retry.
    Unavailable,
    /// The call named a class this host does not serve. Nothing was written.
    WrongClass,
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CallError::Object(e) => write!(f, "object error: {e}"),
            CallError::Panicked => write!(f, "handler panicked"),
            CallError::Indeterminate => write!(f, "commit outcome unknown"),
            CallError::Unavailable => write!(f, "object unavailable"),
            CallError::WrongClass => write!(f, "wrong class"),
        }
    }
}

impl std::error::Error for CallError {}

/// Runs turns for every object of one class, in **strict mode** (§5.4): an object's
/// next turn starts only after its previous batch is durable.
///
/// Private fields may change; `new` and `step` are the contract.
pub struct Host<O: DurableObject> {
    config: Config,
    now: Timestamp,
    _objects: std::marker::PhantomData<O>,
}

impl<O: DurableObject> Host<O> {
    /// A host that starts at time `now`, with the alarms found by recovery
    /// (`Engine::alarms`). Run `clifton_storage::recover` before creating it: the host
    /// assumes `view.applied_lsn(o)` is each object's last committed LSN.
    pub fn new(config: Config, now: Timestamp, alarms: Vec<(ObjectId, Timestamp)>) -> Self {
        let _ = alarms;
        Self {
            config,
            now,
            _objects: std::marker::PhantomData,
        }
    }

    /// Handles one event. `view` is the engine; the host layers its own
    /// committed-but-unapplied batches on top of it for reads.
    ///
    /// Deterministic: the same sequence of events against the same views produces the
    /// same commands, in the same order.
    pub fn step(
        &mut self,
        view: &dyn ReadView,
        event: Event<O::Request>,
    ) -> Vec<Command<O::Response>> {
        let _ = (view, event, &self.config, self.now);
        todo!("M1")
    }
}
