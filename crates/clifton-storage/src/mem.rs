//! In-memory reference implementations of [`Engine`] and [`LogStore`] for testing.
//!
//! [`MemEngine`] stores every object in a `BTreeMap` and is the test oracle.
//! [`MemLog`] tracks buffered and synced records with `fsync` semantics (A1, A2),
//! and exposes test-only fault injection (`crash`, `set_next_sync_fails`).

use std::collections::BTreeMap;

use crate::{
    Engine, Entry, KeyRange, LogRecord, LogStore, Lsn, ObjectId, Op, ReadView, StorageError,
    Timestamp, in_range,
};

// ---------------------------------------------------------------------------
// MemEngine
// ---------------------------------------------------------------------------

/// An in-memory engine: one `BTreeMap` per object, plus `applied_lsn` and `alarm`.
/// The reference implementation and test oracle.
#[derive(Clone, Debug, Default)]
pub struct MemEngine {
    objects: BTreeMap<ObjectId, MemObject>,
}

#[derive(Clone, Debug)]
struct MemObject {
    applied_lsn: Lsn,
    data: BTreeMap<Vec<u8>, Vec<u8>>,
    alarm: Option<Timestamp>,
}

impl MemEngine {
    /// An empty engine.
    pub fn new() -> Self {
        Self::default()
    }
}

impl ReadView for MemEngine {
    fn get(&self, object: &ObjectId, key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        match self.objects.get(object) {
            Some(obj) => Ok(obj.data.get(key).cloned()),
            None => Ok(None),
        }
    }

