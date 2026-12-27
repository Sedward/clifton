//! M1 acceptance tests (§"M1 acceptance criteria" in docs/design/m1-interfaces.md).
//!
//! Each test is named after the invariant or design decision it checks.
//! `prop_` tests use `proptest`.

mod support;

use std::collections::BTreeMap;

use clifton_core::{CallError, CallId};
use clifton_storage::mem::{MemEngine, MemLog};
use clifton_storage::{Batch, Engine, LogRecord, LogStore, Lsn, ObjectId, Op, ReadView, Timestamp};
use proptest::prelude::*;
use support::{
    AlarmObj, AlarmObjRequest, Counter, CounterRequest, Driver, KvObj, KvOp, KvResult, model_kv_ops,
};

// ---------------------------------------------------------------------------
// G3: Atomic turns — a failed turn writes nothing
// ---------------------------------------------------------------------------

#[test]
fn g3_failed_turn_writes_nothing() {
    // Handler error: Put + Fail in one turn.
    {
        let mut d = Driver::<KvObj>::new("kv");
        d.call(
            1,
            b"a",
            vec![
                KvOp::Put {
                    key: b"k".to_vec(),
                    value: b"v".to_vec(),
                },
                KvOp::Fail,
            ],
        );
        // Read-only turn to check state (no sync needed for the failed turn).
        d.call(2, b"a", vec![KvOp::Get { key: b"k".to_vec() }]);
        d.sync_all();
        let last = d.replies.last().expect("Get should reply");
        assert_eq!(
            last.1,
            Ok(vec![KvResult::Get(None)]),
            "G3: Put before Fail must not persist"
        );
    }

    // Handler panic: Put + Panic in one turn.
    {
        let mut d = Driver::<KvObj>::new("kv");
        d.call(
            1,
            b"a",
            vec![
                KvOp::Put {
                    key: b"k".to_vec(),
                    value: b"v".to_vec(),
                },
                KvOp::Panic,
            ],
        );
        d.call(2, b"a", vec![KvOp::Get { key: b"k".to_vec() }]);
        d.sync_all();
        let last = d.replies.last().expect("Get should reply");
        assert_eq!(
            last.1,
            Ok(vec![KvResult::Get(None)]),
            "G3: Put before Panic must not persist"
        );
    }
}

// ---------------------------------------------------------------------------
// G4: Durable acks — every Reply(Ok) follows the Synced that covers its LSN
// ---------------------------------------------------------------------------

#[test]
fn g4_ack_implies_durable() {
    let mut d = Driver::<Counter>::new("counter");

    // A writing turn: reply must NOT appear before sync.
    let replies_before = d.replies.len();
    d.call(1, b"a", CounterRequest::Incr);
    // After call but before sync, no new reply should appear.
    assert_eq!(
        d.replies.len(),
        replies_before,
        "G4: reply must not be emitted before the batch is durable"
    );
    d.sync_all();
    // After sync, the reply must be present.
    assert_eq!(
        d.replies.len(),
        replies_before + 1,
        "G4: reply must be emitted after the batch is durable"
    );
    assert_eq!(d.replies.last().unwrap().1, Ok(1));
    d.apply_all();

    // A read-only turn after all batches are durable can reply immediately.
    let replies_before = d.replies.len();
    d.call(2, b"a", CounterRequest::Get);
    assert_eq!(
        d.replies.len(),
        replies_before + 1,
        "G4: read-only reply after durable batches is immediate"
    );
}

// ---------------------------------------------------------------------------
// G5: No uncommitted output — no reply for a writing turn before Synced
// ---------------------------------------------------------------------------

#[test]
fn g5_no_reply_before_sync() {
    let mut d = Driver::<Counter>::new("counter");

    // Writing turn: reply must not appear before sync.
    let replies_before = d.replies.len();
    d.call(1, b"a", CounterRequest::Incr);
    assert_eq!(
        d.replies.len(),
        replies_before,
        "G5: no reply for writing turn before Sync"
    );
    d.sync_all();
    assert_eq!(
        d.replies.len(),
        replies_before + 1,
        "G5: reply appears only after Sync"
    );

    // Read-only turn after all durable batches: replies immediately (I6).
    d.apply_all();
    let replies_before = d.replies.len();
    d.call(2, b"a", CounterRequest::Get);
    assert_eq!(
        d.replies.len(),
        replies_before + 1,
        "G5: read-only turn may reply without Sync"
    );
    assert_eq!(d.replies.last().unwrap().1, Ok(1));
}

