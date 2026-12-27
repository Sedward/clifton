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

Open design point: `Event::ApplyFailed` is ignored. Reads stay correct because the overlay
keeps the record, but the engine never catches up. Proposal: treat it like `SyncFailed`'s
recovery path and emit `Reload`.