    fn range(
        &self,
        object: &ObjectId,
        range: &KeyRange,
        limit: usize,
    ) -> Result<Vec<Entry>, StorageError> {
        let Some(obj) = self.objects.get(object) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(limit.min(obj.data.len()));
        for (k, v) in &obj.data {
            if !in_range(range, k) {
                continue;
            }
            out.push((k.clone(), v.clone()));
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    fn alarm(&self, object: &ObjectId) -> Result<Option<Timestamp>, StorageError> {
        Ok(self.objects.get(object).and_then(|o| o.alarm))
    }

    fn applied_lsn(&self, object: &ObjectId) -> Result<Lsn, StorageError> {
        Ok(self
            .objects
            .get(object)
            .map_or(Lsn::ZERO, |o| o.applied_lsn))
    }
}

impl Engine for MemEngine {
    fn apply(&mut self, record: &LogRecord) -> Result<(), StorageError> {
        let obj = self
            .objects
            .entry(record.object.clone())
            .or_insert_with(|| MemObject {
                applied_lsn: Lsn::ZERO,
                data: BTreeMap::new(),
                alarm: None,
            });

        if record.lsn <= obj.applied_lsn {
            // Idempotent replay (G8): already applied, nothing to do.
            return Ok(());
        }
        let expected = obj.applied_lsn.next();
        if record.lsn != expected {
            return Err(StorageError::OutOfOrder {
                expected,
                got: record.lsn,
            });
        }

        for op in &record.batch.ops {
            match op {
                Op::Put { key, value } => {
                    obj.data.insert(key.clone(), value.clone());
                }
                Op::Delete { key } => {
                    obj.data.remove(key);
                }
                Op::DeleteRange { start, end } => {
                    // Collect keys to remove first to avoid mutating during iteration.
                    let to_remove: Vec<Vec<u8>> = obj
                        .data
                        .keys()
                        .filter(|k| {
                            k.as_slice() >= start.as_slice() && k.as_slice() < end.as_slice()
                        })
                        .cloned()
                        .collect();
                    for k in to_remove {
                        obj.data.remove(&k);
                    }
                }
                Op::SetAlarm(ts) => {
                    obj.alarm = Some(*ts);
                }
                Op::DeleteAlarm => {
                    obj.alarm = None;
                }
            }
        }
        obj.applied_lsn = record.lsn;
        Ok(())
    }

    fn checkpoint(&mut self) -> Result<(), StorageError> {
        // In-memory: nothing to do.
        Ok(())
    }

    fn alarms(&self) -> Result<Vec<(ObjectId, Timestamp)>, StorageError> {
        let mut out: Vec<_> = self
            .objects
            .iter()
            .filter_map(|(id, obj)| obj.alarm.map(|ts| (id.clone(), ts)))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// MemLog
// ---------------------------------------------------------------------------

/// An in-memory log: records are stored in `BTreeMap<ObjectId, Vec<LogRecord>>`,
/// with a separate count of how many are synced (durable). Models the `write` +
/// `fsync` semantics directly (A1, A2).
#[derive(Clone, Debug, Default)]
pub struct MemLog {
    /// All records, buffered and synced, per object, in append order.
    records: BTreeMap<ObjectId, Vec<LogRecord>>,
    /// How many records per object have been synced (durable).
    synced_counts: BTreeMap<ObjectId, usize>,
    /// When true, the next call to [`sync`](LogStore::sync) returns `Err`.
    next_sync_fails: bool,
    /// The highest LSN truncated per object, so truncation never lowers `tail` (F2).
    truncated_upto: BTreeMap<ObjectId, Lsn>,
}

impl MemLog {
    /// An empty log.
    pub fn new() -> Self {
        Self::default()
    }

    // ------------------------------------------------------------------
    // Test-only fault injection
    // ------------------------------------------------------------------

    /// Drops every record that was appended but not yet synced, simulating a crash
    /// that loses the write buffer (A2).
    pub fn crash(&mut self) {
        for (object, recs) in self.records.iter_mut() {
            let synced = self.synced_counts.get(object).copied().unwrap_or(0);
            recs.truncate(synced);
        }
        // Remove entries that became empty.
        self.records.retain(|_, v| !v.is_empty());
        self.synced_counts.retain(|_, c| *c > 0);
    }

    /// Makes the next [`sync`](LogStore::sync) call return
    /// [`StorageError::Io`]\(“injected fault”).
    pub fn set_next_sync_fails(&mut self) {
        self.next_sync_fails = true;
    }
}

impl LogStore for MemLog {
    fn append(&mut self, record: &LogRecord) -> Result<(), StorageError> {
        // The next LSN must be tail + 1; with no known tail, any LSN >= 1 (LogStore contract).
        let tail = self.tail(&record.object)?;
        let expected = if tail == Lsn::ZERO && record.lsn >= Lsn(1) {
            record.lsn
        } else {
            tail.next()
        };
        let recs = self.records.entry(record.object.clone()).or_default();
        if record.lsn != expected {
            return Err(StorageError::OutOfOrder {
                expected,
                got: record.lsn,
            });
        }

        recs.push(record.clone());
        Ok(())
    }

    fn sync(&mut self) -> Result<(), StorageError> {
        if self.next_sync_fails {
            self.next_sync_fails = false;
            return Err(StorageError::Io("injected fault".into()));
        }
        // Make all records durable.
        for (object, recs) in &self.records {
            self.synced_counts.insert(object.clone(), recs.len());
        }
        Ok(())
    }

    fn read_from(&self, object: &ObjectId, from: Lsn) -> Result<Vec<LogRecord>, StorageError> {
        let Some(recs) = self.records.get(object) else {
            return Ok(Vec::new());
        };
        // Binary search for the first record with lsn >= from.
        let pos = match recs.binary_search_by_key(&from, |r| r.lsn) {
            Ok(i) => i,
            Err(i) => i,
        };
        Ok(recs[pos..].to_vec())
    }

    fn tail(&self, object: &ObjectId) -> Result<Lsn, StorageError> {
        let stored = self
            .records
            .get(object)
            .and_then(|r| r.last())
            .map_or(Lsn::ZERO, |r| r.lsn);
        let truncated = self
            .truncated_upto
            .get(object)
            .copied()
            .unwrap_or(Lsn::ZERO);
        Ok(stored.max(truncated))
    }

    fn objects(&self) -> Result<Vec<ObjectId>, StorageError> {
        let mut ids: Vec<_> = self.records.keys().cloned().collect();
        ids.sort();
        Ok(ids)
    }

    fn truncate(&mut self, object: &ObjectId, upto: Lsn) -> Result<(), StorageError> {
        let floor = upto.min(self.tail(object)?);
        let entry = self
            .truncated_upto
            .entry(object.clone())
            .or_insert(Lsn::ZERO);
        *entry = (*entry).max(floor);
        let Some(recs) = self.records.get_mut(object) else {
            return Ok(());
        };
        // Find the split point: records with lsn <= upto are removed.
        let split = match recs.binary_search_by_key(&upto, |r| r.lsn) {
            Ok(i) => i + 1, // remove up to and including upto
            Err(i) => i,    // remove all with lsn < upto (none at upto)
        };
        if split == 0 {
            return Ok(());
        }
        recs.drain(0..split);
        // Update synced count.
        if let Some(c) = self.synced_counts.get_mut(object) {
            *c = c.saturating_sub(split);
        }
        if recs.is_empty() {
            self.records.remove(object);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Batch;

    fn oid(name: &str) -> ObjectId {
        ObjectId::new("test", name.as_bytes().to_vec())
    }

    fn record(oid: &ObjectId, lsn: u64, ops: Vec<Op>) -> LogRecord {
        LogRecord {
            object: oid.clone(),
            lsn: Lsn(lsn),
            batch: Batch { ops },
        }
    }

    fn put(key: &str, val: &str) -> Op {
        Op::Put {
            key: key.as_bytes().to_vec(),
            value: val.as_bytes().to_vec(),
        }
    }

    fn delete(key: &str) -> Op {
        Op::Delete {
            key: key.as_bytes().to_vec(),
        }
    }

    // ------------------------------------------------------------------
    // MemEngine
    // ------------------------------------------------------------------

    #[test]
    fn engine_apply_in_order() {
        let mut e = MemEngine::new();
        let obj = oid("a");

        e.apply(&record(&obj, 1, vec![put("k1", "v1")])).unwrap();
        assert_eq!(e.get(&obj, b"k1").unwrap(), Some(b"v1".to_vec()));
        assert_eq!(e.applied_lsn(&obj).unwrap(), Lsn(1));

        e.apply(&record(&obj, 2, vec![put("k2", "v2")])).unwrap();
        assert_eq!(e.get(&obj, b"k2").unwrap(), Some(b"v2".to_vec()));
        assert_eq!(e.applied_lsn(&obj).unwrap(), Lsn(2));
    }

    #[test]
    fn engine_apply_idempotent() {
        let mut e = MemEngine::new();
        let obj = oid("a");

        e.apply(&record(&obj, 1, vec![put("k", "v1")])).unwrap();
        // Re-applying the same LSN is a no-op (G8).
        e.apply(&record(&obj, 1, vec![put("k", "v2")])).unwrap();
        assert_eq!(e.get(&obj, b"k").unwrap(), Some(b"v1".to_vec()));
        assert_eq!(e.applied_lsn(&obj).unwrap(), Lsn(1));
    }

    #[test]
    fn engine_apply_out_of_order() {
        let mut e = MemEngine::new();
        let obj = oid("a");

        let r = e.apply(&record(&obj, 2, vec![put("k", "v")]));
        assert!(matches!(r, Err(StorageError::OutOfOrder { .. })));
    }

    #[test]
    fn engine_delete_and_range() {
        let mut e = MemEngine::new();
        let obj = oid("a");

        e.apply(&record(
            &obj,
            1,
            vec![put("a", "1"), put("b", "2"), put("c", "3")],
        ))
        .unwrap();

        let all = e.range(&obj, &KeyRange::all(), 10).unwrap();
        assert_eq!(all.len(), 3);

        e.apply(&record(&obj, 2, vec![delete("b")])).unwrap();
        let all = e.range(&obj, &KeyRange::all(), 10).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(e.get(&obj, b"b").unwrap(), None);
    }

    #[test]
    fn engine_delete_range() {
        let mut e = MemEngine::new();
        let obj = oid("a");

        e.apply(&record(
            &obj,
            1,
            vec![put("a", "1"), put("b", "2"), put("c", "3"), put("d", "4")],
        ))
        .unwrap();

        e.apply(&record(
            &obj,
            2,
            vec![Op::DeleteRange {
                start: b"b".to_vec(),
                end: b"d".to_vec(),
            }],
        ))
        .unwrap();

        assert_eq!(e.get(&obj, b"a").unwrap(), Some(b"1".to_vec()));
        assert_eq!(e.get(&obj, b"b").unwrap(), None);
        assert_eq!(e.get(&obj, b"c").unwrap(), None);
        assert_eq!(e.get(&obj, b"d").unwrap(), Some(b"4".to_vec()));
    }

    #[test]
    fn engine_alarm() {
        let mut e = MemEngine::new();
        let obj = oid("a");

        e.apply(&record(&obj, 1, vec![Op::SetAlarm(Timestamp(100))]))
            .unwrap();
        assert_eq!(e.alarm(&obj).unwrap(), Some(Timestamp(100)));

        e.apply(&record(&obj, 2, vec![Op::DeleteAlarm])).unwrap();
        assert_eq!(e.alarm(&obj).unwrap(), None);
    }

    #[test]
    fn engine_alarms_list() {
        let mut e = MemEngine::new();
        let a = oid("a");
        let b = oid("b");

        e.apply(&record(&a, 1, vec![Op::SetAlarm(Timestamp(200))]))
            .unwrap();
        e.apply(&record(&b, 1, vec![Op::SetAlarm(Timestamp(100))]))
            .unwrap();

        let alarms = e.alarms().unwrap();
        // Sorted by ObjectId.
        assert_eq!(alarms.len(), 2);
        assert_eq!(alarms[0].0, a);
        assert_eq!(alarms[0].1, Timestamp(200));
        assert_eq!(alarms[1].0, b);
        assert_eq!(alarms[1].1, Timestamp(100));
    }

    // ------------------------------------------------------------------
    // MemLog
    // ------------------------------------------------------------------

    #[test]
    fn log_append_and_tail() {
        let mut log = MemLog::new();
        let obj = oid("x");

        assert_eq!(log.tail(&obj).unwrap(), Lsn::ZERO);

        log.append(&record(&obj, 1, vec![put("k", "v")])).unwrap();
        assert_eq!(log.tail(&obj).unwrap(), Lsn(1));

        log.append(&record(&obj, 2, vec![put("k2", "v2")])).unwrap();
        assert_eq!(log.tail(&obj).unwrap(), Lsn(2));
    }

    #[test]
    fn log_append_out_of_order() {
        let mut log = MemLog::new();
        let obj = oid("x");

        log.append(&record(&obj, 1, vec![])).unwrap();
        let r = log.append(&record(&obj, 1, vec![]));
        assert!(matches!(r, Err(StorageError::OutOfOrder { .. })));

        let r = log.append(&record(&obj, 3, vec![]));
        assert!(matches!(r, Err(StorageError::OutOfOrder { .. })));
    }

    #[test]
    fn log_sync_and_crash() {
        let mut log = MemLog::new();
        let obj = oid("x");

        log.append(&record(&obj, 1, vec![put("k1", "v1")])).unwrap();
        log.append(&record(&obj, 2, vec![put("k2", "v2")])).unwrap();

        // Before sync, read_from sees both.
        let recs = log.read_from(&obj, Lsn(1)).unwrap();
        assert_eq!(recs.len(), 2);

        log.sync().unwrap();

        // After crash, only synced records survive.
        log.crash();
        let recs = log.read_from(&obj, Lsn(1)).unwrap();
        assert_eq!(recs.len(), 2); // both were synced

        // Append another, don't sync, crash.
        log.append(&record(&obj, 3, vec![put("k3", "v3")])).unwrap();
        log.crash();
        let recs = log.read_from(&obj, Lsn(1)).unwrap();
        assert_eq!(recs.len(), 2); // only the synced two
        assert_eq!(log.tail(&obj).unwrap(), Lsn(2));
    }

    #[test]
    fn log_sync_failure_injection() {
        let mut log = MemLog::new();
        log.set_next_sync_fails();
        let r = log.sync();
        assert!(matches!(r, Err(StorageError::Io(_))));
        // Flag is cleared after one failure.
        assert!(log.sync().is_ok());
    }

    #[test]
    fn log_truncate() {
        let mut log = MemLog::new();
        let obj = oid("x");

        log.append(&record(&obj, 1, vec![put("a", "1")])).unwrap();
        log.append(&record(&obj, 2, vec![put("b", "2")])).unwrap();
        log.append(&record(&obj, 3, vec![put("c", "3")])).unwrap();
        log.sync().unwrap();

        log.truncate(&obj, Lsn(2)).unwrap();
        let recs = log.read_from(&obj, Lsn(1)).unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].lsn, Lsn(3));
    }

    #[test]
    fn log_objects() {
        let mut log = MemLog::new();
        let a = oid("a");
        let b = oid("b");

        log.append(&record(&a, 1, vec![])).unwrap();
        log.append(&record(&b, 1, vec![])).unwrap();

        let objs = log.objects().unwrap();
        assert_eq!(objs.len(), 2);
        assert_eq!(objs[0], a);
        assert_eq!(objs[1], b);
    }
}
