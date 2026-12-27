//! Integration tests for `FileLog` on `SimFs`.

use std::collections::BTreeMap;

use clifton_log_file::{FileLog, FileLogConfig, Fs};
use clifton_sim::{FsFaults, Ppm, SimFs, SimRng};
use clifton_storage::{Batch, LogRecord, LogStore, Lsn, ObjectId, Op, StorageError};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn config(dir: &str, segment_size: u64) -> FileLogConfig {
    FileLogConfig {
        dir: dir.to_string(),
        segment_size,
    }
}

fn log_record(object: &ObjectId, lsn: u64, ops: Vec<Op>) -> LogRecord {
    LogRecord {
        object: object.clone(),
        lsn: Lsn(lsn),
        batch: Batch { ops },
    }
}

fn put_op(key: &[u8], value: &[u8]) -> Op {
    Op::Put {
        key: key.to_vec(),
        value: value.to_vec(),
    }
}

fn obj(class: &str, key: &[u8]) -> ObjectId {
    ObjectId::new(class, key)
}

// ---------------------------------------------------------------------------
// contract: append / tail / read_from / objects; OutOfOrder
// ---------------------------------------------------------------------------

#[test]
fn contract_basic_operations() {
    let fs = SimFs::new(SimRng::new(1), FsFaults::default());
    let mut log: FileLog<SimFs> = FileLog::open(fs, config("log", 64 * 1024)).unwrap();

    let a = obj("counter", b"a");
    let b = obj("counter", b"b");

    log.append(&log_record(&a, 1, vec![put_op(b"x", b"val1")]))
        .unwrap();
    log.append(&log_record(&b, 1, vec![put_op(b"y", b"val2")]))
        .unwrap();
    log.append(&log_record(&a, 2, vec![put_op(b"z", b"val3")]))
        .unwrap();

    assert_eq!(log.tail(&a).unwrap(), Lsn(2));
    assert_eq!(log.tail(&b).unwrap(), Lsn(1));
    assert_eq!(log.tail(&obj("counter", b"c")).unwrap(), Lsn::ZERO);

    assert_eq!(log.read_from(&a, Lsn(1)).unwrap().len(), 2);
    assert_eq!(log.read_from(&a, Lsn(2)).unwrap().len(), 1);
    assert_eq!(log.read_from(&a, Lsn(3)).unwrap().len(), 0);
    assert_eq!(log.read_from(&b, Lsn(1)).unwrap().len(), 1);

    let objs = log.objects().unwrap();
    assert_eq!(objs, vec![a.clone(), b.clone()]);

    log.sync().unwrap();
    assert_eq!(log.tail(&a).unwrap(), Lsn(2));
    assert_eq!(log.read_from(&a, Lsn(1)).unwrap().len(), 2);
}

#[test]
fn contract_out_of_order_gap_rejected_nothing_written() {
    let fs = SimFs::new(SimRng::new(1), FsFaults::default());
    let mut log: FileLog<SimFs> = FileLog::open(fs, config("log", 64 * 1024)).unwrap();
    let a = obj("counter", b"a");

    log.append(&log_record(&a, 1, vec![put_op(b"x", b"v1")]))
        .unwrap();
    let err = log
        .append(&log_record(&a, 3, vec![put_op(b"x", b"v2")]))
        .unwrap_err();
    assert!(matches!(err, StorageError::OutOfOrder { expected, got }
        if expected == Lsn(2) && got == Lsn(3)));
    assert_eq!(log.tail(&a).unwrap(), Lsn(1));
}

#[test]
fn contract_out_of_order_duplicate_rejected_nothing_written() {
    let fs = SimFs::new(SimRng::new(1), FsFaults::default());
    let mut log: FileLog<SimFs> = FileLog::open(fs, config("log", 64 * 1024)).unwrap();
    let a = obj("counter", b"a");

    log.append(&log_record(&a, 1, vec![put_op(b"x", b"v1")]))
        .unwrap();
    let err = log
        .append(&log_record(&a, 1, vec![put_op(b"x", b"v2")]))
        .unwrap_err();
    assert!(matches!(err, StorageError::OutOfOrder { expected, got }
        if expected == Lsn(2) && got == Lsn(1)));
    assert_eq!(log.tail(&a).unwrap(), Lsn(1));
}

