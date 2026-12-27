//! The object host: a sans-I/O state machine that runs turns and enforces the gates.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::fmt;

use clifton_storage::{Batch, LogRecord, Lsn, ObjectId, Op, ReadView, StorageError, Timestamp};

use crate::object::{Ctx, DurableObject, ObjectError};

/// Identifies one call. Chosen by the driver, unique per host lifetime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CallId(pub u64);

/// Host settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// The class this host serves. Calls to other classes fail with
    /// [`CallError::WrongClass`]. (One class per host in M1.)
    pub class: String,
    /// Delay before retrying a failed alarm turn, in milliseconds (G7).
    pub alarm_retry_ms: u64,
}

/// Something that happened outside the core.
#[derive(Debug)]
pub enum Event<Req> {
    /// A client called `object` with `request`.
    Call {
        /// The driver's id for this call; the reply carries it.
        call: CallId,
        /// The target object.
        object: ObjectId,
        /// The message.
        request: Req,
    },
    /// Every record of `object` with an LSN up to and including `upto` is durable.
    Synced {
        /// The object.
        object: ObjectId,
        /// The highest durable LSN.
        upto: Lsn,
    },
    /// Syncing `object`'s log failed. Durability of its pending records is unknown.
    SyncFailed {
        /// The object.
        object: ObjectId,
        /// What went wrong.
        error: StorageError,
    },
    /// The engine applied `object`'s record at `lsn`.
    Applied {
        /// The object.
        object: ObjectId,
        /// The applied LSN.
        lsn: Lsn,
    },
    /// The engine failed to apply `object`'s record at `lsn`.
    ApplyFailed {
        /// The object.
        object: ObjectId,
        /// The LSN that failed.
        lsn: Lsn,
        /// What went wrong.
        error: StorageError,
    },
    /// The driver finished a [`Command::Reload`]: the engine now holds exactly the
    /// object's durable log.
    Reloaded {
        /// The object.
        object: ObjectId,
    },
    /// The injected clock advanced to `now`. Time never goes backwards in events
    /// (the driver clamps a jumping clock).
    Tick {
        /// The current time.
        now: Timestamp,
    },
}

/// Something the core asks the outside world to do.
#[derive(Debug, PartialEq)]
pub enum Command<Resp> {
    /// Append `record` to the log and sync it, then report `Synced` or `SyncFailed`.
    /// The driver may combine several appends into one sync (group commit).
    Append(LogRecord),
    /// Apply a durable record to the engine, then report `Applied` or `ApplyFailed`.
    /// Per object, the driver must apply in LSN order. May be deferred.
    Apply(LogRecord),
    /// Deliver a reply to the caller. Emitted only after the gate opens (G5).
    Reply {
        /// The call being answered.
        call: CallId,
        /// The outcome.
        result: Result<Resp, CallError>,
    },
    /// Make the engine reflect exactly the durable log of `object` (re-read it and
    /// apply what is missing), then report `Reloaded`.
    Reload {
        /// The object.
        object: ObjectId,
    },
    /// The earliest time the host needs a `Tick`, or `None` if it needs none. Emitted
    /// whenever it changes; the latest `WakeAt` replaces earlier ones. A `Tick` before that
    /// time is harmless. (B9: an `Option`, so the host can say "no alarm pending".)
    WakeAt(Option<Timestamp>),
}

/// Why a call failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallError {
    /// The handler (or activation) returned an error. Nothing was written.
    Object(ObjectError),
    /// The handler panicked. Nothing was written.
    Panicked,
    /// The commit failed and **may or may not** have taken effect (the log sync
    /// failed). Retry with an idempotency key (M5).
    Indeterminate,
    /// The object is reloading after a storage failure. Nothing was written; retry.
    Unavailable,
    /// The call named a class this host does not serve. Nothing was written.
    WrongClass,
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CallError::Object(e) => write!(f, "object error: {e}"),
            CallError::Panicked => write!(f, "handler panicked"),
            CallError::Indeterminate => write!(f, "commit outcome unknown"),
            CallError::Unavailable => write!(f, "object unavailable"),
            CallError::WrongClass => write!(f, "wrong class"),
        }
    }
}

impl std::error::Error for CallError {}

