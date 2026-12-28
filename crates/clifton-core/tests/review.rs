//! Regression tests for bugs found in the M1 review of `Host::step`.
//!
//! Each test **must fail** on the current code before the fix is applied.
//! See `docs/design/m1-review.md`.

mod support;

use clifton_core::{CallError, CallId, Command, Config, Event, Host};
use clifton_storage::mem::MemEngine;
use clifton_storage::{Entry, KeyRange, Lsn, ObjectId, ReadView, StorageError, Timestamp};
use support::{AlarmObj, AlarmObjRequest, Counter, CounterRequest, Driver};

// ---------------------------------------------------------------------------
// B2: recovered alarm fires instead of requeuing forever
// ---------------------------------------------------------------------------

#[test]
fn b2_recovered_alarm_fires() {
    let obj = ObjectId::new("counter", b"a".to_vec());
    let alarms = vec![(obj, Timestamp(100))];

    let mut d = Driver::<Counter>::new_with_alarms("counter", Timestamp(0), alarms);

    // Tick past the alarm time.
    d.tick(Timestamp(200));

    // With the bug: run_alarm_turn finds no ObjState, requeues, and emits
    // WakeAt(1200) (now + retry). No Append is emitted — the alarm never fires.
    // With the fix: state is created, alarm turn runs, commit emits Append.
    let has_append = d.trace.iter().any(|e| e.starts_with("C:Append"));
    assert!(
        has_append,
        "B2: alarm turn should create state and emit Append; trace: {:?}",
        d.trace
    );
}

// ---------------------------------------------------------------------------
// B3: deleted alarm does not fire after a retry
// ---------------------------------------------------------------------------

#[test]
fn b3_deleted_alarm_does_not_fire_after_retry() {
    let mut d = Driver::<AlarmObj>::new("alarm_obj");

    // Set up: fail the next alarm turn, then set an alarm at t=100.
    d.call(1, b"a", AlarmObjRequest::SetFailNextAlarm);
    d.sync_all();
    d.call(2, b"a", AlarmObjRequest::SetAlarm(Timestamp(100)));
    d.sync_all();

    // Tick past the alarm: it fires, handler fails, retry queued at t=1200.
    d.tick(Timestamp(200));

    // Clear the fail flag (the failed turn's writes were discarded, G3).
    d.call(3, b"a", AlarmObjRequest::ClearFailFlag);
    d.sync_all();

    // Now delete the alarm before the retry fires.
    d.call(4, b"a", AlarmObjRequest::DeleteAlarm);
    d.sync_all();

    // Tick past the retry time. With B3, the stale retry entry still fires.
    d.tick(Timestamp(1500));
    d.sync_all();

    // The alarm should NOT have fired — alarm_count must be 0.
    d.call(5, b"a", AlarmObjRequest::Get);
    d.sync_all();

    let last_reply = d.replies.last().expect("Get should have replied");
    let (alarm_count, _fail) = last_reply.1.as_ref().expect("Get should succeed");
    assert_eq!(
        *alarm_count, 0,
        "B3: alarm fired after being deleted (stale retry in index)"
    );
}

// ---------------------------------------------------------------------------
// B4: WakeAt emitted when a call sets an alarm
// ---------------------------------------------------------------------------

#[test]
fn b4_wakeat_after_set_alarm() {
    let mut d = Driver::<AlarmObj>::new("alarm_obj");

    // Initially no alarm: WakeAt should be None.
    assert_eq!(d.wake(), None);

    // Set an alarm via a call.
    d.call(1, b"a", AlarmObjRequest::SetAlarm(Timestamp(1000)));
    d.sync_all();

    // The newly set alarm should cause a WakeAt command (B4).
    assert_eq!(
        d.wake(),
        Some(Timestamp(1000)),
        "B4: WakeAt should be emitted after setting an alarm"
    );
}

// ---------------------------------------------------------------------------
// B5: alarm survives sync failure and reload
// ---------------------------------------------------------------------------

#[test]
fn b5_alarm_survives_sync_failure() {
    let mut d = Driver::<AlarmObj>::new("alarm_obj");

    // Set a durable alarm at t=100.
    d.call(1, b"a", AlarmObjRequest::SetAlarm(Timestamp(100)));
    d.sync_all();

    // Tick: alarm fires, commits DeleteAlarm (Append emitted, not yet synced).
    d.tick(Timestamp(150));

    // Fail the next sync so the alarm turn's commit is lost.
    d.fail_next_sync();
    d.sync_all(); // → SyncFailed → Reload → Reloaded

    // The engine still has the alarm (the DeleteAlarm never synced).
    // After Reloaded, the alarm must be back in the index (B5).
    // Tick again: the alarm should fire and this time commit durably.
    d.tick(Timestamp(200));
    d.sync_all();

    // The alarm fired (once, durably). Check alarm_count.
    d.call(2, b"a", AlarmObjRequest::Get);
    d.sync_all();

    let last_reply = d.replies.last().expect("Get should have replied");
    let (alarm_count, _fail) = last_reply.1.as_ref().expect("Get should succeed");
    assert_eq!(
        *alarm_count, 1,
        "B5: alarm lost after reload (alarm_count={}, expected 1)",
        alarm_count
    );
}

