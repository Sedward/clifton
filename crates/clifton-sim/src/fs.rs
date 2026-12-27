//! `SimFs`: the simulated disk (M2 design S2, S3). Written by the maintainer (Q4): this is the
//! fault model, so it is closer to a checker than to code under test.
//!
//! Each file has **durable** bytes (what survives a power loss) and **cached** bytes (what reads
//! return), plus the list of **pending** writes between them. Each directory has durable entries
//! (`durable_names`); the cached entries are the files whose `exists` flag is set.
//!
//! | Operation            | Effect                                                         |
//! |----------------------|----------------------------------------------------------------|
//! | `append`, `truncate` | cached bytes change; the write is recorded as pending          |
//! | `sync(file)`         | pending writes reach the durable bytes, or fsyncgate (S3)      |
//! | `create`, `remove`   | cached entries change                                          |
//! | `sync_dir(dir)`      | cached entries of `dir` become durable                         |
//! | [`SimFs::power_loss`] | cached state := durable state + what the crash model keeps    |
//! | process restart      | nothing: the cache belongs to the kernel                       |
//!
//! Crash model (Q1): per file, a **prefix** of the pending writes survives; the last surviving
//! append may be **torn** at a 512-byte sector boundary, leaving either a shorter file or zeros
//! after the tear. A write inside one sector is atomic.
//!
//! Simplification: a file name that is removed and created again before `sync_dir` is treated
//! as the same file. The log never reuses names.

use std::collections::{BTreeMap, BTreeSet};

use clifton_log_file::fs::{Fs, FsError, parent};

use crate::rng::{Ppm, SimRng};

/// Sector size: the unit a write can tear at.
pub const SECTOR: u64 = 512;

/// How often each fault fires. All `NEVER` by default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FsFaults {
    /// A `sync` fails with `EIO` and behaves like fsyncgate (S3).
    pub sync_error: Ppm,
    /// An `append` fails with `EIO`; nothing is written.
    pub append_error: Ppm,
    /// An `append` fails with `ENOSPC`; nothing is written.
    pub no_space: Ppm,
    /// On power loss, the last surviving pending append of a file is torn.
    pub torn_write: Ppm,
    /// On power loss, a file whose creation was not made durable by `sync_dir` vanishes.
    /// (Otherwise its entry happens to have reached the disk.)
    pub lose_unsynced_create: Ppm,
    /// On power loss, a removal that was not made durable by `sync_dir` is undone.
    pub undo_unsynced_remove: Ppm,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Pending {
    Append { offset: u64, data: Vec<u8> },
    Truncate { len: u64 },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SimFile {
    /// Whether the name exists as reads see it.
    exists: bool,
    cached: Vec<u8>,
    durable: Vec<u8>,
    pending: Vec<Pending>,
}

/// Counters, for tests and for reporting what a simulation exercised.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FsStats {
    /// Successful syncs.
    pub syncs: u64,
    /// Failed syncs (fsyncgate).
    pub sync_errors: u64,
    /// Failed appends (`EIO` or `ENOSPC`).
    pub append_errors: u64,
    /// Power losses.
    pub power_losses: u64,
    /// Torn writes left by power losses.
    pub torn_writes: u64,
}

/// The simulated disk. `Clone` gives an independent copy (used for shadow crashes, S11).
#[derive(Clone, Debug)]
pub struct SimFs {
    files: BTreeMap<String, SimFile>,
    durable_names: BTreeSet<String>,
    rng: SimRng,
    faults: FsFaults,
    stats: FsStats,
    /// The next this-many syncs fail, regardless of `faults` (for targeted tests).
    fail_syncs: u32,
}

fn len_of(buf: &[u8]) -> u64 {
    // usize -> u64 never truncates on supported targets (64-bit and 32-bit).
    buf.len() as u64
}

fn to_usize(x: u64) -> usize {
    // Simulated files live in memory, so their sizes fit in usize.
    usize::try_from(x).unwrap_or(usize::MAX)
}

