//! The file-based [`LogStore`](clifton_storage::LogStore) (M2 design S1, S4–S6).
//!
//! See `spec/log-format.md` for the on-disk format and recovery rules.
//! See `docs/design/m2-simulator.md` for the rewind and poisoning design (S4).

use std::collections::BTreeMap;

use clifton_storage::{LogRecord, LogStore, Lsn, ObjectId, StorageError};

use crate::fs::{Fs, FsError};
use crate::record;

/// Configuration for a [`FileLog`].
#[derive(Clone, Debug)]
pub struct FileLogConfig {
    /// The directory containing segment files.
    pub dir: String,
    /// Maximum size in bytes of a segment before it is rolled.
    pub segment_size: u64,
}

// ---------------------------------------------------------------------------
// Internal state for each segment
// ---------------------------------------------------------------------------

struct SegmentState {
    /// Path relative to the log directory, e.g. "00000000000000000001.seg".
    path: String,
    /// The file size (as reads see it) at the last successful fsync of this
    /// segment. Zero if the segment has never been part of a complete sync
    /// (user-requested or roll-internal).
    synced_len: u64,
    /// Whether there are appends since the last successful fsync of this
    /// segment.
    dirty: bool,
    /// Whether this segment was created since the last successful `sync_dir`.
    created_since_sync_dir: bool,
}

// ---------------------------------------------------------------------------
// Index entry for one stored record
// ---------------------------------------------------------------------------

struct IndexEntry {
    record: LogRecord,
    /// The `first_global_seq` of the segment this record lives in.
    seg_first: u64,
    /// Byte offset of the end of this record within the segment.
    end_offset: u64,
    /// Global sequence number assigned to this record.
    global_seq: u64,
}

// ---------------------------------------------------------------------------
// FileLog
// ---------------------------------------------------------------------------

/// The local, file-based log store.
pub struct FileLog<F: Fs> {
    fs: F,
    dir: String,
    segment_size: u64,
    poisoned: bool,

    /// The `first_global_seq` of the segment we are currently appending to.
    current_seg_first: u64,
    /// The path of the current segment (relative to `dir`).
    current_seg_path: String,
    /// Current size of the current segment as reads see it (cached).
    current_seg_size: u64,
    /// The next global sequence number to assign.
    next_global_seq: u64,

    /// Per-object index: LSN -> IndexEntry.  BTreeMap for deterministic iteration (rule 4).
    objects: BTreeMap<ObjectId, BTreeMap<Lsn, IndexEntry>>,

    /// All known segments, keyed by `first_global_seq`.
    segments: BTreeMap<u64, SegmentState>,