// ---------------------------------------------------------------------------
// I4: ApplyFailed triggers Reload (design point from m1-review.md)
// ---------------------------------------------------------------------------

#[test]
fn i4_apply_failure_reloads() {
    let mut d = Driver::<Counter>::new("counter");

    // call1: Incr (writing), sync → committed, Apply emitted.
    d.call(1, b"a", CounterRequest::Incr);
    d.sync_all();

    // call2: Incr — starts immediately (object is Idle), commits Append(lsn=2).
    d.call(2, b"a", CounterRequest::Incr);

    // Now fail the engine apply for call1's record.
    d.fail_next_apply();
    d.apply_all();

    // The host should emit Reload (i4).
    let has_reload = d.trace.iter().any(|e| e.starts_with("C:Reload"));
    assert!(has_reload, "i4: ApplyFailed should trigger Reload");

    // call2 (the in-flight writing turn) should get Indeterminate.
    let call2_reply = d.replies.iter().find(|(cid, _)| *cid == CallId(2));
    assert!(
        matches!(call2_reply, Some((_, Err(CallError::Indeterminate)))),
        "i4: in-flight writing turn should get Indeterminate, got {:?}",
        call2_reply
    );

    // After Reloaded, the object is functional and sees durable data (lsn=1).
    d.call(3, b"a", CounterRequest::Get);
    d.sync_all();
    let last = d.replies.last().expect("Get should reply");
    assert_eq!(
        last.1,
        Ok(1),
        "i4: after reload, counter should be 1 (only the synced Incr survived)"
    );
}

// ---------------------------------------------------------------------------
// B1: queue drains after a read-only turn
// ---------------------------------------------------------------------------

#[test]
fn b1_queue_drains_after_readonly_turn() {
    let mut d = Driver::<Counter>::new("counter");

    // call1: Incr (writing) — takes the object
    d.call(1, b"a", CounterRequest::Incr);
    // call2: Get (read-only) — queued behind call1
    d.call(2, b"a", CounterRequest::Get);
    // call3: Incr (writing) — queued behind call2
    d.call(3, b"a", CounterRequest::Incr);

    // Sync: commits call1 (writing), then call2 (read-only, immediate reply),
    // then call3 should also start (writing) — but with the bug call3 stays queued.
    d.sync_all();
    // Second sync: should commit call3 if it was started.
    d.sync_all();

    // All three calls must be replied, in order.
    assert_eq!(d.replies.len(), 3, "call3 is stuck in the queue (B1)");
    assert_eq!(d.replies[0], (CallId(1), Ok(1)));
    assert_eq!(d.replies[1], (CallId(2), Ok(1)));
    assert_eq!(d.replies[2], (CallId(3), Ok(2)));
}

// ---------------------------------------------------------------------------
// B6: engine read errors are not swallowed
// ---------------------------------------------------------------------------

/// A [`ReadView`] wrapper that injects failures on specific methods.
struct FailingReadView<'a> {
    inner: &'a dyn ReadView,
    fail_applied_lsn: bool,
    fail_alarm: bool,
}

impl ReadView for FailingReadView<'_> {
    fn get(&self, object: &ObjectId, key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        self.inner.get(object, key)
    }

    fn range(
        &self,
        object: &ObjectId,
        range: &KeyRange,
        limit: usize,
    ) -> Result<Vec<Entry>, StorageError> {
        self.inner.range(object, range, limit)
    }

    fn alarm(&self, object: &ObjectId) -> Result<Option<Timestamp>, StorageError> {
        if self.fail_alarm {
            Err(StorageError::Io("injected alarm failure".into()))
        } else {
            self.inner.alarm(object)
        }
    }

    fn applied_lsn(&self, object: &ObjectId) -> Result<Lsn, StorageError> {
        if self.fail_applied_lsn {
            Err(StorageError::Io("injected applied_lsn failure".into()))
        } else {
            self.inner.applied_lsn(object)
        }
    }
}

