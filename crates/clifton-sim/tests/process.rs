//! Integration tests for [`Process`].

#![allow(clippy::unwrap_used)]

use clifton_core::{CallError, ObjectId};
use clifton_sim::{
    FsFaults, KvOp, KvResult, Output, Ppm, Process, ProcessConfig, SimFs, SimRng, object,
};
use clifton_storage::{ReadView, Timestamp};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn config() -> ProcessConfig {
    ProcessConfig {
        segment_size: 64 * 1024,
        alarm_retry_ms: 1000,
    }
}

fn obj(key: &[u8]) -> ObjectId {
    ObjectId::new(object::CLASS, key)
}

fn put_op(key: &[u8], value: &[u8]) -> KvOp {
    KvOp::Put {
        key: key.to_vec(),
        value: value.to_vec(),
    }
}

fn get_op(key: &[u8]) -> KvOp {
    KvOp::Get { key: key.to_vec() }
}

fn process() -> Process {
    let fs = SimFs::new(SimRng::new(1), FsFaults::default());
    Process::start(fs, &Default::default(), &config(), Timestamp(0)).unwrap()
}

/// Assert that `outputs` contains exactly one `Output::Reply` with the given
/// expected result.
fn assert_reply(
    outputs: &[Output],
    expected_call: u64,
    expected: Result<Vec<KvResult>, CallError>,
) {
    let replies: Vec<_> = outputs
        .iter()
        .filter_map(|o| match o {
            Output::Reply { call, result } => Some((*call, result.clone())),
            Output::Fatal(_) => None,
        })
        .collect();
    assert_eq!(
        replies.len(),
        1,
        "expected exactly one Reply, got {outputs:?}"
    );
    assert_eq!(replies[0].0, expected_call);
    assert_eq!(replies[0].1, expected);
}

/// Assert that `outputs` contains no `Output::Reply`.
fn assert_no_reply(outputs: &[Output]) {
    let replies: Vec<_> = outputs
        .iter()
        .filter(|o| matches!(o, Output::Reply { .. }))
        .collect();
    assert!(replies.is_empty(), "expected no Reply, got {outputs:?}");
}

// ---------------------------------------------------------------------------
// G5: a writing call gives no Reply until sync()
// ---------------------------------------------------------------------------

#[test]
fn call_write_replies_only_after_sync() {
    let mut proc = process();
    let o = obj(b"a");

    // A writing call: no Reply until sync.
    let outputs = proc.call(1, o.clone(), vec![put_op(b"k", b"v")]);
    assert_no_reply(&outputs);

    // After sync, the Reply appears.
    let outputs = proc.sync();
    assert_reply(&outputs, 1, Ok(vec![KvResult::Ok]));
}

// ---------------------------------------------------------------------------
// I6: a read-only call replies at once
// ---------------------------------------------------------------------------

#[test]
fn read_only_call_replies_at_once() {
    let mut proc = process();
    let o = obj(b"a");

    // A read-only call gives a Reply immediately.
    let outputs = proc.call(2, o.clone(), vec![get_op(b"k")]);
    assert_reply(&outputs, 2, Ok(vec![KvResult::Value(None)]));
}

// ---------------------------------------------------------------------------
// G4: write, sync, stop, power_loss, restart with same checkpoint, Get returns
// the value.
// ---------------------------------------------------------------------------

#[test]
fn stop_and_restart_keeps_synced_writes() {
    let mut proc = process();
    let o = obj(b"a");

    // Write.
    proc.call(1, o.clone(), vec![put_op(b"k", b"v")]);
    // Sync: makes the write durable and replies.
    proc.sync();
    // Apply: materialises in the engine.
    proc.apply(1);
    let cp = proc.checkpoint();

    // Stop and lose power.
    let mut fs = proc.stop();
    fs.power_loss();

    // Restart from the checkpoint.
    let mut proc2 = Process::start(fs, &cp, &config(), Timestamp(0)).unwrap();

    // The synced write is still there.
    let outputs = proc2.call(1, o.clone(), vec![get_op(b"k")]);
    assert_reply(&outputs, 1, Ok(vec![KvResult::Value(Some(b"v".to_vec()))]));
}

