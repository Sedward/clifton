# M1 interfaces (draft for review)

Status: **accepted** (decision D10 in `ARCHITECTURE.md`). The code is in `crates/clifton-storage/src/{lib,types}.rs`
and `crates/clifton-core/src/{lib,object,host}.rs`. It compiles; bodies are `todo!("M1")`.

M1 = `clifton-core` in strict mode + `MemEngine` + `MemLog` + recovery, tested with
property tests. No simulator yet (M2), no real disk yet (M2), no pipelining (M3).

## The shape in one picture

```
            Event::Call ─┐                       ┌─► Command::Reply   (to the client)
          Event::Synced ─┤                       ├─► Command::Append  (driver: LogStore::append + sync)
          Event::Applied ┤   Host<O>::step(view) ├─► Command::Apply   (driver: Engine::apply, may lag)
         Event::Reloaded ┤   (pure, no I/O)      ├─► Command::Reload  (driver: rebuild engine from log)
            Event::Tick ─┘          │            └─► Command::WakeAt  (driver: timer)
                                    │ reads only
                               &dyn ReadView  (the engine, with the host's overlay on top)
```

The driver owns the `LogStore` and the `Engine`. The core owns the turn logic, the gates,
the overlay of committed-but-unapplied batches and the alarm index.

## Decisions to review

**I1. Storage traits are synchronous and driver-side.** `ARCHITECTURE.md` §7.1 sketched
`LogStore` returning an `OpId`. Here it is synchronous, and asynchrony lives in the
*driver*: the simulator decides when (and whether) `Synced` arrives. The core never calls
`LogStore` or `Engine::apply`. This keeps the traits simple to implement and to fake.
*Accepted; §7.1 updated.*

**I2. `append` + `sync`, the fsync model.** `append` only buffers; `sync` makes everything
appended durable. This mirrors `write` + `fsync` exactly, so the simulated disk models it
directly (A1, A2), and group commit is "many appends, one sync".

**I3. A failed sync poisons the object ("fsyncgate").** After `SyncFailed`, the pending
batch may or may not be durable (PostgreSQL learned this the hard way in 2018). So the host:
1. replies `CallError::Indeterminate` to the pending turn, and `Unavailable` to queued calls;
2. drops the instance and the object's overlay;
3. emits `Reload`; the driver rebuilds the engine from what is *actually* durable;
4. on `Reloaded`, resumes, with the next LSN taken from `view.applied_lsn`.

It never retries the sync and assumes success. A good first blog post.

**I4. Reads see the overlay.** Engine apply is lazy (§7.1), so a committed batch may not be
in the engine yet. The host keeps committed-but-unapplied batches per object and layers them
over the engine when it builds a turn's `Ctx`. `Event::Applied` lets it drop them. This also
means the engine can lag arbitrarily, which the simulator will exploit.

**I5. Any failed turn drops the instance.** If a handler returns `Err`, panics, or its commit
fails, its batch is discarded, but it may already have changed its own struct fields. Those
fields would now disagree with storage, so the host drops the instance and calls `activate`
again on the next input. (Panics are caught with `std::panic::catch_unwind`.)

**I6. Read-only turns don't touch the log.** In strict mode every earlier batch is already
durable when a turn starts, so a turn with an empty batch can reply at once (G5 still holds)
and uses no LSN. In M3 (pipelining) this changes: it must wait for earlier pending batches.

**I7. One class per host in M1.** `Host<O: DurableObject>` is generic over one class. A
registry of classes needs message encoding (open question 4), so it waits. Storage is shared
across classes, because `ObjectId` includes the class name.

**I8. Alarm turns.** Before `alarm()` runs, the host stages `DeleteAlarm`; the handler can
`set_alarm` again. A failed alarm turn is retried after `alarm_retry_ms` (G7 is
at-least-once). The host keeps a deterministic alarm index (`BTreeSet<(Timestamp, ObjectId)>`)
and emits `WakeAt` for the earliest alarm.

**I9. Requests and responses are Rust values in M1**, not bytes. The codec comes with the
class registry and the Python client.

**I10. `Ctx` holds `&dyn ReadView`.** That keeps the user trait non-generic
(`fn handle(&mut self, ctx: &mut Ctx<'_>, ...)`). Trade-off: Aeneas handles trait objects
poorly, so the parts we translate to Lean later are the host's gate logic, not `Ctx`.

**I11. Errors.** No `thiserror` dependency. `CallError::Indeterminate` is named for what it
means to the caller: the outcome is unknown, retry with an idempotency key.

## Not in M1

Pipelining and group commit across objects (M3); eviction of idle objects (instances stay in
memory); idempotency keys (M5); epochs in `LogRecord` (M7); the on-disk record format (M2).

## M1 acceptance criteria (the task for the subagent)

Implement, without changing any public signature in the files above (propose changes in the
report instead):

1. `MemEngine` and `MemLog` in `clifton-storage` (module `mem`), using `BTreeMap`s.
   `MemLog` tracks synced vs buffered records and has a test-only `crash()` that drops
   buffered records, plus a way to make the next `sync` fail.
2. `recover`, `Ctx`, and `Host::step` as documented.
3. Tests, named after invariants:
   - `prop_g2_state_equals_log_replay`: for random call sequences against a test object,
     the engine after applying all records equals replaying the log into a fresh `MemEngine`.
   - `prop_g6_read_your_writes`: random sequences of put/delete/delete_range/get/list
     inside one turn match a `BTreeMap` model.
   - `g3_failed_turn_writes_nothing`: handler error and handler panic.
   - `g4_ack_implies_durable`: every `Reply(Ok)` follows the `Synced` that covers its LSN.
   - `g5_no_reply_before_sync`: no reply for a writing turn is emitted before `Synced`.
   - `i3_sync_failure_poisons_object`: `Indeterminate`, `Unavailable`, `Reload`, then recovery.
   - `prop_g8_recovery_deterministic_and_idempotent` (with `MemLog::crash`).
   - `g7_alarm_fires_and_retries`.
   - `i5_failed_turn_reactivates`.
4. Adds `proptest` as a dev-dependency (reason: property tests, §11.1).
5. All four checks in `AGENTS.md` pass.