/// Runs turns for every object of one class, in **strict mode** (§5.4): an object's
/// next turn starts only after its previous batch is durable.
///
/// Private fields may change; `new` and `step` are the contract.
pub struct Host<O: DurableObject> {
    config: Config,
    now: Timestamp,
    objects: BTreeMap<ObjectId, ObjState<O>>,
    /// (alarm time, object) for every object with an alarm set, ascending (G7).
    alarm_index: BTreeSet<(Timestamp, ObjectId)>,
    /// The last `WakeAt` emitted (`None`: none yet, so the first step always emits one).
    wake_sent: Option<Option<Timestamp>>,
}

/// The state of one object: its instance, log position, and turn machinery.
struct ObjState<O: DurableObject> {
    /// The in-memory instance; `None` when it must be (re)activated.
    instance: Option<O>,
    /// The next LSN this object will use (last committed + 1).
    next_lsn: Lsn,
    /// Turn status.
    mode: ObjMode<O::Response>,
    /// Committed-but-unapplied batches, in LSN order, layered over the engine (I4).
    overlay: Vec<LogRecord>,
    /// The object's durable alarm (engine + overlay).
    alarm: Option<Timestamp>,
    /// Calls queued behind the in-flight writing turn (strict mode, G2).
    queue: VecDeque<QueuedCall<O::Request>>,
}

/// Why an object is not currently running a turn.
#[allow(clippy::large_enum_variant)]
enum ObjMode<Resp> {
    /// No turn in flight; ready for the next input.
    Idle,
    /// A writing turn has been appended and is awaiting `Synced`.
    Writing {
        /// The call (or `None` for an alarm turn) being answered.
        pending_call: Option<CallId>,
        /// The reply to release once the batch is durable (G5); `None` for alarm turns.
        pending_result: Option<Resp>,
        /// The batch, appended at `pending_lsn`.
        pending_batch: Batch,
        /// The LSN of the pending batch.
        pending_lsn: Lsn,
    },
    /// The object is being reloaded after a sync failure (I3).
    Reloading,
}

/// A call waiting behind the in-flight turn.
struct QueuedCall<Req> {
    call: CallId,
    request: Req,
}

/// A [`ReadView`] that layers one object's committed-but-unapplied batches over the
/// engine (I4). Reads for other objects pass straight through.
struct LayeredReadView<'a> {
    object: &'a ObjectId,
    engine: &'a dyn ReadView,
    overlay: &'a [LogRecord],
}

impl LayeredReadView<'_> {
    /// The value of `key` as of the overlay's application, or `None` if the overlay
    /// does not mention it.
    fn overlay_get(&self, key: &[u8]) -> Option<Option<Vec<u8>>> {
        for rec in self.overlay.iter().rev() {
            for op in rec.batch.ops.iter().rev() {
                match op {
                    Op::Put { key: k, value } if k.as_slice() == key => {
                        return Some(Some(value.clone()));
                    }
                    Op::Delete { key: k } if k.as_slice() == key => {
                        return Some(None);
                    }
                    Op::DeleteRange { start, end }
                        if key >= start.as_slice() && key < end.as_slice() =>
                    {
                        return Some(None);
                    }
                    _ => {}
                }
            }
        }
        None
    }
}

