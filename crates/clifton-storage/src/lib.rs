//! Storage interfaces for Clifton: the [`LogStore`] (the source of truth) and the
//! [`Engine`] (materialized state, a rebuildable cache of the log). See
//! `ARCHITECTURE.md` §7 and `docs/design/m1-interfaces.md`.
//!
//! Both traits are **driver-side**: `clifton-core` never calls them. The core emits
//! commands such as `Append` and `Apply`; a driver (real or simulated) executes them
//! against these traits and reports the results back as events. The core only reads,
//! through [`ReadView`].

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::fmt;
use std::ops::Bound;

pub mod mem;
mod types;

pub use types::{Batch, Entry, KeyRange, LogRecord, Lsn, ObjectId, Op, Timestamp};

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// A failure of the underlying storage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StorageError {
    /// An I/O error. After a failed [`LogStore::sync`] the durability of everything
    /// appended since the last successful sync is **unknown** (see G4 and the
    /// "fsyncgate" note in `docs/design/m1-interfaces.md`).
    Io(String),
    /// Stored data failed validation (CRC, framing, LSN order). Never silently skipped (A3).
    Corrupt(String),
    /// A record arrived out of order: the store expected `expected` and got `got` (G9).
    OutOfOrder {
        /// The LSN the store expected next.
        expected: Lsn,
        /// The LSN it was given.
        got: Lsn,
    },
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StorageError::Io(m) => write!(f, "I/O error: {m}"),
            StorageError::Corrupt(m) => write!(f, "corrupt data: {m}"),
            StorageError::OutOfOrder { expected, got } => {
                write!(
                    f,
                    "out-of-order LSN: expected {}, got {}",
                    expected.0, got.0
                )
            }
        }
    }
}

impl std::error::Error for StorageError {}

// ---------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------

/// Read-only, synchronous access to materialized state. This is the only storage
/// interface the core sees.
///
/// Implementations must be deterministic: the same state gives the same answers,
/// and `range` returns keys in ascending byte order (rule 4 in `AGENTS.md`).
pub trait ReadView {
    /// The value of `key` in `object`, if any.
    fn get(&self, object: &ObjectId, key: &[u8]) -> Result<Option<Vec<u8>>, StorageError>;

    /// Up to `limit` entries of `object` whose keys are in `range`, ascending by key.
    fn range(
        &self,
        object: &ObjectId,
        range: &KeyRange,
        limit: usize,
    ) -> Result<Vec<Entry>, StorageError>;

    /// The object's alarm, if one is set.
    fn alarm(&self, object: &ObjectId) -> Result<Option<Timestamp>, StorageError>;

    /// The highest LSN applied to this view for `object` ([`Lsn::ZERO`] if none).
    fn applied_lsn(&self, object: &ObjectId) -> Result<Lsn, StorageError>;
}

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

/// Materialized state of every object: a cache of the log (§7.1).
///
/// The engine does **not** need to be durable when a batch commits; the log is.
/// A buggy or lagging engine must not be able to violate G4, because recovery
/// replays the log.
pub trait Engine: ReadView {
    /// Applies `record.batch` to `record.object` and records `record.lsn` as its
    /// applied LSN, atomically (G3).
    ///
    /// - `record.lsn <= applied_lsn`: no-op, returns `Ok` (makes replay idempotent, G8).
    /// - `record.lsn == applied_lsn.next()`: applies it.
    /// - otherwise: [`StorageError::OutOfOrder`], nothing changes.
    fn apply(&mut self, record: &LogRecord) -> Result<(), StorageError>;

    /// Makes everything applied so far durable. After `Ok`, the log may be
    /// truncated up to each object's applied LSN.
    fn checkpoint(&mut self) -> Result<(), StorageError>;

    /// Every object that has an alarm, ascending by `ObjectId`. Used to rebuild the
    /// alarm index at startup (G7).
    fn alarms(&self) -> Result<Vec<(ObjectId, Timestamp)>, StorageError>;
}

// ---------------------------------------------------------------------------
// Log
// ---------------------------------------------------------------------------

/// The durable, ordered, per-object log: the source of truth (§7.1).
///
/// Durability follows the `write` + `fsync` model on purpose, so that the
/// simulator can model it directly (A1, A2):
/// [`append`](LogStore::append) buffers a record; only a successful
/// [`sync`](LogStore::sync) makes every buffered record durable. One `sync` for many
/// records is group commit.
pub trait LogStore {
    /// Buffers `record`. Not durable until a later `sync` succeeds.
    ///
    /// Must reject a record whose LSN is not exactly `tail(object).next()`
    /// (counting buffered records) with [`StorageError::OutOfOrder`] (G9).
    ///
    /// Exception: when `tail(object)` is [`Lsn::ZERO`] (the log holds no record of the
    /// object and does not remember one, e.g. after its records were truncated and the log
    /// was reopened), any LSN `>= 1` is accepted. Continuity across truncation is then
    /// owned by the caller (the host continues from the engine's applied LSN) and checked
    /// by [`recover`].
    fn append(&mut self, record: &LogRecord) -> Result<(), StorageError>;