// ---------------------------------------------------------------------------
// An unsynced write is lost on power loss, but the caller got no ack.
// ---------------------------------------------------------------------------

#[test]
fn unsynced_write_lost_on_power_loss_but_caller_got_no_ack() {
    // Use a seed where the crash model drops the unsynced write (kept=0).
    // Seed 0: the first rng.below(2) in power_loss returns 0, dropping the write.
    let fs = SimFs::new(SimRng::new(0), FsFaults::default());
    let mut proc = Process::start(fs, &Default::default(), &config(), Timestamp(0)).unwrap();
    let o = obj(b"a");

    // Write without syncing.
    let outputs = proc.call(1, o.clone(), vec![put_op(b"k", b"v")]);
    // No Reply: the caller did not get an ack.
    assert_no_reply(&outputs);

    // The engine does not have the write yet (nothing applied).
    let cp = proc.checkpoint();

    // Stop and lose power.
    let mut fs = proc.stop();
    fs.power_loss();

    // Restart from the checkpoint.
    let mut proc2 = Process::start(fs, &cp, &config(), Timestamp(0)).unwrap();

    // The unsynced write is gone (seed 0 drops the pending write).
    let outputs = proc2.call(1, o.clone(), vec![get_op(b"k")]);
    assert_reply(&outputs, 1, Ok(vec![KvResult::Value(None)]));
}

// ---------------------------------------------------------------------------
// S4: fsyncgate -> rewind fails (fault still on) -> Fatal; restart with faults
// off -> later writes succeed. Then power_loss + restart: every write that got
// Ok is present, nothing Corrupt.
// ---------------------------------------------------------------------------

#[test]
fn fsyncgate_reload_rewinds() {
    let mut proc = process();
    let o = obj(b"a");

    // Write k1 (will be lost to fsyncgate).
    proc.call(1, o.clone(), vec![put_op(b"k1", b"v1")]);

    // Turn on sync_error so the next sync fails (fsyncgate, S3).
    proc.fs_mut().set_faults(FsFaults {
        sync_error: Ppm::ALWAYS,
        ..FsFaults::default()
    });

    let outputs = proc.sync();
    // The sync fails, the host emits Reload, rewind also fails because
    // sync_error is still ALWAYS -> Fatal. (In a real system the supervisor
    // restarts the process, A6.)
    let fatal_msg = outputs
        .iter()
        .find_map(|o| match o {
            Output::Fatal(m) => Some(m.clone()),
            _ => None,
        })
        .expect("expected Fatal after sync failure + rewind failure");
    assert!(
        fatal_msg.contains("rewind failed"),
        "expected rewind failure, got: {fatal_msg}"
    );

    // Stop the process and reset faults on the disk.
    let mut fs = proc.stop();
    fs.set_faults(FsFaults::default());

    // Restart from the original (empty) checkpoint. Recovery reads the log in
    // whatever state the partial rewind left it.
    let mut proc2 = Process::start(fs, &Default::default(), &config(), Timestamp(0)).unwrap();

    // A new write must succeed.
    proc2.call(2, o.clone(), vec![put_op(b"k2", b"v2")]);
    let outputs = proc2.sync();
    assert_reply(&outputs, 2, Ok(vec![KvResult::Ok]));
    proc2.apply(1);

    // k2 is present; k1 was never acked and is gone.
    assert_eq!(proc2.engine().get(&o, b"k1").unwrap(), None);
    assert_eq!(proc2.engine().get(&o, b"k2").unwrap(), Some(b"v2".to_vec()));

    // Stop, power loss, restart.
    let cp = proc2.checkpoint();
    let mut fs = proc2.stop();
    fs.power_loss();

    let proc3 = Process::start(fs, &cp, &config(), Timestamp(0)).unwrap();
    // k2 (acked) is present; nothing Corrupt.
    assert_eq!(proc3.engine().get(&o, b"k2").unwrap(), Some(b"v2".to_vec()));
}

