//! Core data types shared by storage and the core.

use std::ops::Bound;

/// Identity of a durable object: its class name and a key. There is exactly one
/// logical instance per `ObjectId`, forever (G1).
///
/// Ordered by `(class, key)`; all per-object collections iterate in this order.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectId {
    /// The registered class name, for example `"counter"`.
    pub class: String,
    /// The object's key within its class.
    pub key: Vec<u8>,
}

impl ObjectId {
    /// Builds an `ObjectId`.
    pub fn new(class: impl Into<String>, key: impl Into<Vec<u8>>) -> Self {
        Self {
            class: class.into(),
            key: key.into(),
        }
    }
}

/// Log sequence number. Per object, starting at 1 for the first committed batch.
/// [`Lsn::ZERO`] means "nothing committed".
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Lsn(pub u64);

impl Lsn {
    /// No batch committed yet.
    pub const ZERO: Lsn = Lsn(0);

    /// The following LSN.
    pub fn next(self) -> Lsn {
        // Overflow would need 2^64 commits to one object; treat it as impossible.
        Lsn(self.0.saturating_add(1))
    }
}

/// A point in time, in milliseconds since the Unix epoch, **as reported by the
/// injected clock**. The core never reads the system clock (§6.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(pub u64);

/// A key and its value, as returned by range reads.
pub type Entry = (Vec<u8>, Vec<u8>);

/// A range of keys, as in [`std::ops::RangeBounds`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRange {
    /// Lower bound.
    pub start: Bound<Vec<u8>>,
    /// Upper bound.
    pub end: Bound<Vec<u8>>,
}

impl KeyRange {
    /// Every key.
    pub fn all() -> Self {
        Self {
            start: Bound::Unbounded,
            end: Bound::Unbounded,
        }
    }

    /// Every key starting with `prefix`.
    pub fn prefix(prefix: &[u8]) -> Self {
        // The exclusive end is the prefix with its last non-0xFF byte incremented.
        let mut end = prefix.to_vec();
        while let Some(last) = end.pop() {
            if last < 0xFF {
                end.push(last + 1);
                return Self {
                    start: Bound::Included(prefix.to_vec()),
                    end: Bound::Excluded(end),
                };
            }
        }
        Self {
            start: Bound::Included(prefix.to_vec()),
            end: Bound::Unbounded,
        }
    }
}

/// One write within a batch. Applied in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    /// Sets `key` to `value`.
    Put {
        /// Key.
        key: Vec<u8>,
        /// Value.
        value: Vec<u8>,
    },
    /// Removes `key`, if present.
    Delete {
        /// Key.
        key: Vec<u8>,
    },
    /// Removes every key in `[start, end)`.
    DeleteRange {
        /// Inclusive start.
        start: Vec<u8>,
        /// Exclusive end.
        end: Vec<u8>,
    },
    /// Sets (or replaces) the object's single alarm.
    SetAlarm(Timestamp),
    /// Removes the object's alarm, if any.
    DeleteAlarm,
}

/// The writes of one turn. Applied completely or not at all (G3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Batch {
    /// The operations, in the order the turn made them.
    pub ops: Vec<Op>,
}

impl Batch {
    /// Whether the batch has no operations (a read-only turn).
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }
}

/// A batch at its place in an object's log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogRecord {
    /// The object the batch belongs to.
    pub object: ObjectId,
    /// Its position in the object's log.
    pub lsn: Lsn,
    /// The writes.
    pub batch: Batch,
}
