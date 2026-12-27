//! The user-facing object model (ARCHITECTURE.md §5.1).

use std::fmt;

use clifton_storage::{Batch, Entry, KeyRange, ObjectId, ReadView, StorageError, Timestamp};

/// Why a handler failed. A failed turn writes nothing (G3), and the host drops the
/// in-memory instance, because its fields may have changed (see the design note).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObjectError {
    /// A storage read failed.
    Storage(StorageError),
    /// The handler rejected the request.
    App(String),
}

impl fmt::Display for ObjectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ObjectError::Storage(e) => write!(f, "storage: {e}"),
            ObjectError::App(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for ObjectError {}

impl From<StorageError> for ObjectError {
    fn from(e: StorageError) -> Self {
        ObjectError::Storage(e)
    }
}

/// A durable object class. Handlers are **synchronous** (§5.2): a turn is a function
/// `(state, input) -> (batch, response)`.
///
/// In-memory fields are a cache: storage is the truth. The host may drop an instance
/// at any time and call [`activate`](DurableObject::activate) again.
pub trait DurableObject: Sized + 'static {
    /// The message type of a call.
    type Request;
    /// The reply type of a successful call.
    type Response;

    /// Builds the in-memory instance from storage. Read-only: it cannot write.
    fn activate(ctx: &Ctx<'_>) -> Result<Self, ObjectError>;

    /// One turn for one call.
    fn handle(
        &mut self,
        ctx: &mut Ctx<'_>,
        req: Self::Request,
    ) -> Result<Self::Response, ObjectError>;

    /// One turn for the alarm. Before it runs, the host stages a `DeleteAlarm` in the
    /// batch; the handler may call [`Ctx::set_alarm`] to schedule another (G7).
    fn alarm(&mut self, ctx: &mut Ctx<'_>) -> Result<(), ObjectError> {
        let _ = ctx;
        Ok(())
    }
}

/// The storage API of one turn.
///
/// Reads see, in order of precedence: this turn's own writes, then every earlier
/// committed (or, in M3, pending) batch of the object, then the engine (G6).
/// Writes are buffered into the turn's [`Batch`] and become visible to others only
/// when it commits.
///
/// Private fields may change; the public methods are the contract.
pub struct Ctx<'a> {
    object: &'a ObjectId,
    view: &'a dyn ReadView,
    writes: Batch,
    now: Timestamp,
}

impl<'a> Ctx<'a> {
    /// Built by the host for each turn. `view` already layers committed-but-unapplied
    /// batches over the engine.
    #[expect(
        dead_code,
        reason = "used by Host::step in M1; remove this attribute then"
    )]
    pub(crate) fn new(object: &'a ObjectId, view: &'a dyn ReadView, now: Timestamp) -> Self {
        Self {
            object,
            view,
            writes: Batch::default(),
            now,
        }
    }

    /// The object this turn belongs to.
    pub fn id(&self) -> &ObjectId {
        self.object
    }

    /// The value of `key`, including this turn's own writes (G6).
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, ObjectError> {
        let _ = (key, self.view);
        todo!("M1")
    }

    /// Up to `limit` entries in `range`, ascending by key, including this turn's own
    /// writes and deletes (G6).
    pub fn list(&self, range: &KeyRange, limit: usize) -> Result<Vec<Entry>, ObjectError> {
        let _ = (range, limit);
        todo!("M1")
    }

    /// The object's alarm as this turn sees it.
    pub fn alarm(&self) -> Result<Option<Timestamp>, ObjectError> {
        todo!("M1")
    }

    /// Stages `key = value`.
    pub fn put(&mut self, key: &[u8], value: &[u8]) {
        let _ = (key, value, &mut self.writes);
        todo!("M1")
    }

    /// Stages the removal of `key`.
    pub fn delete(&mut self, key: &[u8]) {
        let _ = key;
        todo!("M1")
    }

    /// Stages the removal of every key in `[start, end)`.
    pub fn delete_range(&mut self, start: &[u8], end: &[u8]) {
        let _ = (start, end);
        todo!("M1")
    }

    /// Stages setting the alarm to `at`. Durable exactly when the turn commits.
    pub fn set_alarm(&mut self, at: Timestamp) {
        let _ = at;
        todo!("M1")
    }

    /// Stages removing the alarm.
    pub fn delete_alarm(&mut self) {
        todo!("M1")
    }

    /// The current time from the injected clock (the last `Event::Tick`).
    pub fn now(&self) -> Timestamp {
        self.now
    }

    /// The batch this turn produced. Used by the host when the turn ends.
    #[expect(
        dead_code,
        reason = "used by Host::step in M1; remove this attribute then"
    )]
    pub(crate) fn into_batch(self) -> Batch {
        self.writes
    }
}