// ---------------------------------------------------------------------------
// I3: sync failure poisons the object
// ---------------------------------------------------------------------------

#[test]
fn i3_sync_failure_poisons_object() {
    let mut d = Driver::<Counter>::new("counter");

    // Start a writing turn.
    d.call(1, b"a", CounterRequest::Incr);
    // Queue a second call behind it (strict mode).
    d.call(2, b"a", CounterRequest::Incr);

    // Fail the sync.
    d.fail_next_sync();
    d.sync_all();

    // call1 gets Indeterminate.
    let call1_reply = d.replies.iter().find(|(cid, _)| *cid == CallId(1));
    assert!(
        matches!(call1_reply, Some((_, Err(CallError::Indeterminate)))),
        "I3: in-flight call should get Indeterminate, got {:?}",
        call1_reply
    );

    // call2 gets Unavailable.
    let call2_reply = d.replies.iter().find(|(cid, _)| *cid == CallId(2));
    assert!(
        matches!(call2_reply, Some((_, Err(CallError::Unavailable)))),
        "I3: queued call should get Unavailable, got {:?}",
        call2_reply
    );

    // Reload was emitted and processed (the driver does it inline).
    let has_reload = d.trace.iter().any(|e| e.starts_with("C:Reload"));
    assert!(has_reload, "I3: Reload should be emitted");

    // After reload, the object recovers.
    d.call(3, b"a", CounterRequest::Get);
    d.sync_all();
    let last = d.replies.last().expect("Get should reply");
    assert_eq!(last.1, Ok(0), "I3: after reload, counter is empty");
}

// ---------------------------------------------------------------------------
// I5: failed turn reactivates on the next input
// ---------------------------------------------------------------------------

#[test]
fn i5_failed_turn_reactivates() {
    let mut d = Driver::<KvObj>::new("kv");

    // Writing turn that fails (G3: writes nothing).
    d.call(
        1,
        b"a",
        vec![
            KvOp::Put {
                key: b"k".to_vec(),
                value: b"v".to_vec(),
            },
            KvOp::Fail,
        ],
    );
    // Caller gets the error.
    let r1 = d.replies.last().unwrap();
    assert!(
        matches!(r1.1, Err(CallError::Object(_))),
        "I5: failed turn should return Object error"
    );

    // Next call must reactivate and work.
    d.call(
        2,
        b"a",
        vec![
            KvOp::Put {
                key: b"k".to_vec(),
                value: b"v2".to_vec(),
            },
            KvOp::Get { key: b"k".to_vec() },
        ],
    );
    d.sync_all();
    let r2 = d.replies.last().unwrap();
    assert_eq!(
        r2.1,
        Ok(vec![KvResult::Ok, KvResult::Get(Some(b"v2".to_vec()))]),
        "I5: reactivated turn should work"
    );
}

// ---------------------------------------------------------------------------
// G7: alarm fires and retries on failure
// ---------------------------------------------------------------------------

#[test]
fn g7_alarm_fires_and_retries() {
    let mut d = Driver::<AlarmObj>::new("alarm_obj");

    // Set up: fail the next alarm, then set alarm at t=100.
    d.call(1, b"a", AlarmObjRequest::SetFailNextAlarm);
    d.sync_all();
    d.call(2, b"a", AlarmObjRequest::SetAlarm(Timestamp(100)));
    d.sync_all();

    // Tick: alarm fires, handler fails, retry queued.
    d.tick(Timestamp(200));

    // Clear the fail flag and delete the old alarm retry.
    d.call(3, b"a", AlarmObjRequest::ClearFailFlag);
    d.sync_all();

    // Set a new alarm at t=500.
    d.call(4, b"a", AlarmObjRequest::SetAlarm(Timestamp(500)));
    d.sync_all();

    // Tick past the new alarm time.
    d.tick(Timestamp(600));
    d.sync_all();

    // The alarm should have fired exactly once (the successful one at t=500).
    d.call(5, b"a", AlarmObjRequest::Get);
    d.sync_all();
    let last = d.replies.last().expect("Get should reply");
    let (alarm_count, _fail) = last.1.as_ref().expect("Get should succeed");
    assert_eq!(
        *alarm_count, 1,
        "G7: alarm should fire exactly once after retry"
    );
}