fn apply(buf: &mut Vec<u8>, w: &Pending) {
    match w {
        Pending::Append { offset, data } => {
            let start = to_usize(*offset);
            let end = start + data.len();
            if buf.len() < end {
                // A write past the end leaves zeros before it (a hole), as on a real disk.
                buf.resize(end, 0);
            }
            buf[start..end].copy_from_slice(data);
        }
        Pending::Truncate { len } => buf.resize(to_usize(*len), 0),
    }
}

impl SimFs {
    /// An empty disk. `rng` should be a fork of the simulation's generator.
    pub fn new(rng: SimRng, faults: FsFaults) -> Self {
        SimFs {
            files: BTreeMap::new(),
            durable_names: BTreeSet::new(),
            rng,
            faults,
            stats: FsStats::default(),
            fail_syncs: 0,
        }
    }

    /// Makes the next `n` calls to `sync` fail (fsyncgate, S3), whatever the fault rates.
    pub fn fail_next_syncs(&mut self, n: u32) {
        self.fail_syncs = n;
    }

    /// Replaces the fault rates (for example: faults off during the quiet phase, G7).
    pub fn set_faults(&mut self, faults: FsFaults) {
        self.faults = faults;
    }

    /// What has happened so far.
    pub fn stats(&self) -> &FsStats {
        &self.stats
    }

    /// The durable bytes of `path`, if its name is durable. What a power loss would keep at
    /// least. For checkers.
    pub fn durable(&self, path: &str) -> Option<&[u8]> {
        if !self.durable_names.contains(path) {
            return None;
        }
        self.files.get(path).map(|f| f.durable.as_slice())
    }

    /// Flips one bit of `path` at `offset`, in both the durable and the cached bytes (latent
    /// corruption on the medium, A3). Returns whether anything was flipped.
    pub fn flip_bit(&mut self, path: &str, offset: u64, bit: u8) -> bool {
        let Some(f) = self.files.get_mut(path) else {
            return false;
        };
        let i = to_usize(offset);
        let mask = 1u8 << (bit % 8);
        let mut flipped = false;
        if let Some(b) = f.durable.get_mut(i) {
            *b ^= mask;
            flipped = true;
        }
        if let Some(b) = f.cached.get_mut(i) {
            *b ^= mask;
            flipped = true;
        }
        flipped
    }

    /// A power loss: every file is rebuilt from its durable state plus a prefix of its pending
    /// writes (S2, Q1), and unsynced directory changes may be lost.
    pub fn power_loss(&mut self) {
        self.stats.power_losses += 1;
        let paths: Vec<String> = self.files.keys().cloned().collect();
        let mut gone = Vec::new();
        for path in paths {
            let durable_name = self.durable_names.contains(&path);
            let Some(file) = self.files.get(&path) else {
                continue;
            };
            let exists = file.exists;
            let survives = match (exists, durable_name) {
                (true, true) => true,
                (true, false) => !self.rng.chance(self.faults.lose_unsynced_create),
                (false, true) => self.rng.chance(self.faults.undo_unsynced_remove),
                (false, false) => false,
            };
            if !survives {
                gone.push(path);
                continue;
            }
            let content = if exists {
                self.crash_content(&path)
            } else {
                // A removal that did not reach the disk: the old durable content comes back.
                self.files
                    .get(&path)
                    .map(|f| f.durable.clone())
                    .unwrap_or_default()
            };
            if let Some(f) = self.files.get_mut(&path) {
                f.exists = true;
                f.durable = content.clone();
                f.cached = content;
                f.pending.clear();
            }
            self.durable_names.insert(path);
        }
        for path in gone {
            self.files.remove(&path);
            self.durable_names.remove(&path);
        }
    }