// ---------------------------------------------------------------------------
// prop_power_loss_keeps_a_prefix_with_everything_synced
// ---------------------------------------------------------------------------

#[test]
fn prop_power_loss_keeps_a_prefix_with_everything_synced() {
    // Per-object model: all records successfully appended (trimmed after each
    // reopen to match what survived). After each crash+reopen, recovered records
    // must be a prefix of the full model and contain every synced record.
    for seed in 0u64..50 {
        let rng = SimRng::new(seed);
        let faults = FsFaults {
            torn_write: Ppm::percent(30),
            lose_unsynced_create: Ppm::percent(30),
            ..FsFaults::default()
        };
        let fs = SimFs::new(rng, faults);
        let segment_size: u64 = 256;
        let mut log: FileLog<SimFs> = FileLog::open(fs, config("log", segment_size)).unwrap();

        let a = obj("counter", b"a");
        let b = obj("counter", b"b");
        let c = obj("counter", b"c");
        let objects = [a.clone(), b.clone(), c.clone()];

        let mut model: BTreeMap<ObjectId, Vec<LogRecord>> = BTreeMap::new();
        let mut synced: BTreeMap<ObjectId, usize> = BTreeMap::new();
        for obj in &objects {
            model.insert(obj.clone(), Vec::new());
            synced.insert(obj.clone(), 0);
        }

        let mut reopen_count = 0u32;
        let max_reopens: u32 = 5;
        let mut action_seed = seed;

        loop {
            action_seed = action_seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1);
            let action = (action_seed >> 32) % 10;

            match action {
                0..=6 => {
                    let obj_idx = ((action_seed >> 16) % 3) as usize;
                    let obj = &objects[obj_idx];
                    let next_lsn = log.tail(obj).unwrap().next();
                    let record =
                        log_record(obj, next_lsn.0, vec![put_op(b"k", &[next_lsn.0 as u8])]);
                    match log.append(&record) {
                        Ok(()) => {
                            model.get_mut(obj).unwrap().push(record);
                        }
                        Err(StorageError::Io(_)) => {
                            // Poisoned; skip.
                        }
                        Err(e) => panic!("seed {seed}: unexpected append error: {e:?}"),
                    }
                }
                7..=8 => {
                    match log.sync() {
                        Ok(()) => {
                            for obj in &objects {
                                synced.insert(obj.clone(), model[obj].len());
                            }
                        }
                        Err(StorageError::Io(_)) => {
                            // Sync failed; log poisoned.
                        }
                        Err(e) => panic!("seed {seed}: unexpected sync error: {e:?}"),
                    }
                }
                9 => {
                    if reopen_count >= max_reopens {
                        break;
                    }
                    reopen_count += 1;

                    let mut fs = log.into_fs();
                    fs.power_loss();

                    // Reopen. Corrupt is never legitimate here: no bit flips are injected, so
                    // every crash must leave a valid prefix (review finding F1: an earlier
                    // version skipped the seed on Corrupt, which hid a real bug).
                    log = match FileLog::open(fs, config("log", segment_size)) {
                        Ok(l) => l,
                        Err(e) => panic!("seed {seed}: unexpected open error: {e:?}"),
                    };

                    // Verify invariants, then trim model to match recovered state.
                    for obj in &objects {
                        let recovered = log.read_from(obj, Lsn(1)).unwrap();
                        let all_model = &model[obj];
                        let synced_count = synced[obj];

                        // Recovered must be a prefix of the model.
                        assert!(
                            recovered.len() <= all_model.len(),
                            "seed {seed}, obj {obj:?}: recovered {} > model {}",
                            recovered.len(),
                            all_model.len()
                        );
                        for (i, r) in recovered.iter().enumerate() {
                            assert_eq!(
                                r, &all_model[i],
                                "seed {seed}, obj {obj:?}: mismatch at recovered idx {i}"
                            );
                        }

                        // Every synced record must be present.
                        assert!(
                            recovered.len() >= synced_count,
                            "seed {seed}, obj {obj:?}: synced {synced_count} but recovered only {}",
                            recovered.len()
                        );

                        // Trim model to match what survived.
                        model.get_mut(obj).unwrap().truncate(recovered.len());
                        if synced[obj] > recovered.len() {
                            synced.insert(obj.clone(), recovered.len());
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// torn_tail_is_truncated_and_log_continues
// ---------------------------------------------------------------------------

#[test]
fn torn_tail_is_truncated_and_log_continues() {
    let faults = FsFaults {
        torn_write: Ppm::ALWAYS,
        ..FsFaults::default()
    };

    for seed in 0..30 {
        let rng = SimRng::new(seed);
        let fs = SimFs::new(rng, faults.clone());
        let mut log: FileLog<SimFs> = FileLog::open(fs, config("log", 512)).unwrap();
        let a = obj("counter", b"a");

        log.append(&log_record(&a, 1, vec![put_op(b"k1", b"v1")]))
            .unwrap();
        log.append(&log_record(&a, 2, vec![put_op(b"k2", b"v2")]))
            .unwrap();
        log.sync().unwrap();

        let large_value = vec![0xAAu8; 1024];
        log.append(&log_record(&a, 3, vec![put_op(b"large", &large_value)]))
            .unwrap();

        let mut fs = log.into_fs();
        fs.power_loss();

        let log: FileLog<SimFs> = FileLog::open(fs, config("log", 512)).unwrap();
        let recs = log.read_from(&a, Lsn(1)).unwrap();
        assert!(
            recs.len() >= 2,
            "seed {seed}: expected at least 2 records, got {}",
            recs.len()
        );
        assert_eq!(recs[0].lsn, Lsn(1));
        assert_eq!(recs[1].lsn, Lsn(2));
    }
}

// ---------------------------------------------------------------------------
// bit_flip_before_the_tail_is_corrupt
// ---------------------------------------------------------------------------

#[test]
fn bit_flip_before_the_tail_is_corrupt() {
    let fs = SimFs::new(SimRng::new(1), FsFaults::default());
    let mut log: FileLog<SimFs> = FileLog::open(fs, config("log", 64 * 1024)).unwrap();
    let a = obj("counter", b"a");

    log.append(&log_record(&a, 1, vec![put_op(b"k1", b"v1")]))
        .unwrap();
    log.append(&log_record(&a, 2, vec![put_op(b"k2", b"v2")]))
        .unwrap();
    log.append(&log_record(&a, 3, vec![put_op(b"k3", b"v3")]))
        .unwrap();
    log.sync().unwrap();

    let mut fs = log.into_fs();
    let seg_path = format!("log/{:020}.seg", 1u64);
    assert!(fs.exists(&seg_path));
    fs.flip_bit(&seg_path, 10, 3);

    let result = FileLog::open(fs, config("log", 64 * 1024));
    match result {
        Err(StorageError::Corrupt(_)) => {}
        other => panic!(
            "expected Corrupt, got {}",
            other.err().map(|e| e.to_string()).unwrap_or_default()
        ),
    }
}

// ---------------------------------------------------------------------------
// fsyncgate_rewind_leaves_no_hole (the S4 fix)
// ---------------------------------------------------------------------------

#[test]
fn fsyncgate_rewind_leaves_no_hole() {
    // Use 50% sync_error so we get a mix. We need: first sync ok, second sync
    // fails, rewind succeeds, then second append+sync, power_loss, reopen: no hole.
    for seed in 0..100 {
        let rng = SimRng::new(seed);
        let fs = SimFs::new(
            rng,
            FsFaults {
                sync_error: Ppm::percent(50),
                ..FsFaults::default()
            },
        );
        let a = obj("counter", b"a");

        let mut log: FileLog<SimFs> = FileLog::open(fs, config("log", 256)).unwrap();

        // Phase 1: baseline sync must succeed.
        log.append(&log_record(&a, 1, vec![put_op(b"k1", b"v1")]))
            .unwrap();
        match log.sync() {
            Ok(()) => {}
            Err(StorageError::Io(_)) => continue,
            Err(e) => panic!("seed {seed}: unexpected error: {e:?}"),
        }

        // Phase 2: append record 2, sync must fail.
        log.append(&log_record(&a, 2, vec![put_op(b"k2", b"v2")]))
            .unwrap();
        match log.sync() {
            Err(StorageError::Io(_)) => {
                assert!(log.is_poisoned());
            }
            Ok(()) => continue,
            Err(e) => panic!("seed {seed}: unexpected error: {e:?}"),
        }

        // Append while poisoned fails.
        assert!(
            log.append(&log_record(&a, 3, vec![put_op(b"k3", b"v3")]))
                .is_err()
        );

        // Phase 3: rewind (calls fs.sync internally; may succeed or fail at 50%).
        match log.rewind() {
            Ok(()) => {
                assert!(!log.is_poisoned());
            }
            Err(StorageError::Io(_)) => continue,
            Err(e) => panic!("seed {seed}: unexpected rewind error: {e:?}"),
        }

        let tail = log.tail(&a).unwrap();
        assert!(tail <= Lsn(1), "seed {seed}: tail {tail:?} after rewind");

        // Phase 4: turn off faults.
        let mut fs = log.into_fs();
        fs.set_faults(FsFaults::default());
        let mut log: FileLog<SimFs> = FileLog::open(fs, config("log", 256)).unwrap();

        let tail = log.tail(&a).unwrap();
        assert!(tail <= Lsn(1), "seed {seed}: tail {tail:?} after reopen");

        let next = if tail == Lsn::ZERO { 1 } else { 2 };
        log.append(&log_record(&a, next, vec![put_op(b"k2_new", b"v2_new")]))
            .unwrap();
        log.append(&log_record(
            &a,
            next + 1,
            vec![put_op(b"k3_new", b"v3_new")],
        ))
        .unwrap();
        log.sync().unwrap();

        // Power loss.
        let mut fs = log.into_fs();
        fs.power_loss();

        let log: FileLog<SimFs> = FileLog::open(fs, config("log", 256)).unwrap();
        let recs = log.read_from(&a, Lsn(1)).unwrap();
        assert!(!recs.is_empty(), "seed {seed}: no records after recovery");
        for w in recs.windows(2) {
            assert_eq!(
                w[1].lsn,
                w[0].lsn.next(),
                "seed {seed}: LSN gap {:?} -> {:?}",
                w[0].lsn,
                w[1].lsn
            );
        }
        assert_eq!(recs[0].lsn, Lsn(1), "seed {seed}: record 1 must survive");
        return; // Success: one seed demonstrated the full scenario.
    }
    panic!("no seed out of 100 exhibited the full fsyncgate+rewind scenario");
}

// ---------------------------------------------------------------------------
// without_rewind_there_is_a_hole (documents why S4 exists)
// ---------------------------------------------------------------------------

#[test]
fn without_rewind_there_is_a_hole() {
    // Buggy approach: after sync fails, DON'T rewind, just reopen fresh
    // (page cache intact) and keep going. Power loss reveals the hole.
    let mut found_bug = false;

    for seed in 0..100 {
        let rng = SimRng::new(seed);
        let fs = SimFs::new(
            rng,
            FsFaults {
                sync_error: Ppm::percent(50),
                ..FsFaults::default()
            },
        );
        let a = obj("counter", b"a");

        let mut log: FileLog<SimFs> = FileLog::open(fs, config("log", 256)).unwrap();

        // Phase 1: baseline sync must succeed.
        log.append(&log_record(&a, 1, vec![put_op(b"k1", b"v1")]))
            .unwrap();
        match log.sync() {
            Ok(()) => {}
            Err(_) => continue,
        }

        // Phase 2: append record 2, sync must fail.
        log.append(&log_record(&a, 2, vec![put_op(b"k2", b"v2")]))
            .unwrap();
        match log.sync() {
            Err(StorageError::Io(_)) => {}
            Ok(()) => continue,
            Err(_) => continue,
        }

        // Phase 3: BUGGY — instead of rewinding, turn off faults and reopen fresh.
        let mut fs = log.into_fs();
        fs.set_faults(FsFaults::default());
        let mut log: FileLog<SimFs> = FileLog::open(fs, config("log", 256)).unwrap();

        let tail = log.tail(&a).unwrap();
        if tail < Lsn(2) {
            continue; // Record 2 didn't survive the cache, nothing to test.
        }

        // Phase 4: append record 3 and sync.
        let next = tail.next();
        log.append(&log_record(&a, next.0, vec![put_op(b"k3", b"v3")]))
            .unwrap();
        log.sync().unwrap();

        // Phase 5: power loss.
        let mut fs = log.into_fs();
        fs.power_loss();

        // Phase 6: reopen and check for corruption.
        let result = FileLog::open(fs, config("log", 256));
        match result {
            Err(StorageError::Corrupt(_)) => {
                found_bug = true;
            }
            Ok(log) => {
                let recs = log.read_from(&a, Lsn(1)).unwrap();
                let lsns: Vec<u64> = recs.iter().map(|r| r.lsn.0).collect();
                // Normal: [1,2,3]. Bug: [1,3], [1], or any gap.
                if lsns.len() >= 2 && lsns[0] == 1 && lsns[1] != 2 {
                    found_bug = true;
                }
                if lsns.len() == 1 && lsns[0] == 1 && tail >= Lsn(2) {
                    found_bug = true;
                }
                if lsns.windows(2).any(|w| w[1] != w[0] + 1) {
                    found_bug = true;
                }
            }
            Err(_) => {
                found_bug = true;
            }
        }

        if found_bug {
            break;
        }
    }

    assert!(
        found_bug,
        "expected at least one seed out of 100 to show the hole/corruption without rewind"
    );
}

// ---------------------------------------------------------------------------
// segment_roll_and_truncate_delete_old_segments
// ---------------------------------------------------------------------------

#[test]
fn segment_roll_and_truncate_delete_old_segments() {
    let fs = SimFs::new(SimRng::new(1), FsFaults::default());
    let mut log: FileLog<SimFs> = FileLog::open(fs, config("log", 256)).unwrap();
    let a = obj("counter", b"a");

    let mut appended = 0u64;
    for i in 1u64..=20 {
        match log.append(&log_record(&a, i, vec![put_op(b"key", &[i as u8; 40])])) {
            Ok(()) => appended = i,
            Err(e) => panic!("unexpected append error at LSN {i}: {e:?}"),
        }
    }
    log.sync().unwrap();

    let recs = log.read_from(&a, Lsn(1)).unwrap();
    assert_eq!(recs.len() as u64, appended);

    let mut fs = log.into_fs();
    let names_before: Vec<String> = fs
        .list("log")
        .unwrap()
        .into_iter()
        .filter(|n| n.ends_with(".seg"))
        .collect();
    let seg_count_before = names_before.len();
    assert!(
        seg_count_before >= 2,
        "expected at least 2 segments, got {}",
        seg_count_before
    );

    let mut log: FileLog<SimFs> = FileLog::open(fs, config("log", 256)).unwrap();
    log.truncate(&a, Lsn(10)).unwrap();

    // After truncation, records 1-10 are gone from the index.
    let recs = log.read_from(&a, Lsn(11)).unwrap();
    assert!(!recs.is_empty(), "expected records from LSN 11");
    assert_eq!(recs.first().unwrap().lsn, Lsn(11));
    assert_eq!(recs.last().unwrap().lsn, Lsn(appended));

    // Old segments should be deleted.
    let mut fs = log.into_fs();
    let names_after: Vec<String> = fs
        .list("log")
        .unwrap()
        .into_iter()
        .filter(|n| n.ends_with(".seg"))
        .collect();
    assert!(
        names_after.len() < seg_count_before,
        "expected fewer segments after truncation: before={seg_count_before}, after={}",
        names_after.len()
    );

    // Reopen: records from LSN 11 onward should be correct.
    // (Records 1-10 may still be on disk in partially-truncated segments,
    // but the engine only reads from its checkpoint LSN.)
    let log: FileLog<SimFs> = FileLog::open(fs, config("log", 256)).unwrap();
    let recs = log.read_from(&a, Lsn(11)).unwrap();
    assert!(
        !recs.is_empty(),
        "expected records from LSN 11 after reopen"
    );
    assert_eq!(recs.first().unwrap().lsn, Lsn(11));
    assert_eq!(recs.last().unwrap().lsn, Lsn(appended));
    for w in recs.windows(2) {
        assert_eq!(w[1].lsn, w[0].lsn.next());
    }
}
