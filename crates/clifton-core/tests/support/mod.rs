//! Reusable test driver for [`Host`], plus simple test objects: [`Counter`],
//! [`AlarmObj`], and [`KvObj`] (for property tests).
//!
//! The driver owns a `Host<O>`, a `MemEngine`, a `MemLog`, and the current time.
//! It executes commands emitted by the host against the in-memory storage and
//! records every command and event in an ordered `trace: Vec<String>` so that
//! tests can assert gate ordering (G4, G5).

#![allow(clippy::unwrap_used)]
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::fmt::Debug;

use clifton_core::{
    CallError, CallId, Command, Config, Ctx, DurableObject, Event, Host, ObjectError, ObjectId,
};
use clifton_storage::mem::{MemEngine, MemLog};
use clifton_storage::{Engine, LogRecord, LogStore, Timestamp};

// ---------------------------------------------------------------------------
// Driver
// ---------------------------------------------------------------------------

/// Drives a [`Host<O>`] against in-memory storage, collecting replies and a
/// command/event trace.  Pending syncs and applies are **not** executed
/// automatically: call [`sync_all`](Driver::sync_all),
/// [`apply_all`](Driver::apply_all), or [`run_until_quiet`](Driver::run_until_quiet).
pub struct Driver<O: DurableObject> {
    host: Host<O>,
    engine: MemEngine,
    log: MemLog,
    #[allow(dead_code)]
    now: Timestamp,
    class_name: String,
    /// Every reply the host has emitted so far, in order.
    pub replies: Vec<(CallId, Result<O::Response, CallError>)>,
    /// Objects whose appended records have not yet been synced.
    pending_syncs: BTreeSet<ObjectId>,
    /// Records that the host wants applied (may lag behind the log, I4).
    pending_applies: Vec<LogRecord>,
    /// Latest [`Command::WakeAt`].
    wake: Option<Timestamp>,
    /// When true, the next engine apply fails with an injected error.
    fail_next_apply: bool,
    /// Every command emitted by the host (`"C:…"`) and every event fed to it
    /// (`"E:…"`), in order, `Debug`-formatted.
    pub trace: Vec<String>,
}