    /// Durable bytes plus a random prefix of the pending writes, the last append possibly torn.
    fn crash_content(&mut self, path: &str) -> Vec<u8> {
        let Some(f) = self.files.get(path) else {
            return Vec::new();
        };
        let (mut buf, pending) = (f.durable.clone(), f.pending.clone());
        let kept = to_usize(self.rng.below(len_of_pending(&pending) + 1));
        self.apply_prefix(&mut buf, &pending[..kept]);
        buf
    }

    /// Applies `writes` to `buf`; the last one, if it is an append, may be torn.
    fn apply_prefix(&mut self, buf: &mut Vec<u8>, writes: &[Pending]) {
        let Some((last, rest)) = writes.split_last() else {
            return;
        };
        for w in rest {
            apply(buf, w);
        }
        match last {
            Pending::Append { offset, data } if self.rng.chance(self.faults.torn_write) => {
                // Sector boundaries strictly inside the write.
                let end = offset + len_of(data);
                let first = (offset / SECTOR + 1) * SECTOR;
                let boundaries: Vec<u64> = (first..end).step_by(to_usize(SECTOR)).collect();
                let Some(&tear) = self.rng.pick(&boundaries) else {
                    apply(buf, last); // within one sector: atomic
                    return;
                };
                self.stats.torn_writes += 1;
                let keep = to_usize(tear - offset);
                apply(
                    buf,
                    &Pending::Append {
                        offset: *offset,
                        data: data[..keep].to_vec(),
                    },
                );
                if self.rng.chance(Ppm::percent(50)) {
                    // The size reached the disk but the data after the tear did not.
                    let new_len = to_usize(end).max(buf.len());
                    buf.resize(new_len, 0);
                }
            }
            w => apply(buf, w),
        }
    }

    fn file_mut(&mut self, path: &str) -> Result<&mut SimFile, FsError> {
        match self.files.get_mut(path) {
            Some(f) if f.exists => Ok(f),
            _ => Err(FsError::NotFound),
        }
    }
}

fn len_of_pending(p: &[Pending]) -> u64 {
    p.len() as u64
}

impl Fs for SimFs {
    fn create(&mut self, path: &str) -> Result<(), FsError> {
        match self.files.get_mut(path) {
            Some(f) if f.exists => Err(FsError::AlreadyExists),
            Some(f) => {
                // A removed file whose removal is not durable yet (see the module note).
                f.exists = true;
                f.cached.clear();
                f.pending.push(Pending::Truncate { len: 0 });
                Ok(())
            }
            None => {
                self.files.insert(
                    path.to_string(),
                    SimFile {
                        exists: true,
                        ..SimFile::default()
                    },
                );
                Ok(())
            }
        }
    }

    fn exists(&mut self, path: &str) -> bool {
        self.files.get(path).is_some_and(|f| f.exists)
    }

    fn append(&mut self, path: &str, data: &[u8]) -> Result<(), FsError> {
        self.file_mut(path)?;
        if self.rng.chance(self.faults.append_error) {
            self.stats.append_errors += 1;
            return Err(FsError::Io("injected append error".into()));
        }
        if self.rng.chance(self.faults.no_space) {
            self.stats.append_errors += 1;
            return Err(FsError::NoSpace);
        }
        let f = self.file_mut(path)?;
        let w = Pending::Append {
            offset: len_of(&f.cached),
            data: data.to_vec(),
        };
        apply(&mut f.cached, &w);
        f.pending.push(w);
        Ok(())
    }

    fn read(&mut self, path: &str) -> Result<Vec<u8>, FsError> {
        Ok(self.file_mut(path)?.cached.clone())
    }

    fn size(&mut self, path: &str) -> Result<u64, FsError> {
        Ok(len_of(&self.file_mut(path)?.cached))
    }

    fn truncate(&mut self, path: &str, len: u64) -> Result<(), FsError> {
        let f = self.file_mut(path)?;
        let w = Pending::Truncate { len };
        apply(&mut f.cached, &w);
        f.pending.push(w);
        Ok(())
    }