impl ReadView for LayeredReadView<'_> {
    fn get(&self, object: &ObjectId, key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        if object == self.object {
            if let Some(v) = self.overlay_get(key) {
                return Ok(v);
            }
        }
        self.engine.get(object, key)
    }

    fn range(
        &self,
        object: &ObjectId,
        range: &clifton_storage::KeyRange,
        limit: usize,
    ) -> Result<Vec<clifton_storage::Entry>, StorageError> {
        if object != self.object {
            return self.engine.range(object, range, limit);
        }
        // Start from the engine's entries, then apply the overlay on top.
        let mut map: BTreeMap<Vec<u8>, Vec<u8>> = self
            .engine
            .range(object, &clifton_storage::KeyRange::all(), usize::MAX)?
            .into_iter()
            .collect();
        for rec in self.overlay {
            for op in &rec.batch.ops {
                match op {
                    Op::Put { key, value } => {
                        map.insert(key.clone(), value.clone());
                    }
                    Op::Delete { key } => {
                        map.remove(key);
                    }
                    Op::DeleteRange { start, end } => {
                        map.retain(|k, _| {
                            !(k.as_slice() >= start.as_slice() && k.as_slice() < end.as_slice())
                        });
                    }
                    _ => {}
                }
            }
        }
        let out: Vec<_> = map
            .into_iter()
            .filter(|(k, _)| clifton_storage::in_range(range, k))
            .take(limit)
            .collect();
        Ok(out)
    }

    fn alarm(&self, object: &ObjectId) -> Result<Option<Timestamp>, StorageError> {
        if object == self.object {
            for rec in self.overlay.iter().rev() {
                for op in rec.batch.ops.iter().rev() {
                    match op {
                        Op::SetAlarm(ts) => return Ok(Some(*ts)),
                        Op::DeleteAlarm => return Ok(None),
                        _ => {}
                    }
                }
            }
        }
        self.engine.alarm(object)
    }

    fn applied_lsn(&self, object: &ObjectId) -> Result<Lsn, StorageError> {
        self.engine.applied_lsn(object)
    }
}

impl<O: DurableObject> Host<O> {
    /// A host that starts at time `now`, with the alarms found by recovery
    /// (`Engine::alarms`). Run `clifton_storage::recover` before creating it: the host
    /// assumes `view.applied_lsn(o)` is each object's last committed LSN.
    pub fn new(config: Config, now: Timestamp, alarms: Vec<(ObjectId, Timestamp)>) -> Self {
        let alarm_index = alarms.into_iter().map(|(id, ts)| (ts, id)).collect();
        Self {
            config,
            now,
            objects: BTreeMap::new(),
            alarm_index,
            wake_sent: None,
        }
    }

    /// The per-object state, lazily created on first contact.
    ///
    /// On an engine read error nothing is created, so the next input simply tries
    /// again; the host never guesses an LSN or an alarm (B6).
    fn object(
        &mut self,
        id: &ObjectId,
        view: &dyn ReadView,
    ) -> Result<&mut ObjState<O>, StorageError> {
        if !self.objects.contains_key(id) {
            // Recovery has made the engine match the log, so the next LSN follows the
            // engine's applied LSN (I3).
            let next_lsn = view.applied_lsn(id)?.next();
            let alarm = view.alarm(id)?;
            // The index must mirror the stored alarm (B3): drop any entry left by a
            // retry before the state existed, then insert the stored one.
            self.alarm_index.retain(|(_, o)| o != id);
            if let Some(ts) = alarm {
                self.alarm_index.insert((ts, id.clone()));
            }
            self.objects.insert(
                id.clone(),
                ObjState {
                    instance: None,
                    next_lsn,
                    mode: ObjMode::Idle,
                    overlay: Vec::new(),
                    alarm,
                    queue: VecDeque::new(),
                },
            );
        }
        match self.objects.get_mut(id) {
            Some(state) => Ok(state),
            // Inserted just above when missing.
            None => Err(StorageError::Io("object state vanished".into())),
        }
    }

    /// Handles one event. `view` is the engine; the host layers its own
    /// committed-but-unapplied batches on top of it for reads.
    ///
    /// Deterministic: the same sequence of events against the same views produces the
    /// same commands, in the same order.
    pub fn step(
        &mut self,
        view: &dyn ReadView,
        event: Event<O::Request>,
    ) -> Vec<Command<O::Response>> {
        let mut cmds = match event {
            Event::Call {
                call,
                object,
                request,
            } => self.handle_call(view, call, object, request),
            Event::Synced { object, upto } => self.handle_synced(view, object, upto),
            Event::SyncFailed { object, error } => self.handle_sync_failed(object, error),
            Event::Applied { object, lsn } => self.handle_applied(object, lsn),
            Event::ApplyFailed {
                object,
                lsn: _,
                error: _,
            } => self.handle_apply_failed(object),
            Event::Reloaded { object } => self.handle_reloaded(view, object),
            Event::Tick { now } => self.handle_tick(now),
        };
        // After every event: run the due alarms of idle objects (an object that just became
        // idle may have one waiting, B8), then tell the driver when to tick next if that
        // changed (B4, B9).
        cmds.extend(self.fire_due(view));
        let wake = self.next_wake();
        if self.wake_sent != Some(wake) {
            self.wake_sent = Some(wake);
            cmds.push(Command::WakeAt(wake));
        }
        cmds
    }

