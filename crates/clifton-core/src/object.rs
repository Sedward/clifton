//! The user-facing object model (ARCHITECTURE.md §5.1).

use std::fmt;

use clifton_storage::{Batch, Entry, KeyRange, ObjectId, Op, ReadView, StorageError, Timestamp};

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
        // Scan the batch in reverse: the last write to this key wins (G6).
        for op in self.writes.ops.iter().rev() {
            match op {
                Op::Put { key: k, value, .. } if k.as_slice() == key => {
                    return Ok(Some(value.clone()));
                }
                Op::Delete { key: k } if k.as_slice() == key => {
                    return Ok(None);
                }
                Op::DeleteRange { start, end }
                    if key >= start.as_slice() && key < end.as_slice() =>
                {
                    return Ok(None);
                }
                _ => {}
            }
        }
        // Fall through to the layered view (engine + overlay).
        Ok(self.view.get(self.object, key)?)
    }

    /// Up to `limit` entries in `range`, ascending by key, including this turn's own
    /// writes and deletes (G6).
    pub fn list(&self, range: &KeyRange, limit: usize) -> Result<Vec<Entry>, ObjectError> {
        // Start from the view (engine + overlay).
        let mut entries: std::collections::BTreeMap<Vec<u8>, Vec<u8>> = self
            .view
            .range(self.object, range, usize::MAX)?
            .into_iter()
            .collect();

        // Apply batch ops in order.
        for op in &self.writes.ops {
            match op {
                Op::Put { key, value } => {
                    entries.insert(key.clone(), value.clone());
                }
                Op::Delete { key } => {
                    entries.remove(key);
                }
                Op::DeleteRange { start, end } => {
                    entries.retain(|k, _| {
                        !(k.as_slice() >= start.as_slice() && k.as_slice() < end.as_slice())
                    });
                }
                _ => {}
            }
        }

        // Filter to the requested range and limit.
        let out: Vec<Entry> = entries
            .into_iter()
            .filter(|(k, _)| clifton_storage::in_range(range, k))
            .take(limit)
            .collect();
        Ok(out)
    }

    /// The object's alarm as this turn sees it.
    pub fn alarm(&self) -> Result<Option<Timestamp>, ObjectError> {
        // Scan the batch in reverse: the last alarm op wins.
        for op in self.writes.ops.iter().rev() {
            match op {
                Op::SetAlarm(ts) => return Ok(Some(*ts)),
                Op::DeleteAlarm => return Ok(None),
                _ => {}
            }
        }
        Ok(self.view.alarm(self.object)?)
    }

    /// Stages `key = value`.
    pub fn put(&mut self, key: &[u8], value: &[u8]) {
        self.writes.ops.push(Op::Put {
            key: key.to_vec(),
            value: value.to_vec(),
        });
    }

    /// Stages the removal of `key`.
    pub fn delete(&mut self, key: &[u8]) {
        self.writes.ops.push(Op::Delete { key: key.to_vec() });
    }

    /// Stages the removal of every key in `[start, end)`.
    pub fn delete_range(&mut self, start: &[u8], end: &[u8]) {
        self.writes.ops.push(Op::DeleteRange {
            start: start.to_vec(),
            end: end.to_vec(),
        });
    }

    /// Stages setting the alarm to `at`. Durable exactly when the turn commits.
    pub fn set_alarm(&mut self, at: Timestamp) {
        self.writes.ops.push(Op::SetAlarm(at));
    }

    /// Stages removing the alarm.
    pub fn delete_alarm(&mut self) {
        self.writes.ops.push(Op::DeleteAlarm);
    }

    /// The current time from the injected clock (the last `Event::Tick`).
    pub fn now(&self) -> Timestamp {
        self.now
    }

    /// The batch this turn produced. Used by the host when the turn ends.
    pub(crate) fn into_batch(self) -> Batch {
        self.writes
    }
}
