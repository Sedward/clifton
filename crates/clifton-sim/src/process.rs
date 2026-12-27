//! The simulated process: one host, engine and file log on a simulated disk
//! (M2 design S4, S6, S9).
//!
//! It contains no randomness and no scheduling: the caller decides when each method
//! is called.

use std::collections::{BTreeSet, VecDeque};

use clifton_core::{CallError, CallId, Command, Config, Event, Host};
use clifton_log_file::{FileLog, FileLogConfig};
use clifton_storage::mem::MemEngine;
use clifton_storage::{
    Engine, LogRecord, LogStore, Lsn, ObjectId, ReadView, StorageError, Timestamp,
};

use crate::fs::SimFs;
use crate::object::{self, KvAlarmObj, KvOp, KvResult};

/// Configuration for a [`Process`].
pub struct ProcessConfig {
    /// Maximum size of a log segment in bytes.
    pub segment_size: u64,
    /// Delay before retrying a failed alarm turn, in milliseconds.
    pub alarm_retry_ms: u64,
}

/// Something the process produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    /// A reply for a call.
    Reply {
        /// The call id.
        call: u64,
        /// The outcome.
        result: Result<Vec<KvResult>, CallError>,
    },
    /// A fatal error: the process must be stopped and restarted from its last
    /// checkpoint.
    Fatal(String),
}

/// A simulated process: one [`Host`] + a [`MemEngine`] + a [`FileLog<SimFs>`],
/// executing the host's commands.
pub struct Process {
    engine: MemEngine,
    log: FileLog<SimFs>,
    host: Host<KvAlarmObj>,
    /// Objects with unsynced appends since the last `sync()` (P1).
    unsynced: BTreeSet<ObjectId>,
    /// Records queued for the engine (P2).
    apply_queue: VecDeque<LogRecord>,
    /// The latest [`Command::WakeAt`] (P5).
    wake_at: Option<Timestamp>,
    /// When set, every method except `stop` returns `Output::Fatal` with this
    /// message (P7).
    fatal: Option<String>,
}

impl Process {
    /// Starts the process: opens the file log, recovers the engine, and creates
    /// the host.
    ///
    /// On error returns the filesystem with the error so the caller can report
    /// it.
    #[allow(clippy::result_large_err)]
    pub fn start(
        fs: SimFs,
        checkpoint: &MemEngine,
        config: &ProcessConfig,
        now: Timestamp,
    ) -> Result<Process, (SimFs, StorageError)> {
        let mut engine = checkpoint.clone();
        let fs_for_log = fs.clone();
        let log = match FileLog::open(
            fs_for_log,
            FileLogConfig {
                dir: "log".to_string(),
                segment_size: config.segment_size,
            },
        ) {
            Ok(log) => log,
            Err(e) => return Err((fs, e)),
        };

        clifton_storage::recover(&mut engine, &log).map_err(|e| (fs.clone(), e))?;

        let alarms = engine.alarms().map_err(|e| (fs, e))?;

        let host = Host::new(
            Config {
                class: object::CLASS.to_string(),
                alarm_retry_ms: config.alarm_retry_ms,
            },
            now,
            alarms,
        );

        Ok(Process {
            engine,
            log,
            host,
            unsynced: BTreeSet::new(),
            apply_queue: VecDeque::new(),
            wake_at: None,
            fatal: None,
        })
    }

    /// Sends a call to the host and processes every command it emits.
    pub fn call(&mut self, call: u64, object: ObjectId, ops: Vec<KvOp>) -> Vec<Output> {
        // P7: if the process is dead, return the fatal message.
        if let Some(ref msg) = self.fatal.clone() {
            return vec![Output::Fatal(msg.clone())];
        }
        let cmds = self.host.step(
            &self.engine,
            Event::Call {
                call: CallId(call),
                object,
                request: ops,
            },
        );
        self.process_commands(cmds)
    }

    /// Advances the injected clock and processes every command the host emits.
    pub fn tick(&mut self, now: Timestamp) -> Vec<Output> {
        // P7: if the process is dead, return the fatal message.
        if let Some(ref msg) = self.fatal.clone() {
            return vec![Output::Fatal(msg.clone())];
        }
        let cmds = self.host.step(&self.engine, Event::Tick { now });
        self.process_commands(cmds)
    }