    // ------------------------------------------------------------------
    // Events
    // ------------------------------------------------------------------

    fn handle_call(
        &mut self,
        view: &dyn ReadView,
        call: CallId,
        object: ObjectId,
        request: O::Request,
    ) -> Vec<Command<O::Response>> {
        if object.class != self.config.class {
            return vec![Command::Reply {
                call,
                result: Err(CallError::WrongClass),
            }];
        }

        let Ok(state) = self.object(&object, view) else {
            // Engine read failed: create nothing, the next call retries (B6).
            return vec![Command::Reply {
                call,
                result: Err(CallError::Unavailable),
            }];
        };
        match state.mode {
            ObjMode::Reloading => {
                return vec![Command::Reply {
                    call,
                    result: Err(CallError::Unavailable),
                }];
            }
            ObjMode::Writing { .. } => {
                // Strict mode: queue behind the in-flight turn (G2).
                state.queue.push_back(QueuedCall { call, request });
                return Vec::new();
            }
            ObjMode::Idle => {}
        }

        self.run_call_turn(view, &object, call, request)
    }

    fn handle_synced(
        &mut self,
        view: &dyn ReadView,
        object: ObjectId,
        upto: Lsn,
    ) -> Vec<Command<O::Response>> {
        let Some(state) = self.objects.get_mut(&object) else {
            return Vec::new();
        };

        let old_mode = std::mem::replace(&mut state.mode, ObjMode::Idle);
        let (pending_call, pending_result, pending_batch, pending_lsn) = match old_mode {
            ObjMode::Writing {
                pending_call,
                pending_result,
                pending_batch,
                pending_lsn,
            } => (pending_call, pending_result, pending_batch, pending_lsn),
            other => {
                state.mode = other;
                return Vec::new();
            }
        };

        if upto < pending_lsn {
            // Its own batch is not yet durable; keep waiting (G4, G5).
            state.mode = ObjMode::Writing {
                pending_call,
                pending_result,
                pending_batch,
                pending_lsn,
            };
            return Vec::new();
        }

        // Commit: record the LSN, move the batch into the overlay, update the alarm.
        state.next_lsn = pending_lsn.next();
        let record = LogRecord {
            object: object.clone(),
            lsn: pending_lsn,
            batch: pending_batch.clone(),
        };
        state.overlay.push(record.clone());
        let (old_alarm, new_alarm) = {
            let mut new = state.alarm;
            for op in &pending_batch.ops {
                match op {
                    Op::SetAlarm(ts) => new = Some(*ts),
                    Op::DeleteAlarm => new = None,
                    _ => {}
                }
            }
            let old = state.alarm;
            // state.alarm is updated by update_alarm below (single source of truth, B3).
            (old, new)
        };

        let mut cmds = Vec::new();
        if let (Some(cid), Some(result)) = (pending_call, pending_result) {
            cmds.push(Command::Reply {
                call: cid,
                result: Ok(result),
            });
        }
        // Ask the driver to apply this durable record to the engine (may lag, I4).
        cmds.push(Command::Apply(record));

        // Keep the alarm index in sync with the committed alarm (G7). `step` emits the
        // WakeAt (B4, B9).
        self.update_alarm(&object, old_alarm, new_alarm);

        // Drain queued calls while the object is Idle (strict mode, G2). A read-only
        // or failed turn returns the object to Idle; we must keep draining (B1).
        loop {
            let next = {
                let state = match self.objects.get_mut(&object) {
                    Some(s) => s,
                    None => break,
                };
                if !matches!(state.mode, ObjMode::Idle) {
                    break;
                }
                state.queue.pop_front()
            };
            let Some(next) = next else { break };
            cmds.extend(self.run_call_turn(view, &object, next.call, next.request));
        }
        cmds
    }

    fn handle_sync_failed(
        &mut self,
        object: ObjectId,
        error: StorageError,
    ) -> Vec<Command<O::Response>> {
        let _ = error;
        self.poison_object(object)
    }

