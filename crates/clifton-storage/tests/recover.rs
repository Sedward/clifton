//! `recover`'s continuity rule (review finding F2).

#![allow(clippy::unwrap_used)]

use clifton_storage::mem::{MemEngine, MemLog};
use clifton_storage::{Batch, LogRecord, LogStore, Lsn, ObjectId, Op, StorageError, recover};

fn rec(lsn: u64) -> LogRecord {
    LogRecord {
        object: ObjectId::new("c", b"a".to_vec()),
        lsn: Lsn(lsn),
        batch: Batch {
            ops: vec![Op::Put {
                key: vec![1],
                value: lsn.to_le_bytes().to_vec(),
            }],
        },
    }
}

#[test]
fn f2_gap_between_engine_and_log_is_corrupt() {
    // The log starts at LSN 5 (its earlier records were truncated), but the engine has
    // applied nothing: LSNs 1..4 are lost.
    let mut log = MemLog::new();
    log.append(&rec(5)).unwrap();
    log.sync().unwrap();
    let mut engine = MemEngine::new();
    assert!(matches!(
        recover(&mut engine, &log),
        Err(StorageError::Corrupt(_))
    ));
}

#[test]
fn f2_engine_ahead_of_truncated_log_is_fine_and_replays_the_rest() {
    let mut log = MemLog::new();
    let mut engine = MemEngine::new();
    for lsn in 1..=6 {
        log.append(&rec(lsn)).unwrap();
    }
    log.sync().unwrap();
    for lsn in 1..=4 {
        clifton_storage::Engine::apply(&mut engine, &rec(lsn)).unwrap();
    }
    log.truncate(&rec(1).object, Lsn(3)).unwrap();
    assert_eq!(
        log.tail(&rec(1).object).unwrap(),
        Lsn(6),
        "truncate never lowers tail"
    );
    recover(&mut engine, &log).unwrap();
    assert_eq!(
        clifton_storage::ReadView::applied_lsn(&engine, &rec(1).object).unwrap(),
        Lsn(6)
    );
}
