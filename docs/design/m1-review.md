# M1 review findings

Review of the first implementation of `Host::step` (`crates/clifton-core/src/host.rs`,
commit `1cd3568`). Each bug gets a regression test that **fails before the fix**.

| ID | Bug | Invariant | Regression test | Status |
|----|-----|-----------|-----------------|--------|
| B1 | In `handle_synced` only one queued call is started. If it is read-only (I6) or fails (I5), the object is Idle with calls still queued; they wait for an unrelated new call, which then runs **before** them. Fix: keep draining the queue in order while the object is Idle. | G2 | `b1_queue_drains_after_readonly_turn` | fixed (test failed before, passes after) |
| B2 | Alarms passed to `Host::new` belong to objects with no `ObjState`; `run_alarm_turn` finds none and requeues forever. Fix: create the state before running an alarm turn. | G7 | `b2_recovered_alarm_fires` | fixed (test failed before, passes after) |
| B3 | `requeue_alarm` inserts `(now + retry, obj)` into `alarm_index` while `state.alarm` keeps the original time, so a later delete/replace removes the wrong entry and the stale retry fires. Fix: one source of truth: a per-object next fire time, mirrored exactly by the index. | G7 | `b3_deleted_alarm_does_not_fire_after_retry` | fixed (test failed before, passes after) |
| B4 | `WakeAt` is emitted only on `Tick`, so a newly set alarm never asks to be woken. Fix: emit `WakeAt(earliest)` whenever the earliest index entry changes. | G7 | `b4_wakeat_after_set_alarm` | fixed (test failed before, passes after) |
| B5 | `handle_reloaded` updates `state.alarm` from the view but not the index; an alarm whose turn was in flight during `SyncFailed` is lost. Fix: on `Reloaded`, re-derive the index entry from `view.alarm`. | G7 | `b5_alarm_survives_sync_failure` | fixed (test failed before, passes after) |
| B6 | Storage read errors are swallowed (`applied_lsn(..).unwrap_or_else(\|_\| Lsn(1))`, `alarm(..).ok().flatten()`), which would restart LSNs at 1 or forget an alarm. Fix: never guess; reply `Unavailable` (or stay `Reloading` and re-emit `Reload`). | G4, G9 | `b6_engine_read_error_is_unavailable` | fixed (test failed before, passes after) |
| B7 | Found in review of the B6 fix: a read error set a sticky `read_error` flag that only a reload cleared, and nothing triggered a reload, so one transient error made the object unavailable forever. Fix (by the maintainer): `object()` is fallible and creates no state on error, so the next input retries; creating state also makes the alarm index mirror the stored alarm. | G7, G10 | `b7_transient_read_error_recovers` | fixed |

Resolved design point: `Event::ApplyFailed` was ignored, so the engine never caught up. It now
follows the `SyncFailed` recovery path (`Reload`). Test: `i4_apply_failure_reloads`.

## Review of the acceptance tests

The nine acceptance tests pass, and the G3, G4 and G5 tests were mutation-checked by the
subagent. Three were weaker than their names: `g4_ack_implies_durable` never crashes (it
checks reply ordering, i.e. G5 again), `prop_g2_state_equals_log_replay` runs a single turn,
and `prop_g6_read_your_writes` starts from an empty state, so the overlay over a lagging
engine (I4) was never read.

The maintainer added `tests/model.rs::model_random_schedules_match`: random schedules of
calls to three objects, syncs, lagging engine applies, and crashes (with and without the
engine's state), checking every reply and every recovered state against a model. It caught
both mutants tried by hand:

| Mutant | Caught |
|--------|--------|
| reads ignore the overlay (I4) | yes |
| reply emitted at append time, before `Synced` (G4/G5) | yes (lost acked write after crash) |

These mutants become automated `mutant_*` features in M2.