// ---------------------------------------------------------------------------
// S6: checkpoint, truncate_log, stop, restart, more writes, stop + power_loss,
// restart from snapshot: all acked writes present.
// ---------------------------------------------------------------------------

#[test]
fn checkpoint_then_truncate_then_restart() {
    let config = ProcessConfig {
        segment_size: 256, // small, so the log rolls often
        alarm_retry_ms: 1000,
    };
    let fs = SimFs::new(SimRng::new(1), FsFaults::default());
    let mut proc = Process::start(fs, &Default::default(), &config, Timestamp(0)).unwrap();
    let o = obj(b"a");

    // Write many keys to force segment rolls.
    for i in 0..20u64 {
        let key = format!("k{i:04}").into_bytes();
        let val = format!("v{i:04}").into_bytes();
        proc.call(i, o.clone(), vec![put_op(&key, &val)]);
        let outputs = proc.sync();
        // Each call gets one Reply.
        let replies: Vec<_> = outputs
            .iter()
            .filter(|o| matches!(o, Output::Reply { .. }))
            .collect();
        assert_eq!(replies.len(), 1, "call {i} must get a reply");
    }

    // Apply all.
    proc.apply(20);

    // Checkpoint and truncate, then stop. (After truncation the host's LSN
    // counter is ahead of the log, so the process must restart.)
    let cp = proc.checkpoint();
    let outputs = proc.truncate_log();
    assert!(outputs.is_empty(), "truncate must produce no output");
    let mut fs = proc.stop();

    // Power loss before restart: checkpoint + truncated log is the starting
    // state. Power loss may undo the directory sync from truncation, but the
    // log segments are still durable. Simulate a clean restart without power
    // loss first.
    fs.power_loss();

    // Restart from the checkpoint (which has the first 20 writes applied).
    let mut proc2 = Process::start(fs, &cp, &config, Timestamp(0)).unwrap();

    // More writes after restart.
    proc2.call(100, o.clone(), vec![put_op(b"post", b"val")]);
    let outputs = proc2.sync();
    assert_reply(&outputs, 100, Ok(vec![KvResult::Ok]));
    proc2.apply(1);

    // All acked writes are in the engine.
    for i in 0..20u64 {
        let key = format!("k{i:04}").into_bytes();
        let val = format!("v{i:04}").into_bytes();
        assert_eq!(proc2.engine().get(&o, &key).unwrap(), Some(val));
    }
    assert_eq!(
        proc2.engine().get(&o, b"post").unwrap(),
        Some(b"val".to_vec())
    );

    // Stop, power loss, restart from a new checkpoint that includes everything.
    let cp2 = proc2.checkpoint();
    let mut fs2 = proc2.stop();
    fs2.power_loss();

    let proc3 = Process::start(fs2, &cp2, &config, Timestamp(0)).unwrap();
    for i in 0..20u64 {
        let key = format!("k{i:04}").into_bytes();
        let val = format!("v{i:04}").into_bytes();
        assert_eq!(proc3.engine().get(&o, &key).unwrap(), Some(val));
    }
    assert_eq!(
        proc3.engine().get(&o, b"post").unwrap(),
        Some(b"val".to_vec())
    );
}

// ---------------------------------------------------------------------------
// G7: SetAlarm + tick fires the alarm; fired/ key appears in the engine.
// ---------------------------------------------------------------------------