    /// Group commit: syncs the log once, then feeds `Synced` (or `SyncFailed`)
    /// for every object with unsynced appends, in ascending [`ObjectId`] order.
    pub fn sync(&mut self) -> Vec<Output> {
        // P7: if the process is dead, return the fatal message.
        if let Some(ref msg) = self.fatal.clone() {
            return vec![Output::Fatal(msg.clone())];
        }
        if self.unsynced.is_empty() {
            return Vec::new();
        }
        match self.log.sync() {
            Ok(()) => {
                // Feed Synced for each unsynced object in ascending order.
                let unsynced: Vec<ObjectId> = self.unsynced.iter().cloned().collect();
                self.unsynced.clear();
                let mut outputs = Vec::new();
                for object in unsynced {
                    // INVARIANT: after a successful sync, tail succeeds and returns
                    // the LSN of the last record for each unsynced object.
                    let upto = self.log.tail(&object).unwrap_or(Lsn::ZERO);
                    let cmds = self.host.step(&self.engine, Event::Synced { object, upto });
                    outputs.extend(self.process_commands(cmds));
                }
                outputs
            }
            Err(e) => {
                // Feed SyncFailed for each unsynced object in ascending order.
                let unsynced: Vec<ObjectId> = self.unsynced.iter().cloned().collect();
                self.unsynced.clear();
                let mut outputs = Vec::new();
                for object in unsynced {
                    let cmds = self.host.step(
                        &self.engine,
                        Event::SyncFailed {
                            object,
                            error: e.clone(),
                        },
                    );
                    outputs.extend(self.process_commands(cmds));
                }
                outputs
            }
        }
    }

    /// Applies up to `n` pending records to the engine in order (per object LSN
    /// order is guaranteed because they are queued in the order the host emitted
    /// `Apply`), feeding `Applied` or `ApplyFailed` for each.
    pub fn apply(&mut self, n: usize) -> Vec<Output> {
        // P7: if the process is dead, return the fatal message.
        if let Some(ref msg) = self.fatal.clone() {
            return vec![Output::Fatal(msg.clone())];
        }
        let mut outputs = Vec::new();
        for _ in 0..n {
            let Some(record) = self.apply_queue.pop_front() else {
                break;
            };
            let object = record.object.clone();
            let lsn = record.lsn;
            match self.engine.apply(&record) {
                Ok(()) => {
                    let cmds = self.host.step(&self.engine, Event::Applied { object, lsn });
                    outputs.extend(self.process_commands(cmds));
                }
                Err(error) => {
                    let cmds = self
                        .host
                        .step(&self.engine, Event::ApplyFailed { object, lsn, error });
                    outputs.extend(self.process_commands(cmds));
                }
            }
        }
        outputs
    }

    /// S6: returns a snapshot of the engine to be stored by the caller as the new
    /// durable checkpoint. The caller must store it BEFORE calling
    /// [`truncate_log`](Self::truncate_log).
    pub fn checkpoint(&self) -> MemEngine {
        self.engine.clone()
    }

    /// S6: for every object in the log, truncates records covered by the engine's
    /// applied LSN.
    pub fn truncate_log(&mut self) -> Vec<Output> {
        // P7: if the process is dead, return the fatal message.
        if let Some(ref msg) = self.fatal.clone() {
            return vec![Output::Fatal(msg.clone())];
        }
        let objects = match self.log.objects() {
            Ok(objs) => objs,
            Err(e) => {
                let msg = format!("log.objects failed: {e}");
                self.fatal = Some(msg.clone());
                return vec![Output::Fatal(msg)];
            }
        };
        for object in &objects {
            let applied = match self.engine.applied_lsn(object) {
                Ok(lsn) => lsn,
                Err(e) => {
                    let msg = format!("engine.applied_lsn failed: {e}");
                    self.fatal = Some(msg.clone());
                    return vec![Output::Fatal(msg)];
                }
            };
            if let Err(e) = self.log.truncate(object, applied) {
                let msg = format!("log.truncate failed: {e}");
                self.fatal = Some(msg.clone());
                return vec![Output::Fatal(msg)];
            }
        }
        Vec::new()
    }

    /// The latest [`Command::WakeAt`] (P5).
    pub fn wake(&self) -> Option<Timestamp> {
        self.wake_at
    }