// ---------------------------------------------------------------------------
// prop_g2: state equals log replay
// ---------------------------------------------------------------------------

proptest! {
    /// For random call sequences, the engine after applying all records equals
    /// replaying the log into a fresh `MemEngine` (G2).
    #[test]
    fn prop_g2_state_equals_log_replay(
        ops in prop::collection::vec(prop_kv_op(), 0..64)
    ) {
        let mut d = Driver::<KvObj>::new("kv");
        // Execute all ops as one turn to produce a log.
        d.call(1, b"a", ops.clone());
        d.sync_all();
        d.apply_all();

        // Replay the log into a fresh engine.
        let mut fresh = MemEngine::new();
        let log = d.log();
        let records = log.read_from(
            &ObjectId::new("kv", b"a".to_vec()),
            Lsn(1),
        ).unwrap();
        for rec in &records {
            fresh.apply(rec).unwrap();
        }

        // Compare: every key in the driver's engine must match the fresh engine.
        let obj = ObjectId::new("kv", b"a".to_vec());
        let driver_engine = d.engine();
        for rec in &records {
            for op in &rec.batch.ops {
                if let Op::Put { key, .. } = op {
                    let driver_val = driver_engine.get(&obj, key).unwrap();
                    let fresh_val = fresh.get(&obj, key).unwrap();
                    assert_eq!(driver_val, fresh_val,
                        "G2 mismatch at key {:?}", key);
                }
            }
        }
        // Also compare via range scan.
        let driver_all = driver_engine.range(
            &obj,
            &clifton_storage::KeyRange::all(),
            usize::MAX,
        ).unwrap();
        let fresh_all = fresh.range(
            &obj,
            &clifton_storage::KeyRange::all(),
            usize::MAX,
        ).unwrap();
        assert_eq!(driver_all, fresh_all, "G2: full state mismatch");
    }

    /// Random sequences of put/delete/delete_range/get/list within one turn
    /// match a local `BTreeMap` model (G6).
    #[test]
    fn prop_g6_read_your_writes(
        ops in prop::collection::vec(prop_kv_op_no_fail(), 0..64)
    ) {
        // Model prediction (no failures).
        let expected = model_kv_ops(&ops);

        let mut d = Driver::<KvObj>::new("kv");
        d.call(1, b"a", ops);
        d.sync_all();

        let reply = d.replies.last().expect("call should produce a reply");
        let actual = reply.1.as_ref().expect("turn should succeed");
        assert_eq!(*actual, expected, "G6: read-your-writes mismatch");
    }

    /// Recovery is deterministic and idempotent (G8): random log contents,
    /// crash at a random point, recover twice into two fresh engines and
    /// compare, then recover again into the same engine and compare.
    #[test]
    fn prop_g8_recovery_deterministic_and_idempotent(
        batches in prop::collection::vec(prop_batch(), 0..128)
    ) {
        // Build a MemLog with sequential LSNs for each object.
        let mut log = MemLog::new();
        // Use a random subset of objects to spread records across.
        let objects: Vec<ObjectId> = (0..4u8)
            .map(|i| ObjectId::new("test", vec![i]))
            .collect();
        let mut obj_lsns: BTreeMap<ObjectId, u64> = BTreeMap::new();
        for (idx, batch) in batches.iter().enumerate() {
            // Pick an object deterministically from the batch content.
            let obj_idx = (idx % objects.len()) as u8;
            let obj = &objects[obj_idx as usize];
            let lsn = obj_lsns.get(obj).copied().unwrap_or(0) + 1;
            obj_lsns.insert(obj.clone(), lsn);
            let rec = LogRecord {
                object: obj.clone(),
                lsn: Lsn(lsn),
                batch: batch.clone(),
            };
            log.append(&rec).unwrap();
        }
        log.sync().unwrap();

        // Crash: keep only a random prefix per object, determined by the
        // total number of records per object.
        let mut log_crashed = MemLog::new();
        for obj in log.objects().unwrap() {
            let recs = log.read_from(&obj, Lsn(1)).unwrap();
            if recs.is_empty() {
                continue;
            }
            // Deterministic truncation: keep half rounded up.
            let keep = recs.len().div_ceil(2);
            for rec in &recs[..keep] {
                log_crashed.append(rec).unwrap();
            }
        }
        log_crashed.sync().unwrap();

        // Recover into engine A.
        let mut engine_a = MemEngine::new();
        clifton_storage::recover(&mut engine_a, &log_crashed).unwrap();

        // Recover into engine B (from the same log).
        let mut engine_b = MemEngine::new();
        clifton_storage::recover(&mut engine_b, &log_crashed).unwrap();

        // Both engines must be equal.
        for obj in log_crashed.objects().unwrap() {
            let a_range = engine_a.range(&obj, &clifton_storage::KeyRange::all(), usize::MAX).unwrap();
            let b_range = engine_b.range(&obj, &clifton_storage::KeyRange::all(), usize::MAX).unwrap();
            assert_eq!(a_range, b_range, "G8: two recoveries from same log differ for {:?}", obj);
            assert_eq!(engine_a.applied_lsn(&obj).unwrap(), engine_b.applied_lsn(&obj).unwrap());
            assert_eq!(engine_a.alarm(&obj).unwrap(), engine_b.alarm(&obj).unwrap());
        }

        // Recover again into engine A (idempotent).
        type ObjSnapshot = Vec<(Vec<u8>, Vec<u8>)>;
        let snapshot_before: BTreeMap<ObjectId, ObjSnapshot> = log_crashed
            .objects()
            .unwrap()
            .iter()
            .map(|obj| {
                (
                    obj.clone(),
                    engine_a
                        .range(obj, &clifton_storage::KeyRange::all(), usize::MAX)
                        .unwrap(),
                )
            })
            .collect();
        clifton_storage::recover(&mut engine_a, &log_crashed).unwrap();
        for (obj, before) in &snapshot_before {
            let after = engine_a
                .range(obj, &clifton_storage::KeyRange::all(), usize::MAX)
                .unwrap();
            assert_eq!(*before, after, "G8: recovery not idempotent for {:?}", obj);
        }
    }
}