    /// The highest LSN truncated per object while this log is open, so that truncation never
    /// lowers `tail` (LogStore contract; review finding F2).
    truncated_upto: BTreeMap<ObjectId, Lsn>,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Construct the full path for a segment file.
fn seg_path(dir: &str, first_global_seq: u64) -> String {
    format!("{dir}/{first_global_seq:020}.seg")
}

/// Map [`FsError`] to [`StorageError::Io`] as specified by R9.
fn map_fs_error(e: FsError) -> StorageError {
    match e {
        FsError::NoSpace => StorageError::Io("no space left on device".into()),
        FsError::NotFound => StorageError::Io("not found".into()),
        FsError::AlreadyExists => StorageError::Io("already exists".into()),
        FsError::Io(m) => StorageError::Io(m),
    }
}

/// Unwrap an `Option` that must never be `None` by invariant, returning
/// `Corrupt` with a message if the invariant is violated.
fn must<T>(opt: Option<T>, invariant: &str) -> Result<T, StorageError> {
    opt.ok_or_else(|| StorageError::Corrupt(format!("invariant violated: {invariant}")))
}

// ---------------------------------------------------------------------------
// FileLog methods
// ---------------------------------------------------------------------------

impl<F: Fs> FileLog<F> {
    /// Opens (recovering per `spec/log-format.md` "Reading") or creates the
    /// log in `config.dir`.
    // R7
    pub fn open(mut fs: F, config: FileLogConfig) -> Result<Self, StorageError> {
        let dir = config.dir.clone();
        // Ensure trailing separator is not doubled; dir may or may not end with '/'.
        // We store it without trailing '/' internally and use `{dir}/` in paths.
        let dir = dir.strip_suffix('/').unwrap_or(&dir).to_string();

        let mut segments: BTreeMap<u64, SegmentState> = BTreeMap::new();
        let mut objects: BTreeMap<ObjectId, BTreeMap<Lsn, IndexEntry>> = BTreeMap::new();
        let mut next_global_seq: u64 = 1;

        let names = fs.list(&dir).map_err(map_fs_error)?;

        if names.is_empty() {
            // Fresh log: create segment 1.
            let first_seq: u64 = 1;
            let path = seg_path(&dir, first_seq);
            fs.create(&path).map_err(map_fs_error)?;
            fs.sync_dir(&dir).map_err(map_fs_error)?;

            segments.insert(
                first_seq,
                SegmentState {
                    path: path.clone(),
                    synced_len: 0,
                    dirty: false,
                    created_since_sync_dir: false,
                },
            );

            return Ok(FileLog {
                fs,
                dir,
                segment_size: config.segment_size,
                poisoned: false,
                current_seg_first: first_seq,
                current_seg_path: path,
                current_seg_size: 0,
                next_global_seq: 1,
                objects,
                segments,
                truncated_upto: BTreeMap::new(),
            });
        }

        // Recovery: iterate segments in sorted order.
        // names are file names (e.g. "00000000000000000001.seg"), sorted bytewise = numeric order.
        let seg_count = names.len();
        for (idx, name) in names.iter().enumerate() {
            let is_last = idx == seg_count - 1;

            // Parse the segment's first global seq from the name.
            let name_stem = name.strip_suffix(".seg").ok_or_else(|| {
                StorageError::Corrupt(format!("unexpected file in log dir: {name}"))
            })?;
            let seg_first: u64 = name_stem
                .parse()
                .map_err(|_| StorageError::Corrupt(format!("invalid segment name: {name}")))?;

            // R7: segment names must be in increasing order. A gap means old
            // segments were truncated away (R8), which is valid. Overlap is corrupt.
            if seg_first < next_global_seq {
                return Err(StorageError::Corrupt(format!(
                    "segment {}: first global seq {} < expected next {}",
                    name, seg_first, next_global_seq
                )));
            }
            // Jump to the segment's first global seq (handles gaps from truncation).
            next_global_seq = seg_first;

            let path = seg_path(&dir, seg_first);
            let data = fs.read(&path).map_err(map_fs_error)?;

            // R7: a non-last segment must not be empty.
            if data.is_empty() && !is_last {
                return Err(StorageError::Corrupt(format!(
                    "non-last segment {name} is empty"
                )));
            }

            let mut offset: usize = 0;
            let seg_data_len = data.len();

            if data.is_empty() && is_last {
                // Empty last segment: valid (nothing written yet in a rolled-to segment).
                segments.insert(
                    seg_first,
                    SegmentState {
                        path: path.clone(),
                        synced_len: 0,
                        dirty: false,
                        created_since_sync_dir: false,
                    },
                );
                // next_global_seq stays the same (no records decoded).
                continue;
            }

            loop {
                if offset >= seg_data_len {
                    break;
                }
                match record::decode(&data[offset..]) {
                    record::Decoded::Record {
                        record: rec,
                        epoch: _epoch,
                        len,
                    } => {
                        // R7: check LSN consecutiveness per object.
                        // The first LSN of an object may be > 1 if old segments
                        // were truncated away; accept any first LSN but then
                        // require +1 steps.
                        let obj_entry = objects.entry(rec.object.clone()).or_default();
                        if let Some((last_lsn, _)) = obj_entry.last_key_value() {
                            let expected_lsn = last_lsn.next();
                            if rec.lsn != expected_lsn {
                                return Err(StorageError::Corrupt(format!(
                                    "LSN out of order for {:?}: expected {}, got {}",
                                    rec.object, expected_lsn.0, rec.lsn.0
                                )));
                            }
                        }
                        // else: first record for this object — accept any LSN.

                        let end_offset = (offset + len) as u64;
                        obj_entry.insert(
                            rec.lsn,
                            IndexEntry {
                                record: rec,
                                seg_first,
                                end_offset,
                                global_seq: next_global_seq,
                            },
                        );
                        next_global_seq += 1;
                        offset += len;
                    }
                    record::Decoded::Incomplete => {
                        // R7 / S5: Incomplete at end of last segment -> torn tail.
                        // But also check: is this the last segment? Could be a truncated file.
                        if is_last && record::find_next_valid(&data, offset + 1).is_none() {
                            // Torn tail: truncate to offset.
                            fs.truncate(&path, offset as u64).map_err(map_fs_error)?;
                            fs.sync(&path).map_err(map_fs_error)?;
                            break;
                        } else {
                            return Err(StorageError::Corrupt(format!(
                                "incomplete record in segment {name} at offset {offset}"
                            )));
                        }
                    }
                    record::Decoded::Invalid => {
                        // R7 / S5: Invalid record.
                        if is_last && record::find_next_valid(&data, offset + 1).is_none() {
                            // Torn tail: truncate to offset.
                            fs.truncate(&path, offset as u64).map_err(map_fs_error)?;
                            fs.sync(&path).map_err(map_fs_error)?;
                            break;
                        } else {
                            return Err(StorageError::Corrupt(format!(
                                "invalid record in segment {name} at offset {offset}"
                            )));
                        }
                    }
                }
            }

            segments.insert(
                seg_first,
                SegmentState {
                    path,
                    // After recovery, the file's durable content is exactly what we read
                    // (we truncated the torn tail and synced if needed).
                    synced_len: fs.size(&seg_path(&dir, seg_first)).map_err(map_fs_error)?,
                    dirty: false,
                    created_since_sync_dir: false,
                },
            );
        }

        // Determine current segment: the one with the highest first_global_seq.
        // INVARIANT: segments is non-empty (we created at least one).
        let current_seg_first = *must(segments.keys().last(), "segments non-empty after recovery")?;
        let current_seg = must(segments.get(&current_seg_first), "current segment exists")?;
        let current_seg_path = current_seg.path.clone();
        let current_seg_size = fs.size(&current_seg_path).map_err(map_fs_error)?;

        Ok(FileLog {
            fs,
            dir,
            segment_size: config.segment_size,
            poisoned: false,
            current_seg_first,
            current_seg_path,
            current_seg_size,
            next_global_seq,
            objects,
            segments,
            truncated_upto: BTreeMap::new(),
        })
    }