#[test]
fn b6_engine_read_error_is_unavailable() {
    let config = Config {
        class: "counter".into(),
        alarm_retry_ms: 1000,
    };
    let engine = MemEngine::new();
    let obj = ObjectId::new("counter", b"a".to_vec());

    // Wrap the engine so applied_lsn fails.
    let fail_view = FailingReadView {
        inner: &engine,
        fail_applied_lsn: true,
        fail_alarm: false,
    };

    let mut host = Host::<Counter>::new(config, Timestamp(0), vec![]);
    let cmds = no_wake(host.step(
        &fail_view,
        Event::Call {
            call: CallId(1),
            object: obj,
            request: CounterRequest::Get,
        },
    ));

    // The call must fail with Unavailable, not silently default to Lsn(1) (B6).
    assert_eq!(cmds.len(), 1);
    assert_eq!(
        cmds[0],
        Command::Reply {
            call: CallId(1),
            result: Err(CallError::Unavailable),
        }
    );
}

/// B7: a transient engine read error must not make the object unavailable forever (B6 follow-up).
#[test]
fn b7_transient_read_error_recovers() {
    let config = Config {
        class: "counter".into(),
        alarm_retry_ms: 1000,
    };
    let engine = MemEngine::new();
    let obj = ObjectId::new("counter", b"a".to_vec());
    let fail_view = FailingReadView {
        inner: &engine,
        fail_applied_lsn: true,
        fail_alarm: false,
    };
    let mut host = Host::<Counter>::new(config, Timestamp(0), vec![]);
    let first = no_wake(host.step(
        &fail_view,
        Event::Call {
            call: CallId(1),
            object: obj.clone(),
            request: CounterRequest::Get,
        },
    ));
    assert_eq!(
        first,
        vec![Command::Reply {
            call: CallId(1),
            result: Err(CallError::Unavailable),
        }]
    );
    // The engine works again: the next call must succeed.
    let second = no_wake(host.step(
        &engine,
        Event::Call {
            call: CallId(2),
            object: obj,
            request: CounterRequest::Get,
        },
    ));
    assert_eq!(
        second,
        vec![Command::Reply {
            call: CallId(2),
            result: Ok(0),
        }]
    );
}

/// The commands without `WakeAt` (the first step of a host always emits one, B9).
fn no_wake<R>(cmds: Vec<Command<R>>) -> Vec<Command<R>> {
    cmds.into_iter()
        .filter(|c| !matches!(c, Command::WakeAt(_)))
        .collect()
}

// ---------------------------------------------------------------------------
// B8, B9 (found by the simulator's subagent, fixed by the maintainer)
// ---------------------------------------------------------------------------

/// B9: when the last alarm has fired, the host says it needs no more ticks. Before the fix,
/// `WakeAt` could not say "none", so the driver kept a wake-up time in the past forever.
#[test]
fn b9_wakeat_none_after_last_alarm() {
    let mut d = Driver::<AlarmObj>::new("alarm_obj");
    d.call(1, b"a", AlarmObjRequest::SetAlarm(Timestamp(100)));
    d.run_until_quiet();
    assert_eq!(d.wake(), Some(Timestamp(100)));
    d.tick(Timestamp(100));
    d.run_until_quiet();
    assert_eq!(d.wake(), None, "no alarm pending: no tick needed");
    d.call(2, b"a", AlarmObjRequest::Get);
    assert_eq!(
        d.replies.last().unwrap().1,
        Ok((1, false)),
        "the alarm fired once"
    );
}

/// B8: an alarm that comes due while its object is busy must not make the host ask for ticks it
/// cannot use (a real timer would spin), and must run as soon as the object is idle, without
/// another tick.
#[test]
fn b8_busy_alarm_runs_when_idle_without_spinning() {
    let mut d = Driver::<AlarmObj>::new("alarm_obj");
    d.call(1, b"a", AlarmObjRequest::SetAlarm(Timestamp(100)));
    d.run_until_quiet();
    // A writing call keeps the object busy (its batch is not synced yet).
    d.call(2, b"a", AlarmObjRequest::SetFailNextAlarm);
    d.call(3, b"a", AlarmObjRequest::ClearFailFlag);
    d.tick(Timestamp(100));
    assert!(
        d.wake().is_none_or(|t| t > Timestamp(100)),
        "B8: no wake-up request for a due alarm of a busy object, got {:?}",
        d.wake()
    );
    // Sync: the object becomes idle; the alarm turn must run in that same step, with no tick.
    d.run_until_quiet();
    d.call(4, b"a", AlarmObjRequest::Get);
    assert_eq!(
        d.replies.last().unwrap().1,
        Ok((1, false)),
        "the alarm fired"
    );
}