// ---------------------------------------------------------------------------
// proptest strategies
// ---------------------------------------------------------------------------

fn prop_kv_op() -> impl Strategy<Value = KvOp> {
    prop_oneof![
        8 => prop_kv_op_no_fail(),
        1 => Just(KvOp::Fail),
        1 => Just(KvOp::Panic),
    ]
}

fn prop_kv_op_no_fail() -> impl Strategy<Value = KvOp> {
    let key = prop::collection::vec(prop::num::u8::ANY, 1..4);
    let val = prop::collection::vec(prop::num::u8::ANY, 0..6);
    let limit = prop::num::usize::ANY.prop_map(|n| n % 10 + 1);
    prop_oneof![
        (key.clone(), val.clone()).prop_map(|(k, v)| KvOp::Put { key: k, value: v }),
        key.clone().prop_map(|k| KvOp::Delete { key: k }),
        (key.clone(), key.clone()).prop_map(|(s, e)| KvOp::DeleteRange { start: s, end: e }),
        key.clone().prop_map(|k| KvOp::Get { key: k }),
        (key.clone(), key.clone(), limit).prop_map(|(s, e, l)| KvOp::List {
            start: s,
            end: e,
            limit: l,
        }),
    ]
}

fn prop_batch() -> impl Strategy<Value = Batch> {
    let key = prop::collection::vec(prop::num::u8::ANY, 1..4);
    let val = prop::collection::vec(prop::num::u8::ANY, 0..6);
    let op = prop_oneof![
        (key.clone(), val.clone()).prop_map(|(k, v)| Op::Put { key: k, value: v }),
        key.clone().prop_map(|k| Op::Delete { key: k }),
        (key.clone(), key.clone()).prop_map(|(s, e)| Op::DeleteRange { start: s, end: e }),
        prop::num::u64::ANY.prop_map(|n| Op::SetAlarm(Timestamp(n % 1000))),
        Just(Op::DeleteAlarm),
    ];
    prop::collection::vec(op, 0..4).prop_map(|ops| Batch { ops })
}