    /// S4: after a failed sync or write, truncate to the last successful sync
    /// and clear the poison.
    // R6
    pub fn rewind(&mut self) -> Result<(), StorageError> {
        if !self.poisoned {
            return Ok(());
        }

        // R6: remove segments that were never part of a complete sync (synced_len == 0)
        // and are not the very first segment (segment 1 can have synced_len == 0 legitimately).
        let seg_keys: Vec<u64> = self.segments.keys().copied().collect();
        let mut to_delete: Vec<u64> = Vec::new();
        for &seg_first in &seg_keys {
            // INVARIANT: seg_first came from segments.keys().
            let seg = must(self.segments.get(&seg_first), "segment exists")?;
            if seg.synced_len == 0 && seg_first != 1 {
                to_delete.push(seg_first);
            }
        }

        for seg_first in to_delete {
            // INVARIANT: seg_first was in segments (we just checked above).
            let seg = must(self.segments.remove(&seg_first), "segment to delete exists")?;
            if let Err(e) = self.fs.remove(&seg.path) {
                return Err(map_fs_error(e)); // Stay poisoned.
            }
        }

        // R6: truncate each remaining segment to its synced_len.
        let seg_keys: Vec<u64> = self.segments.keys().copied().collect();
        for seg_first in seg_keys {
            // INVARIANT: seg_first came from segments.keys().
            let seg = must(self.segments.get(&seg_first), "segment exists")?;
            let path = seg.path.clone();
            let synced_len = seg.synced_len;
            if let Err(e) = self.fs.truncate(&path, synced_len) {
                return Err(map_fs_error(e));
            }
        }

        // Sync each remaining segment.
        let seg_keys: Vec<u64> = self.segments.keys().copied().collect();
        for seg_first in seg_keys {
            // INVARIANT: seg_first came from segments.keys().
            let seg = must(self.segments.get(&seg_first), "segment exists")?;
            let path = seg.path.clone();
            if let Err(e) = self.fs.sync(&path) {
                return Err(map_fs_error(e));
            }
            let seg = must(self.segments.get_mut(&seg_first), "segment exists")?;
            seg.dirty = false;
        }

        // Sync directory.
        if let Err(e) = self.fs.sync_dir(&self.dir) {
            return Err(map_fs_error(e));
        }

        // Clear created_since_sync_dir for all remaining segments.
        for seg in self.segments.values_mut() {
            seg.created_since_sync_dir = false;
        }

        // R6: drop index entries beyond the last good sync.
        // For each segment, entries with end_offset > synced_len are beyond the good sync.
        // Also entries in deleted segments are already handled (segments removed from map).
        let seg_synced: BTreeMap<u64, u64> = self
            .segments
            .iter()
            .map(|(k, v)| (*k, v.synced_len))
            .collect();

        for recs in self.objects.values_mut() {
            recs.retain(|_lsn, entry| {
                match seg_synced.get(&entry.seg_first) {
                    Some(&synced_len) => entry.end_offset <= synced_len,
                    None => false, // Segment was deleted.
                }
            });
        }

        // Remove empty object entries.
        self.objects.retain(|_id, recs| !recs.is_empty());

        // Recalculate next_global_seq.
        self.next_global_seq = self
            .objects
            .values()
            .flat_map(|recs| recs.values().map(|e| e.global_seq))
            .max()
            .map(|g| g + 1)
            .unwrap_or(1);

        // Update current segment tracking.
        // INVARIANT: at least one segment survives rewind.
        self.current_seg_first = *must(
            self.segments.keys().last(),
            "segments non-empty after rewind",
        )?;
        let cur_seg = must(
            self.segments.get(&self.current_seg_first),
            "current segment exists after rewind",
        )?;
        self.current_seg_path = cur_seg.path.clone();
        self.current_seg_size = self.fs.size(&self.current_seg_path).map_err(map_fs_error)?;

        // Update synced_len for remaining segments (they were just synced at their truncated size).
        for seg in self.segments.values_mut() {
            seg.synced_len = self.fs.size(&seg.path).map_err(map_fs_error)?;
        }

        // R6: clear poisoned.
        self.poisoned = false;

        Ok(())
    }