#[test]
fn alarm_fires_after_tick() {
    let mut proc = process();
    let o = obj(b"a");

    // Set an alarm at t=100.
    proc.call(1, o.clone(), vec![KvOp::SetAlarm(Timestamp(100))]);
    let outputs = proc.sync();
    assert_reply(&outputs, 1, Ok(vec![KvResult::Ok]));
    proc.apply(1);

    // No alarm has fired yet.
    let fired = object::fired_key(Timestamp(100));
    assert_eq!(proc.engine().get(&o, &fired).unwrap(), None);

    // Tick past the alarm time.
    let outputs = proc.tick(Timestamp(100));
    // The alarm turn produces no Reply (it has no call).
    assert_no_reply(&outputs);

    // The alarm turn is a writing turn: sync and apply.
    let outputs = proc.sync();
    assert_no_reply(&outputs);
    proc.apply(1);

    // The alarm fired: the engine has the fired/ key.
    assert_eq!(proc.engine().get(&o, &fired).unwrap(), Some(vec![]));

    // The alarm was deleted during the alarm turn.
    assert_eq!(proc.engine().alarm(&o).unwrap(), None);
}

/// F2 (review): truncating the log after a checkpoint must not lower its tail, so the process
/// keeps writing without a restart. Before the fix, the next append was rejected (`OutOfOrder`)
/// and the call got `Indeterminate`.
#[test]
fn f2_writes_continue_after_truncate_without_restart() {
    let fs = SimFs::new(SimRng::new(1), FsFaults::default());
    let small = ProcessConfig {
        segment_size: 256,
        alarm_retry_ms: 1000,
    };
    let mut p = Process::start(fs, &Default::default(), &small, Timestamp(0)).unwrap();
    for i in 0..20u64 {
        p.call(i, obj(b"a"), vec![put_op(b"k", &i.to_le_bytes())]);
        p.sync();
    }
    p.apply(usize::MAX);
    let _snapshot = p.checkpoint();
    p.truncate_log();
    let out = p.call(100, obj(b"a"), vec![put_op(b"k", b"after")]);
    assert_no_reply(&out);
    let out = p.sync();
    assert!(
        out.iter().any(|o| matches!(
            o,
            Output::Reply {
                call: 100,
                result: Ok(_)
            }
        )),
        "a write after truncate must succeed, got {out:?}"
    );
}

/// S4, success path (review): exactly one sync fails. The caller gets `Indeterminate`, the log
/// rewinds (its own sync succeeds), the process keeps serving, and after a power loss every
/// acknowledged write is there. (The subagent's `fsyncgate_reload_rewinds` covers the path where
/// the rewind's sync fails too and the process stops.)
#[test]
fn s4_one_failed_sync_rewinds_and_continues() {
    for seed in 0..50 {
        let fs = SimFs::new(SimRng::new(seed), FsFaults::default());
        let mut p = Process::start(fs, &Default::default(), &config(), Timestamp(0)).unwrap();
        p.call(1, obj(b"a"), vec![put_op(b"k1", b"v1")]);
        assert_reply(&p.sync(), 1, Ok(vec![KvResult::Ok]));
        p.call(2, obj(b"a"), vec![put_op(b"k2", b"v2")]);
        p.fs_mut().fail_next_syncs(1);
        let out = p.sync();
        assert!(
            out.iter().any(|o| matches!(
                o,
                Output::Reply {
                    call: 2,
                    result: Err(CallError::Indeterminate)
                }
            )),
            "seed {seed}: {out:?}"
        );
        assert!(
            !out.iter().any(|o| matches!(o, Output::Fatal(_))),
            "seed {seed}: {out:?}"
        );
        assert!(
            !p.log().is_poisoned(),
            "seed {seed}: the reload rewound the log"
        );
        p.call(3, obj(b"a"), vec![put_op(b"k3", b"v3")]);
        assert_reply(&p.sync(), 3, Ok(vec![KvResult::Ok]));
        let mut fs = p.stop();
        fs.power_loss();
        let mut p = Process::start(fs, &Default::default(), &config(), Timestamp(0)).unwrap();
        let out = p.call(4, obj(b"a"), vec![get_op(b"k1"), get_op(b"k3")]);
        assert_reply(
            &out,
            4,
            Ok(vec![
                KvResult::Value(Some(b"v1".to_vec())),
                KvResult::Value(Some(b"v3".to_vec())),
            ]),
        );
    }
}