    /// Shared recovery path for [`Event::SyncFailed`] (I3) and
    /// [`Event::ApplyFailed`] (i4): reply [`CallError::Indeterminate`] to any
    /// in-flight writing turn, [`CallError::Unavailable`] to queued calls, drop
    /// the instance and overlay, and emit [`Command::Reload`].
    fn poison_object(&mut self, object: ObjectId) -> Vec<Command<O::Response>> {
        let Some(state) = self.objects.get_mut(&object) else {
            return Vec::new();
        };

        let mut cmds = Vec::new();
        if let ObjMode::Writing {
            pending_call: Some(cid),
            ..
        } = &state.mode
        {
            cmds.push(Command::Reply {
                call: *cid,
                result: Err(CallError::Indeterminate),
            });
        }

        // Poison: reject queued calls, drop instance and overlay, reload (I3).
        for QueuedCall { call, .. } in state.queue.drain(..) {
            cmds.push(Command::Reply {
                call,
                result: Err(CallError::Unavailable),
            });
        }
        state.instance = None;
        state.overlay.clear();
        state.mode = ObjMode::Reloading;
        cmds.push(Command::Reload { object });
        cmds
    }

    /// Handles [`Event::ApplyFailed`] the same way as [`Event::SyncFailed`]'s
    /// recovery path: the engine is out of sync with the durable log, so the
    /// object must reload (i4).
    fn handle_apply_failed(&mut self, object: ObjectId) -> Vec<Command<O::Response>> {
        self.poison_object(object)
    }

    fn handle_applied(&mut self, object: ObjectId, lsn: Lsn) -> Vec<Command<O::Response>> {
        if let Some(state) = self.objects.get_mut(&object) {
            state.overlay.retain(|r| r.lsn != lsn);
        }
        Vec::new()
    }

    fn handle_reloaded(
        &mut self,
        view: &dyn ReadView,
        object: ObjectId,
    ) -> Vec<Command<O::Response>> {
        let Some(state) = self.objects.get_mut(&object) else {
            return Vec::new();
        };
        // The engine now reflects the durable log: adopt its position (I3).
        // If reads fail, stay in Reloading and re-emit Reload (B6).
        let lsn = match view.applied_lsn(&object) {
            Ok(l) => l.next(),
            Err(_) => {
                state.mode = ObjMode::Reloading;
                return vec![Command::Reload { object }];
            }
        };
        let new_alarm = match view.alarm(&object) {
            Ok(a) => a,
            Err(_) => {
                state.mode = ObjMode::Reloading;
                return vec![Command::Reload { object }];
            }
        };
        state.next_lsn = lsn;
        state.overlay.clear();
        state.mode = ObjMode::Idle;
        state.instance = None; // rebuilt state; drop the (possibly stale) instance

        // Rebuild the alarm index from the engine (B5). We cannot use
        // update_alarm here because the index may be empty even when
        // state.alarm matches: handle_tick removes the entry before the
        // turn commits, and a SyncFailed means it was never re-inserted.
        let cmds = Vec::new();
        // Remove any stale entry for this object.
        if let Some(ts) = state.alarm {
            self.alarm_index.remove(&(ts, object.clone()));
        }
        state.alarm = new_alarm;
        if let Some(ts) = new_alarm {
            self.alarm_index.insert((ts, object.clone()));
        }
        // `step` emits the WakeAt (B4, B9).
        cmds
    }

    fn handle_tick(&mut self, now: Timestamp) -> Vec<Command<O::Response>> {
        // Time never goes backwards (the Event::Tick contract); due alarms run in `step`.
        self.now = self.now.max(now);
        Vec::new()
    }

    // ------------------------------------------------------------------
    // Turns
    // ------------------------------------------------------------------