    /// Whether the log is poisoned (S4).
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// Borrow the filesystem (for inspection).
    pub fn fs(&self) -> &F {
        &self.fs
    }

    /// Mutable access to the filesystem, for the simulator (for example to change fault
    /// rates). Writing to the log's files through it breaks the log.
    pub fn fs_mut(&mut self) -> &mut F {
        &mut self.fs
    }

    /// Consume the log and return the filesystem.
    pub fn into_fs(self) -> F {
        self.fs
    }

    // ---- internal helpers ----

    /// Sync a single segment by path. Updates its synced_len and dirty flag on success.
    /// Returns the StorageError on failure (caller must poison).
    fn sync_segment(&mut self, seg_first: u64) -> Result<(), StorageError> {
        // INVARIANT: seg_first refers to an existing segment (caller ensures this).
        let seg = must(self.segments.get(&seg_first), "segment exists for sync")?;
        let path = seg.path.clone();
        self.fs.sync(&path).map_err(map_fs_error)?;
        let new_size = self.fs.size(&path).map_err(map_fs_error)?;
        let seg = must(self.segments.get_mut(&seg_first), "segment exists for sync")?;
        seg.synced_len = new_size;
        seg.dirty = false;
        Ok(())
    }

    /// Roll to a new segment. The current segment must already be synced (caller's responsibility).
    /// The new segment is named by `next_global_seq`.
    fn roll_segment(&mut self) -> Result<(), StorageError> {
        let new_first = self.next_global_seq;
        let new_path = seg_path(&self.dir, new_first);
        self.fs.create(&new_path).map_err(map_fs_error)?;

        self.segments.insert(
            new_first,
            SegmentState {
                path: new_path.clone(),
                synced_len: 0,
                dirty: false,
                created_since_sync_dir: true,
            },
        );

        self.current_seg_first = new_first;
        self.current_seg_path = new_path;
        self.current_seg_size = 0;

        Ok(())
    }
}

// ---------------------------------------------------------------------------
// LogStore implementation
// ---------------------------------------------------------------------------

impl<F: Fs> LogStore for FileLog<F> {
    /// Buffers `record`. Not durable until a later `sync` succeeds.
    // R2, R3, R5
    fn append(&mut self, record: &LogRecord) -> Result<(), StorageError> {
        // R3: if poisoned, refuse.
        if self.poisoned {
            return Err(StorageError::Io("log poisoned".into()));
        }

        // R2: check LSN ordering before writing.
        let tail = self.tail(&record.object)?;
        // LogStore contract: with no known tail (reopened after truncation, or a new object),
        // any LSN >= 1 is accepted; recover checks continuity against the engine.
        let expected = if tail == Lsn::ZERO && record.lsn >= Lsn(1) {
            record.lsn
        } else {
            tail.next()
        };
        if record.lsn != expected {
            return Err(StorageError::OutOfOrder {
                expected,
                got: record.lsn,
            });
        }

        // Encode the record.
        let mut buf = Vec::new();
        record::encode(record, 0, &mut buf).map_err(|e| {
            // Encoding errors are not I/O errors; map to a descriptive message.
            StorageError::Io(format!("encode error: {e}"))
        })?;

        // R5: segment roll check BEFORE append.
        if self.current_seg_size >= self.segment_size {
            // R5: first a FULL sync (R4: data of every dirty segment and the directory).
            // Syncing only the current segment's data is not enough: the name of a segment
            // created by an earlier roll may not be durable yet, so two rolls without a
            // directory sync could lose a middle segment while keeping a later one, a gap in
            // the log (review finding F1, caught by prop_power_loss_keeps_a_prefix_...).
            if let Err(e) = LogStore::sync(self) {
                self.poisoned = true;
                return Err(e);
            }
            // Create next segment.
            if let Err(e) = self.roll_segment() {
                self.poisoned = true;
                return Err(e);
            }
        }

        // Append to current segment.
        let append_path = self.current_seg_path.clone();
        if let Err(e) = self.fs.append(&append_path, &buf) {
            // R3: any Fs error poisons.
            self.poisoned = true;
            return Err(map_fs_error(e));
        }

        // Update tracking.
        self.current_seg_size += buf.len() as u64;
        let end_offset = self.current_seg_size;
        let global_seq = self.next_global_seq;
        self.next_global_seq += 1;

        // Mark current segment dirty.
        if let Some(seg) = self.segments.get_mut(&self.current_seg_first) {
            seg.dirty = true;
        }

        // Add to index.
        let obj_entry = self.objects.entry(record.object.clone()).or_default();
        obj_entry.insert(
            record.lsn,
            IndexEntry {
                record: record.clone(),
                seg_first: self.current_seg_first,
                end_offset,
                global_seq,
            },
        );

        Ok(())
    }