    /// Makes every record appended so far durable.
    ///
    /// On `Err`, the durability of the records appended since the last successful
    /// `sync` is unknown: some, all or none may survive a crash. Callers must not
    /// retry and assume success; they must reload from what is durable.
    fn sync(&mut self) -> Result<(), StorageError>;

    /// The records of `object` with `lsn >= from`, ascending by LSN, including
    /// buffered (not yet synced) ones.
    fn read_from(&self, object: &ObjectId, from: Lsn) -> Result<Vec<LogRecord>, StorageError>;

    /// The highest LSN appended for `object`, including buffered records
    /// ([`Lsn::ZERO`] if none). [`truncate`](LogStore::truncate) never lowers it while the
    /// log is open; after a reopen it is the highest LSN still stored.
    fn tail(&self, object: &ObjectId) -> Result<Lsn, StorageError>;

    /// Every object with at least one record, ascending.
    fn objects(&self) -> Result<Vec<ObjectId>, StorageError>;

    /// Allows the store to delete records of `object` with `lsn <= upto`. Only
    /// called after an engine checkpoint covers `upto`.
    fn truncate(&mut self, object: &ObjectId, upto: Lsn) -> Result<(), StorageError>;
}

// ---------------------------------------------------------------------------
// Recovery
// ---------------------------------------------------------------------------

/// What [`recover`] did, for logging and for the G8 checker.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Objects whose engine state was behind the log, ascending by `ObjectId`.
    pub replayed: Vec<Replayed>,
}

/// One object's replay during [`recover`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replayed {
    /// The object.
    pub object: ObjectId,
    /// First LSN replayed.
    pub from: Lsn,
    /// Last LSN replayed (inclusive).
    pub to: Lsn,
}

/// Recovery (§7.5): for every object in `log`, applies the records past the
/// engine's applied LSN, in order.
///
/// Must be a deterministic function of the durable contents of `engine` and `log`
/// (G8), and idempotent: running it again changes nothing. Afterwards
/// `engine.applied_lsn(o) >= log.tail(o)` for every object `o`.
///
/// The engine may be **ahead** of the log: after a checkpoint, the log's records up to the
/// checkpoint may have been truncated (M2 design S6). What must hold is **continuity**: the
/// log's first record of an object must be at or before `applied_lsn + 1`. A log that starts
/// later has lost records the engine never saw: [`StorageError::Corrupt`] (G4, G9).
///
/// (An engine that is ahead because the log lost *synced* records cannot be told apart from a
/// truncated log here; the simulator's checkers catch that case.)
pub fn recover<E: Engine, L: LogStore>(
    engine: &mut E,
    log: &L,
) -> Result<RecoveryReport, StorageError> {
    let mut report = RecoveryReport::default();
    // Objects in ascending order (G8: deterministic).
    for object in &log.objects()? {
        let applied = engine.applied_lsn(object)?;
        let records = log.read_from(object, Lsn::ZERO)?;
        let Some(first) = records.first() else {
            continue;
        };
        if first.lsn > applied.next() {
            return Err(StorageError::Corrupt(format!(
                "gap for {object:?}: engine applied up to {}, log starts at {}",
                applied.0, first.lsn.0
            )));
        }
        let to_apply: Vec<&LogRecord> = records.iter().filter(|r| r.lsn > applied).collect();
        if let (Some(from), Some(to)) = (to_apply.first(), to_apply.last()) {
            let (from, to) = (from.lsn, to.lsn);
            for rec in to_apply {
                engine.apply(rec)?;
            }
            report.replayed.push(Replayed {
                object: object.clone(),
                from,
                to,
            });
        }
    }
    Ok(report)
}

/// Helper for implementing [`ReadView::range`]: whether `key` lies in `range`.
pub fn in_range(range: &KeyRange, key: &[u8]) -> bool {
    let lower = match &range.start {
        Bound::Included(s) => key >= s.as_slice(),
        Bound::Excluded(s) => key > s.as_slice(),
        Bound::Unbounded => true,
    };
    let upper = match &range.end {
        Bound::Included(e) => key <= e.as_slice(),
        Bound::Excluded(e) => key < e.as_slice(),
        Bound::Unbounded => true,
    };
    lower && upper
}