    /// Runs one call turn. The object must be `Idle`.
    fn run_call_turn(
        &mut self,
        view: &dyn ReadView,
        object: &ObjectId,
        call: CallId,
        request: O::Request,
    ) -> Vec<Command<O::Response>> {
        // Build the layered view from a snapshot of the overlay, so we can mutate
        // `self.objects` (the instance) while reading through it.
        let overlay = self
            .objects
            .get(object)
            .map(|s| s.overlay.clone())
            .unwrap_or_default();
        let lv = LayeredReadView {
            object,
            engine: view,
            overlay: &overlay,
        };

        // Activate if needed.
        let Some(state) = self.objects.get_mut(object) else {
            return self.unavailable(call);
        };
        if state.instance.is_none() {
            let ctx = Ctx::new(object, &lv, self.now);
            match O::activate(&ctx) {
                Ok(inst) => state.instance = Some(inst),
                Err(e) => {
                    return vec![Command::Reply {
                        call,
                        result: Err(CallError::Object(e)),
                    }];
                }
            }
        }

        // Run the handler, catching panics (I5).
        let mut ctx = Ctx::new(object, &lv, self.now);
        let (res, batch) = match self.objects.get_mut(object) {
            Some(state) => {
                let Some(inst) = state.instance.as_mut() else {
                    return self.unavailable(call);
                };
                let r = catch_run(|| inst.handle(&mut ctx, request));
                (r, ctx.into_batch())
            }
            None => return self.unavailable(call),
        };

        match res {
            Ok(Ok(resp)) => {
                if batch.is_empty() {
                    // Read-only turn: no append, no LSN (I6).
                    vec![Command::Reply {
                        call,
                        result: Ok(resp),
                    }]
                } else {
                    self.commit(object, Some(call), Some(resp), batch)
                }
            }
            Ok(Err(e)) => {
                // Failed turn: drop the instance so it reactivates (I5).
                self.drop_instance(object);
                vec![Command::Reply {
                    call,
                    result: Err(CallError::Object(e)),
                }]
            }
            Err(()) => {
                // Panicked turn: drop the instance (I5).
                self.drop_instance(object);
                vec![Command::Reply {
                    call,
                    result: Err(CallError::Panicked),
                }]
            }
        }
    }

    /// Runs one alarm turn. The object must be `Idle`. The alarm has already been
    /// removed from the index by the caller.
    fn run_alarm_turn(
        &mut self,
        view: &dyn ReadView,
        object: &ObjectId,
    ) -> Vec<Command<O::Response>> {
        // Ensure state exists, creating it if this is a recovered alarm (B2). If the
        // engine read fails, nothing is created and the alarm is retried (B6, G7).
        if self.object(object, view).is_err() {
            self.requeue_alarm(object);
            return Vec::new();
        }

        let overlay = self
            .objects
            .get(object)
            .map(|s| s.overlay.clone())
            .unwrap_or_default();
        let lv = LayeredReadView {
            object,
            engine: view,
            overlay: &overlay,
        };

        // Activate if needed.
        let Some(state) = self.objects.get_mut(object) else {
            // Should not happen: self.object() just created the state above.
            self.requeue_alarm(object);
            return Vec::new();
        };
        if state.instance.is_none() {
            let ctx = Ctx::new(object, &lv, self.now);
            match O::activate(&ctx) {
                Ok(inst) => state.instance = Some(inst),
                Err(_e) => {
                    // Retry later (at-least-once, G7).
                    self.requeue_alarm(object);
                    return Vec::new();
                }
            }
        }

        let mut ctx = Ctx::new(object, &lv, self.now);
        ctx.delete_alarm(); // stage the deletion before the handler runs (I8)
        let (res, batch) = match self.objects.get_mut(object) {
            Some(state) => {
                let Some(inst) = state.instance.as_mut() else {
                    self.requeue_alarm(object);
                    return Vec::new();
                };
                let r = catch_run(|| inst.alarm(&mut ctx));
                (r, ctx.into_batch())
            }
            None => {
                self.requeue_alarm(object);
                return Vec::new();
            }
        };

        match res {
            Ok(Ok(())) => self.commit(object, None, None, batch),
            Ok(Err(_)) | Err(()) => {
                // Failed alarm turn: drop the instance and retry (G7).
                self.drop_instance(object);
                self.requeue_alarm(object);
                Vec::new()
            }
        }
    }