    /// Makes every record appended so far durable.
    // R3, R4
    fn sync(&mut self) -> Result<(), StorageError> {
        // R3: if poisoned, refuse.
        if self.poisoned {
            return Err(StorageError::Io("log poisoned".into()));
        }

        // R4: sync every segment with unsynced data, oldest first.
        let seg_keys: Vec<u64> = self.segments.keys().copied().collect();
        for seg_first in seg_keys {
            if self.segments.get(&seg_first).is_some_and(|s| s.dirty) {
                if let Err(e) = self.sync_segment(seg_first) {
                    // R3: sync failure poisons.
                    self.poisoned = true;
                    return Err(e);
                }
            }
        }

        // R4: sync_dir if any segment was created since the last successful sync.
        let need_sync_dir = self.segments.values().any(|s| s.created_since_sync_dir);
        if need_sync_dir {
            if let Err(e) = self.fs.sync_dir(&self.dir) {
                // R3: sync_dir failure poisons.
                self.poisoned = true;
                return Err(map_fs_error(e));
            }
            // Clear created_since_sync_dir on all segments.
            for seg in self.segments.values_mut() {
                seg.created_since_sync_dir = false;
            }
        }

        Ok(())
    }

    fn read_from(&self, object: &ObjectId, from: Lsn) -> Result<Vec<LogRecord>, StorageError> {
        let Some(recs) = self.objects.get(object) else {
            return Ok(Vec::new());
        };
        Ok(recs
            .range(from..)
            .map(|(_lsn, entry)| entry.record.clone())
            .collect())
    }