    fn sync(&mut self, path: &str) -> Result<(), FsError> {
        self.file_mut(path)?;
        let forced = self.fail_syncs > 0;
        if forced {
            self.fail_syncs -= 1;
        }
        if forced || self.rng.chance(self.faults.sync_error) {
            // fsyncgate (S3): a prefix reaches the disk, the rest stays only in the cache, and
            // all of it is marked clean, so the next sync succeeds without it.
            self.stats.sync_errors += 1;
            let pending = std::mem::take(&mut self.file_mut(path)?.pending);
            let mut durable = std::mem::take(&mut self.file_mut(path)?.durable);
            let kept = to_usize(self.rng.below(len_of_pending(&pending) + 1));
            self.apply_prefix(&mut durable, &pending[..kept]);
            self.file_mut(path)?.durable = durable;
            return Err(FsError::Io("injected sync error".into()));
        }
        let f = self.file_mut(path)?;
        for w in std::mem::take(&mut f.pending) {
            apply(&mut f.durable, &w);
        }
        self.stats.syncs += 1;
        Ok(())
    }

    fn sync_dir(&mut self, dir: &str) -> Result<(), FsError> {
        let in_dir: Vec<(String, bool)> = self
            .files
            .iter()
            .filter(|(p, _)| parent(p) == dir)
            .map(|(p, f)| (p.clone(), f.exists))
            .collect();
        for (path, exists) in in_dir {
            if exists {
                self.durable_names.insert(path);
            } else {
                // The removal is durable: the data is unreachable now.
                self.durable_names.remove(&path);
                self.files.remove(&path);
            }
        }
        Ok(())
    }

    fn list(&mut self, dir: &str) -> Result<Vec<String>, FsError> {
        Ok(self
            .files
            .iter()
            .filter(|(p, f)| f.exists && parent(p) == dir)
            .map(|(p, _)| clifton_log_file::fs::file_name(p).to_string())
            .collect())
    }