impl<O: DurableObject> Driver<O>
where
    O::Request: Debug,
    O::Response: Debug,
{
    /// Creates a driver for a host serving `class_name`, at time 0, with no alarms.
    pub fn new(class_name: &str) -> Self {
        Self::new_with_alarms(class_name, Timestamp(0), vec![])
    }

    /// Creates a driver with explicit alarms (for testing recovery, B2).
    pub fn new_with_alarms(
        class_name: &str,
        now: Timestamp,
        alarms: Vec<(ObjectId, Timestamp)>,
    ) -> Self {
        let config = Config {
            class: class_name.to_string(),
            alarm_retry_ms: 1000,
        };
        let engine = MemEngine::new();
        let host = Host::new(config, now, alarms);
        Self {
            host,
            engine,
            log: MemLog::new(),
            now,
            class_name: class_name.to_string(),
            replies: Vec::new(),
            pending_syncs: BTreeSet::new(),
            pending_applies: Vec::new(),
            wake: None,
            trace: Vec::new(),
            fail_next_apply: false,
        }
    }

    /// Simulates a process crash and restart: unsynced log records are lost, every
    /// in-flight call is forgotten (its caller never gets a reply), and a new host is
    /// started after recovery. With `keep_engine`, the engine keeps what it applied
    /// (it only ever applied durable records); otherwise it starts empty and is
    /// rebuilt from the log alone (G4, G8).
    pub fn crash_and_restart(&mut self, keep_engine: bool) {
        self.log.crash();
        if !keep_engine {
            self.engine = MemEngine::new();
        }
        clifton_storage::recover(&mut self.engine, &self.log).unwrap();
        let alarms = self.engine.alarms().unwrap();
        let config = Config {
            class: self.class_name.clone(),
            alarm_retry_ms: 1000,
        };
        self.host = Host::new(config, self.now, alarms);
        self.pending_syncs.clear();
        self.pending_applies.clear();
        self.fail_next_apply = false;
        self.trace.push("E:crash_and_restart".into());
    }

    /// Feeds an [`Event::Call`] to the host and processes the resulting commands.
    /// `object_key` is the key part of the [`ObjectId`]; the class is the one the
    /// driver was created with.
    pub fn call(&mut self, call: u64, object_key: &[u8], req: O::Request) {
        let object = ObjectId::new(&self.class_name, object_key.to_vec());
        let event = Event::Call {
            call: CallId(call),
            object,
            request: req,
        };
        self.feed_event(event);
    }

    /// Makes the next [`MemLog::sync`] fail with an injected I/O error.
    #[allow(dead_code)]
    pub fn fail_next_sync(&mut self) {
        self.log.set_next_sync_fails();
    }

    /// Makes the next engine apply fail with an injected error.
    #[allow(dead_code)]
    pub fn fail_next_apply(&mut self) {
        self.fail_next_apply = true;
    }

    /// Calls [`MemLog::sync`]; on success feeds [`Event::Synced`] for every object
    /// with pending appends, on failure feeds [`Event::SyncFailed`].
    pub fn sync_all(&mut self) {
        let objects: Vec<ObjectId> = self.pending_syncs.iter().cloned().collect();
        if objects.is_empty() {
            return;
        }
        self.pending_syncs.clear();

        match self.log.sync() {
            Ok(()) => {
                for object in objects {
                    let tail = self.log.tail(&object).unwrap();
                    let event = Event::Synced { object, upto: tail };
                    self.feed_event(event);
                }
            }
            Err(error) => {
                for object in objects {
                    let event = Event::SyncFailed {
                        object,
                        error: error.clone(),
                    };
                    self.feed_event(event);
                }
            }
        }
    }

    /// Applies every pending record to the engine in order, feeding
    /// [`Event::Applied`] or [`Event::ApplyFailed`] for each.
    pub fn apply_all(&mut self) {
        let records: Vec<LogRecord> = std::mem::take(&mut self.pending_applies);
        for record in records {
            if self.fail_next_apply {
                self.fail_next_apply = false;
                let event = Event::ApplyFailed {
                    object: record.object,
                    lsn: record.lsn,
                    error: clifton_storage::StorageError::Io("injected apply fault".into()),
                };
                self.feed_event(event);
                continue;
            }
            match self.engine.apply(&record) {
                Ok(()) => {
                    let event = Event::Applied {
                        object: record.object,
                        lsn: record.lsn,
                    };
                    self.feed_event(event);
                }
                Err(error) => {
                    let event = Event::ApplyFailed {
                        object: record.object,
                        lsn: record.lsn,
                        error,
                    };
                    self.feed_event(event);
                }
            }
        }
    }

    /// Feeds an [`Event::Tick`] at `now`, advancing the host's clock.
    #[allow(dead_code)]
    pub fn tick(&mut self, now: Timestamp) {
        self.now = now;
        let event = Event::Tick { now };
        self.feed_event(event);
    }

    /// Returns the latest [`Command::WakeAt`] value, if any.
    #[allow(dead_code)]
    pub fn wake(&self) -> Option<Timestamp> {
        self.wake
    }

    /// A reference to the engine for state comparisons.
    #[allow(dead_code)]
    pub fn engine(&self) -> &MemEngine {
        &self.engine
    }

    /// A reference to the log for inspecting durable records.
    #[allow(dead_code)]
    pub fn log(&self) -> &MemLog {
        &self.log
    }

    /// Repeats [`sync_all`](Self::sync_all) + [`apply_all`](Self::apply_all) until
    /// nothing is pending.
    pub fn run_until_quiet(&mut self) {
        loop {
            let pending_sync = !self.pending_syncs.is_empty();
            let pending_apply = !self.pending_applies.is_empty();
            if !pending_sync && !pending_apply {
                break;
            }
            if pending_sync {
                self.sync_all();
            }
            if pending_apply {
                self.apply_all();
            }
        }
    }

    // ------------------------------------------------------------------
    // Internals
    // ------------------------------------------------------------------

    /// Feeds one event to the host, traces it, then processes every command.
    fn feed_event(&mut self, event: Event<O::Request>) {
        self.trace.push(format!("E:{event:?}"));
        let cmds = self.host.step(&self.engine, event);
        self.process_commands(cmds);
    }

    /// Executes or queues every command the host emitted.
    fn process_commands(&mut self, cmds: Vec<Command<O::Response>>) {
        for cmd in cmds {
            self.trace.push(format!("C:{cmd:?}"));
            match cmd {
                Command::Append(record) => {
                    self.log.append(&record).unwrap();
                    self.pending_syncs.insert(record.object);
                }
                Command::Apply(record) => {
                    self.pending_applies.push(record);
                }
                Command::Reply { call, result } => {
                    self.replies.push((call, result));
                }
                Command::Reload { object } => {
                    // Simulate a crash so only synced records survive (I3).
                    self.log.crash();
                    // Rebuild the engine from the surviving log.
                    clifton_storage::recover(&mut self.engine, &self.log).unwrap();
                    // Tell the host it can continue.
                    let event = Event::Reloaded { object };
                    self.feed_event(event);
                }
                Command::WakeAt(ts) => {
                    self.wake = Some(ts);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Counter – a simple test object
// ---------------------------------------------------------------------------

/// Requests for the [`Counter`] durable object.
#[derive(Debug)]
pub enum CounterRequest {
    /// Increment the counter by 1 and return the new value.
    Incr,
    /// Return the current value without changing it.
    Get,
}

/// A counter that stores its value big-endian under key `b"n"`.
pub struct Counter;

impl DurableObject for Counter {
    type Request = CounterRequest;
    type Response = u64;

    fn activate(_ctx: &Ctx<'_>) -> Result<Self, ObjectError> {
        Ok(Counter)
    }

    fn handle(
        &mut self,
        ctx: &mut Ctx<'_>,
        req: Self::Request,
    ) -> Result<Self::Response, ObjectError> {
        let key = b"n";
        match req {
            CounterRequest::Incr => {
                let current = read_u64(ctx, key)?;
                let next = current + 1;
                ctx.put(key, &next.to_be_bytes());
                Ok(next)
            }
            CounterRequest::Get => read_u64(ctx, key),
        }
    }
}

/// Reads a big-endian `u64` from `key`, defaulting to 0 if absent.
fn read_u64(ctx: &Ctx<'_>, key: &[u8]) -> Result<u64, ObjectError> {
    let val = match ctx.get(key)? {
        Some(v) => {
            let mut arr = [0u8; 8];
            let len = v.len().min(8);
            arr[8 - len..].copy_from_slice(&v[v.len() - len..]);
            u64::from_be_bytes(arr)
        }
        None => 0,
    };
    Ok(val)
}

// ---------------------------------------------------------------------------
// AlarmObj – a test object for alarm-related tests (B2-B5)
// ---------------------------------------------------------------------------

/// Requests for the [`AlarmObj`] durable object.
#[derive(Debug)]
pub enum AlarmObjRequest {
    /// Set an alarm at the given time.
    SetAlarm(Timestamp),
    /// Delete any existing alarm.
    DeleteAlarm,
    /// Set the "fail next alarm" flag (the next alarm turn fails).
    SetFailNextAlarm,
    /// Clear the "fail next alarm" flag.
    ClearFailFlag,
    /// Return alarm metadata: (alarm_count, fail_next_alarm).
    Get,
}

/// An object for testing alarms. The alarm handler records each firing under
/// `b"alarm_count"` and can be made to fail by writing `b"1"` under `b"fail"`.
pub struct AlarmObj;

impl DurableObject for AlarmObj {
    type Request = AlarmObjRequest;
    type Response = (u64, bool);

    fn activate(_ctx: &Ctx<'_>) -> Result<Self, ObjectError> {
        Ok(AlarmObj)
    }

    fn handle(
        &mut self,
        ctx: &mut Ctx<'_>,
        req: Self::Request,
    ) -> Result<Self::Response, ObjectError> {
        match req {
            AlarmObjRequest::SetAlarm(ts) => {
                ctx.set_alarm(ts);
                Ok((read_u64(ctx, b"alarm_count")?, read_u64(ctx, b"fail")? != 0))
            }
            AlarmObjRequest::DeleteAlarm => {
                ctx.delete_alarm();
                Ok((read_u64(ctx, b"alarm_count")?, read_u64(ctx, b"fail")? != 0))
            }
            AlarmObjRequest::SetFailNextAlarm => {
                ctx.put(b"fail", &1u64.to_be_bytes());
                Ok((read_u64(ctx, b"alarm_count")?, true))
            }
            AlarmObjRequest::ClearFailFlag => {
                ctx.put(b"fail", &0u64.to_be_bytes());
                Ok((read_u64(ctx, b"alarm_count")?, false))
            }
            AlarmObjRequest::Get => {
                Ok((read_u64(ctx, b"alarm_count")?, read_u64(ctx, b"fail")? != 0))
            }
        }
    }

    fn alarm(&mut self, ctx: &mut Ctx<'_>) -> Result<(), ObjectError> {
        if read_u64(ctx, b"fail")? != 0 {
            // Do NOT clear the fail flag here: on Err the batch is discarded (G3).
            Err(ObjectError::App("alarm failed".into()))
        } else {
            let count = read_u64(ctx, b"alarm_count")? + 1;
            ctx.put(b"alarm_count", &count.to_be_bytes());
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// KvObj – a key-value object for property tests
// ---------------------------------------------------------------------------

/// One operation within a [`KvObj`] turn.
#[derive(Clone, Debug)]
pub enum KvOp {
    /// Set `key` to `value`.
    Put { key: Vec<u8>, value: Vec<u8> },
    /// Remove `key`.
    Delete { key: Vec<u8> },
    /// Remove keys in `[start, end)`.
    DeleteRange { start: Vec<u8>, end: Vec<u8> },
    /// Read `key`.
    Get { key: Vec<u8> },
    /// List keys in `[start, end)`, up to `limit`.
    List {
        start: Vec<u8>,
        end: Vec<u8>,
        limit: usize,
    },
    /// Return an error (tests G3).
    Fail,
    /// Panic (tests G3).
    Panic,
}

/// The result of one [`KvOp`] within a turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KvResult {
    /// Result of [`KvOp::Get`].
    Get(Option<Vec<u8>>),
    /// Result of [`KvOp::List`].
    List(Vec<(Vec<u8>, Vec<u8>)>),
    /// Result of a write op or a no-op.
    Ok,
}

/// A key-value durable object whose [`Request`] is a list of [`KvOp`]s. Useful for
/// property tests: a single turn can mix reads and writes, and the results can be
/// compared against a local [`std::collections::BTreeMap`] model (G6).
pub struct KvObj;

impl DurableObject for KvObj {
    type Request = Vec<KvOp>;
    type Response = Vec<KvResult>;

    fn activate(_ctx: &Ctx<'_>) -> Result<Self, ObjectError> {
        Ok(KvObj)
    }

    fn handle(
        &mut self,
        ctx: &mut Ctx<'_>,
        ops: Self::Request,
    ) -> Result<Self::Response, ObjectError> {
        let mut results = Vec::with_capacity(ops.len());
        for op in ops {
            match op {
                KvOp::Put { key, value } => {
                    ctx.put(&key, &value);
                    results.push(KvResult::Ok);
                }
                KvOp::Delete { key } => {
                    ctx.delete(&key);
                    results.push(KvResult::Ok);
                }
                KvOp::DeleteRange { start, end } => {
                    ctx.delete_range(&start, &end);
                    results.push(KvResult::Ok);
                }
                KvOp::Get { key } => {
                    let val = ctx.get(&key)?;
                    results.push(KvResult::Get(val));
                }
                KvOp::List { start, end, limit } => {
                    use std::ops::Bound;
                    let range = clifton_storage::KeyRange {
                        start: if start.is_empty() {
                            Bound::Unbounded
                        } else {
                            Bound::Included(start.clone())
                        },
                        end: if end.is_empty() {
                            Bound::Unbounded
                        } else {
                            Bound::Excluded(end.clone())
                        },
                    };
                    let entries = ctx.list(&range, limit)?;
                    results.push(KvResult::List(entries));
                }
                KvOp::Fail => {
                    return Err(ObjectError::App("injected failure".into()));
                }
                KvOp::Panic => {
                    panic!("injected panic");
                }
            }
        }
        Ok(results)
    }
}

/// Apply a list of [`KvOp`]s to a local [`std::collections::BTreeMap`] model and
/// return the expected results. Used as the oracle for read-your-writes (G6).
pub fn model_kv_ops(ops: &[KvOp]) -> Vec<KvResult> {
    let mut map: std::collections::BTreeMap<Vec<u8>, Vec<u8>> = std::collections::BTreeMap::new();
    let mut results = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            KvOp::Put { key, value } => {
                map.insert(key.clone(), value.clone());
                results.push(KvResult::Ok);
            }
            KvOp::Delete { key } => {
                map.remove(key);
                results.push(KvResult::Ok);
            }
            KvOp::DeleteRange { start, end } => {
                let keys: Vec<Vec<u8>> = map
                    .keys()
                    .filter(|k| k.as_slice() >= start.as_slice() && k.as_slice() < end.as_slice())
                    .cloned()
                    .collect();
                for k in keys {
                    map.remove(&k);
                }
                results.push(KvResult::Ok);
            }
            KvOp::Get { key } => {
                results.push(KvResult::Get(map.get(key).cloned()));
            }
            KvOp::List { start, end, limit } => {
                let entries: Vec<_> = map
                    .iter()
                    .filter(|(k, _)| {
                        let after_start = if start.is_empty() {
                            true
                        } else {
                            k.as_slice() >= start.as_slice()
                        };
                        let before_end = if end.is_empty() {
                            true
                        } else {
                            k.as_slice() < end.as_slice()
                        };
                        after_start && before_end
                    })
                    .take(*limit)
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                results.push(KvResult::List(entries));
            }
            KvOp::Fail | KvOp::Panic => {
                // Model doesn't simulate failures; just stop.
                break;
            }
        }
    }
    results
}