    /// Appends a non-empty batch, transitioning the object to `Writing`.
    fn commit(
        &mut self,
        object: &ObjectId,
        pending_call: Option<CallId>,
        result: Option<O::Response>,
        batch: Batch,
    ) -> Vec<Command<O::Response>> {
        let Some(state) = self.objects.get_mut(object) else {
            // The object always exists here (created on first contact); if it does
            // not, there is nothing to commit to (G1 is not violated).
            return Vec::new();
        };
        let lsn = state.next_lsn;
        state.next_lsn = lsn.next();
        state.mode = ObjMode::Writing {
            pending_call,
            pending_result: result,
            pending_batch: batch.clone(),
            pending_lsn: lsn,
        };
        vec![Command::Append(LogRecord {
            object: object.clone(),
            lsn,
            batch,
        })]
    }

    /// Drops an object's in-memory instance so it reactivates on the next input (I5).
    fn drop_instance(&mut self, object: &ObjectId) {
        if let Some(state) = self.objects.get_mut(object) {
            state.instance = None;
        }
    }

    /// A [`Command::Reply`] carrying [`CallError::Unavailable`].
    fn unavailable(&self, call: CallId) -> Vec<Command<O::Response>> {
        vec![Command::Reply {
            call,
            result: Err(CallError::Unavailable),
        }]
    }

    /// Re-queues a failed alarm turn for `alarm_retry_ms` from now (I8, G7).
    fn requeue_alarm(&mut self, object: &ObjectId) {
        let retry = Timestamp(self.now.0.saturating_add(self.config.alarm_retry_ms));
        let old_alarm = self.objects.get(object).and_then(|s| s.alarm);
        // Keep state.alarm in sync with the index (B3).
        self.update_alarm(object, old_alarm, Some(retry));
    }

    /// Updates `state.alarm` and the alarm index for `object` (B3: one source of truth).
    fn update_alarm(
        &mut self,
        object: &ObjectId,
        old_alarm: Option<Timestamp>,
        new_alarm: Option<Timestamp>,
    ) {
        if old_alarm == new_alarm {
            return;
        }
        if let Some(ts) = old_alarm {
            self.alarm_index.remove(&(ts, object.clone()));
        }
        if let Some(ts) = new_alarm {
            self.alarm_index.insert((ts, object.clone()));
        }
        if let Some(state) = self.objects.get_mut(object) {
            state.alarm = new_alarm;
        }
    }

    /// Whether `object` is running or reloading (its due alarm must wait, B8).
    fn is_busy(&self, object: &ObjectId) -> bool {
        self.objects
            .get(object)
            .is_some_and(|s| !matches!(s.mode, ObjMode::Idle))
    }

    /// Runs the alarm turn of every **idle** object whose alarm is due (G7). A due alarm of a
    /// busy object stays in the index and runs at the end of the step that makes the object
    /// idle again (B8), never by spinning on ticks.
    fn fire_due(&mut self, view: &dyn ReadView) -> Vec<Command<O::Response>> {
        let now = self.now;
        let due: Vec<(Timestamp, ObjectId)> = self
            .alarm_index
            .iter()
            .take_while(|(ts, _)| *ts <= now)
            .filter(|(_, o)| !self.is_busy(o))
            .cloned()
            .collect();
        let mut cmds = Vec::new();
        for (ts, object) in due {
            // An earlier alarm turn in this loop cannot have changed this object's entry:
            // each object has one entry. Check anyway, so a stale entry is never run twice.
            if !self.alarm_index.contains(&(ts, object.clone())) || self.is_busy(&object) {
                continue;
            }
            self.alarm_index.remove(&(ts, object.clone()));
            cmds.extend(self.run_alarm_turn(view, &object));
        }
        cmds
    }

    /// The time of the next `Tick` the host needs: the earliest alarm that is in the future, or
    /// due on an idle object. Due alarms of busy objects need no tick (B8).
    fn next_wake(&self) -> Option<Timestamp> {
        self.alarm_index
            .iter()
            .find(|(ts, o)| *ts > self.now || !self.is_busy(o))
            .map(|(ts, _)| *ts)
    }
}

/// Runs `f`, catching a panic and mapping it to `Err(())` (I5). Allowed by I5 and the
/// `clippy.toml` for this crate.
fn catch_run<F: FnOnce() -> R, R>(f: F) -> Result<R, ()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|_| ())
}