    fn remove(&mut self, path: &str) -> Result<(), FsError> {
        let f = self.file_mut(path)?;
        f.exists = false;
        f.cached.clear();
        f.pending.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fs(faults: FsFaults) -> SimFs {
        SimFs::new(SimRng::new(1), faults)
    }

    fn durable_file(f: &mut SimFs, path: &str, data: &[u8]) {
        f.create(path).unwrap();
        f.sync_dir(parent(path)).unwrap();
        f.append(path, data).unwrap();
        f.sync(path).unwrap();
    }

    #[test]
    fn s2_synced_data_survives_power_loss() {
        let mut f = fs(FsFaults::default());
        durable_file(&mut f, "log/a", b"hello");
        f.power_loss();
        assert_eq!(f.read("log/a").unwrap(), b"hello");
    }

    #[test]
    fn s2_reads_see_unsynced_data_until_power_loss() {
        // Over many seeds, a power loss keeps each possible prefix, and never more.
        let mut outcomes = BTreeSet::new();
        for seed in 0..200 {
            let mut f = SimFs::new(SimRng::new(seed), FsFaults::default());
            durable_file(&mut f, "a", b"0");
            f.append("a", b"1").unwrap();
            f.append("a", b"2").unwrap();
            assert_eq!(f.read("a").unwrap(), b"012");
            f.power_loss();
            outcomes.insert(f.read("a").unwrap());
        }
        let want: BTreeSet<Vec<u8>> = [b"0".to_vec(), b"01".to_vec(), b"012".to_vec()].into();
        assert_eq!(outcomes, want, "exactly the prefixes, never a hole (Q1)");
    }

    #[test]
    fn s2_process_restart_keeps_the_cache() {
        // There is no restart operation on purpose: the cache survives a process exit. A new
        // process simply keeps using the same SimFs and sees unsynced data.
        let mut f = fs(FsFaults::default());
        durable_file(&mut f, "a", b"0");
        f.append("a", b"1").unwrap();
        assert_eq!(f.read("a").unwrap(), b"01");
    }

    #[test]
    fn s2_unsynced_create_may_vanish_and_synced_create_stays() {
        let faults = FsFaults {
            lose_unsynced_create: Ppm::ALWAYS,
            ..FsFaults::default()
        };
        let mut f = fs(faults);
        f.create("log/new").unwrap();
        f.append("log/new", b"x").unwrap();
        f.sync("log/new").unwrap(); // data durable, name not
        durable_file(&mut f, "log/old", b"y");
        // durable_file synced the directory, which made log/new's name durable too.
        f.create("log/newer").unwrap();
        f.sync("log/newer").unwrap();
        f.power_loss();
        assert!(f.exists("log/new"));
        assert!(f.exists("log/old"));
        assert!(
            !f.exists("log/newer"),
            "creation never reached the directory"
        );
    }

    #[test]
    fn s2_unsynced_remove_may_come_back() {
        let faults = FsFaults {
            undo_unsynced_remove: Ppm::ALWAYS,
            ..FsFaults::default()
        };
        let mut f = fs(faults);
        durable_file(&mut f, "a", b"data");
        f.remove("a").unwrap();
        assert!(!f.exists("a"));
        f.power_loss();
        assert_eq!(f.read("a").unwrap(), b"data");

        f.remove("a").unwrap();
        f.sync_dir("").unwrap();
        f.power_loss();
        assert!(!f.exists("a"), "a durable removal stays");
    }

    #[test]
    fn s2_torn_write_tears_at_a_sector_boundary() {
        let faults = FsFaults {
            torn_write: Ppm::ALWAYS,
            ..FsFaults::default()
        };
        let data: Vec<u8> = (0..3 * SECTOR).map(|i| (i % 251) as u8 + 1).collect();
        let mut lens = BTreeSet::new();
        for seed in 0..200 {
            let mut f = SimFs::new(SimRng::new(seed), faults.clone());
            durable_file(&mut f, "a", b"");
            f.append("a", &data).unwrap();
            f.power_loss();
            let got = f.read("a").unwrap();
            // Whatever survived: a prefix of the data, then possibly zeros, never other bytes.
            let real = got.iter().take_while(|b| **b != 0).count();
            assert_eq!(&got[..real], &data[..real]);
            assert!(got[real..].iter().all(|b| *b == 0));
            assert!(real == 0 || real as u64 % SECTOR == 0 || real == data.len());
            lens.insert((real, got.len()));
        }
        assert!(lens.iter().any(|(r, _)| *r == 512), "tears happen");
        assert!(lens.iter().any(|(r, l)| r < l), "zeros after a tear happen");
    }

    #[test]
    fn s2_small_write_never_tears() {
        let faults = FsFaults {
            torn_write: Ppm::ALWAYS,
            ..FsFaults::default()
        };
        for seed in 0..100 {
            let mut f = SimFs::new(SimRng::new(seed), faults.clone());
            durable_file(&mut f, "a", b"");
            f.append("a", b"0123456789").unwrap();
            f.power_loss();
            let got = f.read("a").unwrap();
            assert!(got.is_empty() || got == b"0123456789");
        }
    }

    #[test]
    fn s3_fsyncgate_next_sync_lies() {
        let mut lost = false;
        for seed in 0..100 {
            let mut f = SimFs::new(SimRng::new(seed), FsFaults::default());
            durable_file(&mut f, "a", b"0");
            f.append("a", b"1").unwrap();
            f.set_faults(FsFaults {
                sync_error: Ppm::ALWAYS,
                ..FsFaults::default()
            });
            assert!(f.sync("a").is_err());
            f.set_faults(FsFaults::default());
            assert_eq!(
                f.read("a").unwrap(),
                b"01",
                "the cache still shows the data"
            );
            assert!(f.sync("a").is_ok(), "the retried sync succeeds");
            f.power_loss();
            let got = f.read("a").unwrap();
            assert!(got == b"0" || got == b"01");
            lost |= got == b"0";
        }
        assert!(lost, "after fsyncgate, 'synced' data can be lost");
    }

    #[test]
    fn s3_fsyncgate_then_append_leaves_a_hole() {
        // The S4 scenario: keep appending after a failed sync, sync successfully, lose power.
        let mut hole = false;
        for seed in 0..100 {
            let mut f = SimFs::new(SimRng::new(seed), FsFaults::default());
            durable_file(&mut f, "a", b"0");
            f.append("a", b"1").unwrap();
            f.set_faults(FsFaults {
                sync_error: Ppm::ALWAYS,
                ..FsFaults::default()
            });
            let _ = f.sync("a");
            f.set_faults(FsFaults::default());
            f.append("a", b"2").unwrap();
            f.sync("a").unwrap();
            f.power_loss();
            let got = f.read("a").unwrap();
            assert!(got == b"012" || got == b"0\x002", "got {got:?}");
            hole |= got == b"0\x002";
        }
        assert!(hole, "a hole followed by synced data");
    }

    #[test]
    fn s3_truncate_and_sync_rewinds_after_fsyncgate() {
        // The S4 fix: after a failed sync, truncate to the last good length and sync.
        for seed in 0..100 {
            let mut f = SimFs::new(SimRng::new(seed), FsFaults::default());
            durable_file(&mut f, "a", b"0");
            f.append("a", b"1").unwrap();
            f.set_faults(FsFaults {
                sync_error: Ppm::ALWAYS,
                ..FsFaults::default()
            });
            let _ = f.sync("a");
            f.set_faults(FsFaults::default());
            f.truncate("a", 1).unwrap();
            f.sync("a").unwrap();
            f.append("a", b"2").unwrap();
            f.sync("a").unwrap();
            f.power_loss();
            assert_eq!(f.read("a").unwrap(), b"02");
        }
    }

    #[test]
    fn append_errors_write_nothing() {
        let faults = FsFaults {
            append_error: Ppm::percent(50),
            no_space: Ppm::percent(50),
            ..FsFaults::default()
        };
        let mut f = fs(faults);
        f.create("a").unwrap();
        let mut expected = Vec::new();
        for i in 0..50u8 {
            match f.append("a", &[i]) {
                Ok(()) => expected.push(i),
                Err(e) => assert!(matches!(e, FsError::NoSpace | FsError::Io(_))),
            }
        }
        assert_eq!(f.read("a").unwrap(), expected);
        assert!(f.stats().append_errors > 0);
    }

    #[test]
    fn list_is_sorted_and_per_directory() {
        let mut f = fs(FsFaults::default());
        for p in ["log/b", "log/a", "other/c", "top"] {
            f.create(p).unwrap();
        }
        assert_eq!(f.list("log").unwrap(), vec!["a", "b"]);
        assert_eq!(f.list("").unwrap(), vec!["top"]);
        f.remove("log/a").unwrap();
        assert_eq!(f.list("log").unwrap(), vec!["b"]);
    }

    #[test]
    fn flip_bit_changes_durable_and_cached() {
        let mut f = fs(FsFaults::default());
        durable_file(&mut f, "a", b"\x00\x00");
        assert!(f.flip_bit("a", 1, 0));
        assert_eq!(f.read("a").unwrap(), b"\x00\x01");
        assert_eq!(f.durable("a").unwrap(), b"\x00\x01");
        assert!(!f.flip_bit("a", 9, 0));
    }

    #[test]
    fn clone_is_independent_for_shadow_crashes() {
        let mut f = fs(FsFaults::default());
        durable_file(&mut f, "a", b"0");
        f.append("a", b"1").unwrap();
        let mut shadow = f.clone();
        shadow.power_loss();
        assert_eq!(f.read("a").unwrap(), b"01", "the original is untouched");
    }
}