    /// Whether any object has unsynced appends (P1).
    pub fn has_unsynced(&self) -> bool {
        !self.unsynced.is_empty()
    }

    /// How many records are queued for the engine (P2).
    pub fn pending_applies(&self) -> usize {
        self.apply_queue.len()
    }

    /// Borrows the engine.
    pub fn engine(&self) -> &MemEngine {
        &self.engine
    }

    /// Borrows the log.
    pub fn log(&self) -> &FileLog<SimFs> {
        &self.log
    }

    /// Borrows the simulated filesystem.
    pub fn fs(&self) -> &SimFs {
        self.log.fs()
    }

    /// Mutably borrows the simulated filesystem (for setting faults).
    pub fn fs_mut(&mut self) -> &mut SimFs {
        self.log.fs_mut()
    }

    /// Stops the process (a crash or kill): in-memory state is lost, the disk and
    /// its page cache stay. Returns the disk.
    pub fn stop(self) -> SimFs {
        self.log.into_fs()
    }

    // --------------------------------------------------------------
    // Private helpers
    // --------------------------------------------------------------

    /// Processes commands from the host, feeding events back iteratively (P6).
    fn process_commands(&mut self, initial: Vec<Command<Vec<KvResult>>>) -> Vec<Output> {
        let mut outputs = Vec::new();
        let mut queue: VecDeque<Command<Vec<KvResult>>> = initial.into();

        while let Some(cmd) = queue.pop_front() {
            match cmd {
                Command::Append(record) => {
                    // P1: Append the record to the log.
                    let object = record.object.clone();
                    match self.log.append(&record) {
                        Ok(()) => {
                            // Remember the object as having unsynced appends.
                            self.unsynced.insert(object);
                        }
                        Err(e) => {
                            // The host is waiting for the outcome: the outcome is
                            // unknown to the caller (Indeterminate).
                            let new_cmds = self
                                .host
                                .step(&self.engine, Event::SyncFailed { object, error: e });
                            queue.extend(new_cmds);
                        }
                    }
                }
                Command::Apply(record) => {
                    // P2: Queue the record; applied only by `apply()`.
                    self.apply_queue.push_back(record);
                }
                Command::Reply { call, result } => {
                    // P3: Emit the reply.
                    outputs.push(Output::Reply {
                        call: call.0,
                        result,
                    });
                }
                Command::Reload { object } => {
                    // P4: If the log is poisoned, rewind it. Then recover the engine,
                    // drop queued applies of that object, and feed `Reloaded`.
                    if self.log.is_poisoned() {
                        match self.log.rewind() {
                            Ok(()) => {
                                // Rewind truncated all unsynced appends: clear the
                                // unsynced set and feed `SyncFailed` for every object
                                // that lost its append (the host is waiting for them).
                                let lost: Vec<ObjectId> = self.unsynced.iter().cloned().collect();
                                self.unsynced.clear();
                                for obj in lost {
                                    if obj != object {
                                        let error = StorageError::Io("log was poisoned".into());
                                        let new_cmds = self.host.step(
                                            &self.engine,
                                            Event::SyncFailed { object: obj, error },
                                        );
                                        queue.extend(new_cmds);
                                    }
                                }
                            }
                            Err(e) => {
                                let msg = format!("rewind failed: {e}");
                                self.fatal = Some(msg.clone());
                                outputs.push(Output::Fatal(msg));
                                // P7: stop processing.
                                return outputs;
                            }
                        }
                    }
                    // Recover the engine from the log (idempotent, G8).
                    match clifton_storage::recover(&mut self.engine, &self.log) {
                        Ok(_) => {
                            // Drop queued applies of that object: their records are
                            // either still in the log and recover applied them, or
                            // gone.
                            self.apply_queue.retain(|r| r.object != object);
                            let new_cmds = self.host.step(&self.engine, Event::Reloaded { object });
                            queue.extend(new_cmds);
                        }
                        Err(e) => {
                            let msg = format!("recover failed: {e}");
                            self.fatal = Some(msg.clone());
                            outputs.push(Output::Fatal(msg));
                            // P7: stop processing.
                            return outputs;
                        }
                    }
                }
                Command::WakeAt(t) => {
                    // P5: A later WakeAt replaces earlier ones.
                    self.wake_at = Some(t);
                }
            }
        }

        outputs
    }
}