    fn tail(&self, object: &ObjectId) -> Result<Lsn, StorageError> {
        let stored = self
            .objects
            .get(object)
            .and_then(|recs| recs.last_key_value().map(|(lsn, _)| *lsn))
            .unwrap_or(Lsn::ZERO);
        let truncated = self
            .truncated_upto
            .get(object)
            .copied()
            .unwrap_or(Lsn::ZERO);
        Ok(stored.max(truncated))
    }

    fn objects(&self) -> Result<Vec<ObjectId>, StorageError> {
        Ok(self.objects.keys().cloned().collect())
    }

    /// Allows the store to delete records of `object` with `lsn <= upto`.
    // R8
    fn truncate(&mut self, object: &ObjectId, upto: Lsn) -> Result<(), StorageError> {
        // R8: forget index entries of that object with lsn <= upto, but remember the highest
        // one so that `tail` does not go down (F2).
        let tail = self.tail(object)?;
        if let Some(recs) = self.objects.get_mut(object) {
            recs.retain(|&lsn, _| lsn > upto);
            if recs.is_empty() {
                self.objects.remove(object);
            }
        }
        let floor = upto.min(tail);
        let entry = self
            .truncated_upto
            .entry(object.clone())
            .or_insert(Lsn::ZERO);
        *entry = (*entry).max(floor);

        // R8: find segments that are not the current one and all of whose
        // records are forgotten (no IndexEntry references them).
        let mut seg_has_refs: BTreeMap<u64, bool> = BTreeMap::new();
        for seg_first in self.segments.keys() {
            seg_has_refs.insert(*seg_first, false);
        }
        for recs in self.objects.values() {
            for entry in recs.values() {
                if let Some(has) = seg_has_refs.get_mut(&entry.seg_first) {
                    *has = true;
                }
            }
        }

        let mut to_remove: Vec<u64> = Vec::new();
        for (&seg_first, &has_refs) in &seg_has_refs {
            if !has_refs && seg_first != self.current_seg_first {
                to_remove.push(seg_first);
            }
        }

        let removed_count = to_remove.len();
        for seg_first in &to_remove {
            // INVARIANT: seg_first is in to_remove, which came from segments.keys().
            let seg = must(self.segments.remove(seg_first), "segment to delete exists")?;
            if let Err(e) = self.fs.remove(&seg.path) {
                // R8: errors poison.
                self.poisoned = true;
                return Err(map_fs_error(e));
            }
        }

        if removed_count > 0 {
            if let Err(e) = self.fs.sync_dir(&self.dir) {
                // R8: errors poison.
                self.poisoned = true;
                return Err(map_fs_error(e));
            }
        }

        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Removed: the old poison helper function (unused).
// ---------------------------------------------------------------------------
