//! The run loop (M2 design S7–S11).

use clifton_core::Timestamp;
use clifton_log_file::fs::Fs;
use clifton_storage::StorageError;
use clifton_storage::mem::MemEngine;

use crate::fs::{FsFaults, FsStats, SimFs};
use crate::history::{Checker, HistoryEvent, Recovered, Violation};
use crate::object::{self, KvOp};
use crate::process::{Output, Process, ProcessConfig};
use crate::rng::{Ppm, SimRng};

/// Configuration for one simulation run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimConfig {
    /// The seed for this config (used by [`SimConfig::swarm`]).
    pub seed: u64,
    /// Number of objects (1..=8).
    pub objects: u8,
    /// Number of calls in the workload.
    pub calls: u32,
    /// Maximum number of operations per call (1..=6).
    pub max_ops_per_call: u8,
    /// Fault rates for the simulated filesystem.
    pub fs_faults: FsFaults,
    /// Probability of a power loss per scheduler step.
    pub power_loss: Ppm,
    /// Probability of a bit flip per scheduler step.
    pub bit_flip: Ppm,
    /// Probability of a checkpoint per scheduler step.
    pub checkpoint: Ppm,
    /// Maximum segment size in bytes for the file log.
    pub segment_size: u64,
    /// Safety bound: maximum number of scheduler steps for the whole run.
    pub max_steps: u64,
}

impl SimConfig {
    /// S8: every field drawn from `SimRng::new(seed)` in a fixed, documented order.
    /// Each fault kind is on or off per seed (swarm), with a rate when on.
    ///
    /// Draw order:
    /// 1. `objects`: 1..=8
    /// 2. `calls`: 10..=300
    /// 3. `max_ops_per_call`: 1..=6
    /// 4. `fs_faults.sync_error`: on (50%) / off, rate 100..100_000 when on
    /// 5. `fs_faults.append_error`: on (50%) / off, rate 100..50_000 when on
    /// 6. `fs_faults.no_space`: on (50%) / off, rate 100..50_000 when on
    /// 7. `fs_faults.torn_write`: on (50%) / off, rate 100_000..1_000_000 when on
    /// 8. `fs_faults.lose_unsynced_create`: on (50%) / off, rate 100_000..1_000_000 when on
    /// 9. `fs_faults.undo_unsynced_remove`: on (50%) / off, rate 100_000..1_000_000 when on
    /// 10. `power_loss`: on (50%) / off, rate 100..10_000 when on
    /// 11. `bit_flip`: on (50%) / off, rate 10..1_000 when on
    /// 12. `checkpoint`: on (50%) / off, rate 100..10_000 when on
    /// 13. `segment_size`: 64..=4096
    /// 14. `max_steps`: computed from workload size
    pub fn swarm(seed: u64) -> SimConfig {
        let mut rng = SimRng::new(seed);

        // 1. objects: 1..=8
        let objects = rng.between(1, 8) as u8;
        // 2. calls: 10..=300
        let calls = rng.between(10, 300) as u32;
        // 3. max_ops_per_call: 1..=6
        let max_ops_per_call = rng.between(1, 6) as u8;

        // Helper: on/off with 50% probability, then rate.
        let fault_on = |rng: &mut SimRng, on_rate_min: u64, on_rate_max: u64| -> Ppm {
            if rng.chance(Ppm::percent(50)) {
                Ppm(rng.between(on_rate_min, on_rate_max) as u32)
            } else {
                Ppm::NEVER
            }
        };

        // 4-9: FsFaults
        let fs_faults = FsFaults {
            sync_error: fault_on(&mut rng, 100, 100_000),
            append_error: fault_on(&mut rng, 100, 50_000),
            no_space: fault_on(&mut rng, 100, 50_000),
            torn_write: fault_on(&mut rng, 100_000, 1_000_000),
            lose_unsynced_create: fault_on(&mut rng, 100_000, 1_000_000),
            undo_unsynced_remove: fault_on(&mut rng, 100_000, 1_000_000),
        };

        // 10. power_loss: on/off, rate 100..10_000
        let power_loss = fault_on(&mut rng, 100, 10_000);
        // 11. bit_flip: on/off, rate 10..1_000
        let bit_flip = fault_on(&mut rng, 10, 1_000);
        // 12. checkpoint: on/off, rate 100..10_000
        let checkpoint = fault_on(&mut rng, 100, 10_000);

        // 13. segment_size: 64..=4096
        let segment_size = rng.between(64, 4096);

        // 14. max_steps: safety bound based on workload.
        // Generous: each call can require many scheduler steps (sync, apply,
        // reload cycles on fsyncgate, alarm chains during quiet phase, etc.).
        let max_steps = calls as u64 * 5_000 + 200_000 + rng.between(0, 50_000);

        SimConfig {
            seed,
            objects,
            calls,
            max_ops_per_call,
            fs_faults,
            power_loss,
            bit_flip,
            checkpoint,
            segment_size,
            max_steps,
        }
    }
}

/// The outcome of a simulation run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// No checker reported a violation; the run completed cleanly.
    Pass,
    /// A checker (or the simulator itself) detected a violation.
    Violation(Violation),
    /// A bit flip was detected as corruption by recovery.
    DetectedCorruption(String),
}

/// The report of a completed (or aborted) simulation run.
#[derive(Clone, Debug)]
pub struct Report {
    /// How the run ended.
    pub outcome: Outcome,
    /// Every event the simulator recorded, in order.
    pub history: Vec<HistoryEvent>,
    /// The number of scheduler steps taken.
    pub steps: u64,
    /// Accumulated filesystem statistics.
    pub fs_stats: FsStats,
}

/// L1: Runs one simulation. `checkers` observe the run and may report violations.
///
/// The run is deterministic: `SimRng::new(config.seed + 1)` drives every choice,
/// and `SimFs` gets `rng.fork()` made first. Same config => identical `Report`
/// (history equal).
pub fn run(config: &SimConfig, checkers: &mut [Box<dyn Checker>]) -> Report {
    // L1: One SimRng::new(config.seed + 1) drives the run.
    let mut rng = SimRng::new(config.seed + 1);
    // L1: SimFs gets rng.fork() made first.
    let fs = SimFs::new(rng.fork(), config.fs_faults.clone());

    let mut history: Vec<HistoryEvent> = Vec::new();
    let mut steps: u64 = 0;
    let mut now = Timestamp(0);
    let mut calls_remaining = config.calls;
    let mut next_call_id: u64 = 1;
    let mut bit_flip_injected = false;

    // The durable checkpoint (S6): starts empty, replaced by each successful checkpoint.
    let mut checkpoint: MemEngine = MemEngine::default();

    let process_config = ProcessConfig {
        segment_size: config.segment_size,
        alarm_retry_ms: 100,
    };

    // ---- start the process ----

    // L7: Process::start error handling.
    let mut process = match Process::start(fs, &checkpoint, &process_config, now) {
        Ok(p) => p,
        Err((returned_fs, e)) => {
            let message = format!("initial start failed: {e}");
            return Report {
                outcome: Outcome::Violation(Violation {
                    checker: "recovery",
                    message,
                }),
                history,
                steps,
                fs_stats: returned_fs.stats().clone(),
            };
        }
    };

    // on_recovered after first start.
    if let Err(v) = call_on_recovered(&history, &process, checkers) {
        let fs_stats = process.fs().stats().clone();
        return Report {
            outcome: Outcome::Violation(v),
            history,
            steps,
            fs_stats,
        };
    }

    // ---- workload phase ----

    loop {
        steps += 1;
        // L12: max_steps safety bound.
        if steps > config.max_steps {
            let fs_stats = process.fs().stats().clone();
            return Report {
                outcome: Outcome::Violation(Violation {
                    checker: "max_steps",
                    message: format!(
                        "exceeded max_steps ({}) after {} steps",
                        config.max_steps, steps
                    ),
                }),
                history,
                steps,
                fs_stats,
            };
        }

        // L2: Advance now by rng.between(0, 20).
        now = Timestamp(now.0 + rng.between(0, 20));

        // ---- collect enabled actions ----
        enum Action {
            Call,
            Sync,
            Apply,
            Tick,
            Checkpoint,
            PowerLoss,
            BitFlip,
        }

        let mut enabled: Vec<Action> = Vec::new();
        if calls_remaining > 0 {
            enabled.push(Action::Call);
        }
        if process.has_unsynced() {
            enabled.push(Action::Sync);
        }
        if process.pending_applies() > 0 {
            enabled.push(Action::Apply);
        }
        // L2: Tick enabled if the host asked for one at or before now (B9: the host clears
        // its WakeAt when no alarm is pending, so this never spins).
        if let Some(t) = process.wake() {
            if t <= now {
                enabled.push(Action::Tick);
            }
        }
        // L2: Checkpoint with probability config.checkpoint.
        if rng.chance(config.checkpoint) {
            enabled.push(Action::Checkpoint);
        }
        // L2: PowerLoss with probability config.power_loss.
        if rng.chance(config.power_loss) {
            enabled.push(Action::PowerLoss);
        }
        // L2: BitFlip with probability config.bit_flip.
        if rng.chance(config.bit_flip) {
            enabled.push(Action::BitFlip);
        }

        // L2: If none is enabled and calls are exhausted, workload ends.
        if enabled.is_empty() && calls_remaining == 0 {
            break;
        }
        if enabled.is_empty() {
            continue;
        }

        // L2: Choose ONE action uniformly.
        // INVARIANT: enabled is non-empty (we checked is_empty() above and continued if so).
        let action = match rng.pick(&enabled) {
            Some(a) => a,
            None => unreachable!("enabled non-empty"),
        };

        match action {
            Action::Call => {
                // L3: Generate and execute a call.
                let k = rng.below(config.objects as u64) as u8;
                let object_id = clifton_core::ObjectId::new(object::CLASS, vec![k]);

                let n_ops = rng.between(1, config.max_ops_per_call as u64) as usize;
                let ops = generate_ops(&mut rng, now, n_ops);

                let call_id = next_call_id;
                next_call_id += 1;
                calls_remaining -= 1;

                // L3: Record Invoke.
                if let Err(v) = record_event(
                    &mut history,
                    process.fs(),
                    checkers,
                    HistoryEvent::Invoke {
                        call: call_id,
                        object: object_id.clone(),
                        ops: ops.clone(),
                        at: now,
                    },
                ) {
                    let fs_stats = process.fs().stats().clone();
                    return Report {
                        outcome: Outcome::Violation(v),
                        history,
                        steps,
                        fs_stats,
                    };
                }

                let outputs = process.call(call_id, object_id, ops);
                match process_outputs(
                    &mut history,
                    process,
                    &mut checkpoint,
                    &process_config,
                    &mut bit_flip_injected,
                    now,
                    steps,
                    checkers,
                    outputs,
                ) {
                    Ok(p) => process = p,
                    Err(report) => return report,
                }
            }
            Action::Sync => {
                let outputs = process.sync();
                match process_outputs(
                    &mut history,
                    process,
                    &mut checkpoint,
                    &process_config,
                    &mut bit_flip_injected,
                    now,
                    steps,
                    checkers,
                    outputs,
                ) {
                    Ok(p) => process = p,
                    Err(report) => return report,
                }
            }
            Action::Apply => {
                // L2: apply rng.between(1, pending) records.
                let pending = process.pending_applies();
                let n = rng.between(1, pending as u64) as usize;
                let outputs = process.apply(n);
                match process_outputs(
                    &mut history,
                    process,
                    &mut checkpoint,
                    &process_config,
                    &mut bit_flip_injected,
                    now,
                    steps,
                    checkers,
                    outputs,
                ) {
                    Ok(p) => process = p,
                    Err(report) => return report,
                }
            }
            Action::Tick => {
                // L2: Tick (wake time ≤ now already checked).
                let outputs = process.tick(now);
                match process_outputs(
                    &mut history,
                    process,
                    &mut checkpoint,
                    &process_config,
                    &mut bit_flip_injected,
                    now,
                    steps,
                    checkers,
                    outputs,
                ) {
                    Ok(p) => process = p,
                    Err(report) => return report,
                }
            }
            Action::Checkpoint => {
                // L8: snapshot the engine, store it, then truncate the log.
                let snap = process.checkpoint();
                checkpoint = snap;
                let outputs = process.truncate_log();
                match process_outputs(
                    &mut history,
                    process,
                    &mut checkpoint,
                    &process_config,
                    &mut bit_flip_injected,
                    now,
                    steps,
                    checkers,
                    outputs,
                ) {
                    Ok(p) => process = p,
                    Err(report) => return report,
                }
            }
            Action::PowerLoss => {
                // L6: PowerLoss event, stop, power_loss, Restart event, start, on_recovered.
                if let Err(v) = record_event(
                    &mut history,
                    process.fs(),
                    checkers,
                    HistoryEvent::PowerLoss { at: now },
                ) {
                    let fs_stats = process.fs().stats().clone();
                    return Report {
                        outcome: Outcome::Violation(v),
                        history,
                        steps,
                        fs_stats,
                    };
                }

                let mut fs = process.stop();
                fs.power_loss();

                if let Err(v) = record_event(
                    &mut history,
                    &fs,
                    checkers,
                    HistoryEvent::Restart { at: now },
                ) {
                    return Report {
                        outcome: Outcome::Violation(v),
                        history,
                        steps,
                        fs_stats: fs.stats().clone(),
                    };
                }

                match Process::start(fs, &checkpoint, &process_config, now) {
                    Ok(p) => {
                        process = p;
                        if let Err(v) = call_on_recovered(&history, &process, checkers) {
                            let fs_stats = process.fs().stats().clone();
                            return Report {
                                outcome: Outcome::Violation(v),
                                history,
                                steps,
                                fs_stats,
                            };
                        }
                    }
                    Err((returned_fs, e)) => {
                        // L7: if bit flip was injected and error is Corrupt => DetectedCorruption.
                        if bit_flip_injected && matches!(&e, StorageError::Corrupt(_)) {
                            return Report {
                                outcome: Outcome::DetectedCorruption(format!(
                                    "bit flip detected: {e}"
                                )),
                                history,
                                steps,
                                fs_stats: returned_fs.stats().clone(),
                            };
                        }
                        let message = format!("recovery after power loss failed: {e}");
                        return Report {
                            outcome: Outcome::Violation(Violation {
                                checker: "recovery",
                                message,
                            }),
                            history,
                            steps,
                            fs_stats: returned_fs.stats().clone(),
                        };
                    }
                }
            }
            Action::BitFlip => {
                // L9: flip a bit in a non-last segment.
                // L9: only if log dir has at least 2 segments.
                // list needs &mut: use process.fs_mut().
                let segs = match process.fs_mut().list("log") {
                    Ok(names) => names,
                    Err(e) => {
                        let message = format!("list('log') failed during bit flip: {e}");
                        return Report {
                            outcome: Outcome::Violation(Violation {
                                checker: "bit_flip",
                                message,
                            }),
                            history,
                            steps,
                            fs_stats: process.fs().stats().clone(),
                        };
                    }
                };
                // L9: need at least 2 segments, and pick one that is NOT the last.
                if segs.len() >= 2 {
                    let last_idx = segs.len() - 1;
                    // Pick a random segment among all but the last.
                    let pick_idx = rng.below(last_idx as u64) as usize;
                    let seg_name = &segs[pick_idx];
                    let path = format!("log/{}", seg_name);

                    // L9: an offset below its durable length.
                    if let Some(durable_data) = process.fs().durable(&path) {
                        let durable_len = durable_data.len() as u64;
                        if durable_len > 0 {
                            let offset = rng.below(durable_len);
                            let bit = rng.below(8) as u8;
                            // L9: flip the bit. Use fs_mut().
                            process.fs_mut().flip_bit(&path, offset, bit);
                            // L9: remember a flip happened.
                            bit_flip_injected = true;
                        }
                    }
                }
                // BitFlip action produces no outputs; just continue.
            }
        }
    }

    // ---- quiet phase (L10, G7) ----

    // L10: Record Quiesce.
    if let Err(v) = record_event(
        &mut history,
        process.fs(),
        checkers,
        HistoryEvent::Quiesce { at: now },
    ) {
        let fs_stats = process.fs().stats().clone();
        return Report {
            outcome: Outcome::Violation(v),
            history,
            steps,
            fs_stats,
        };
    }

    // L10: set faults to default (no faults), stop power loss / bit flips / checkpoints.
    process.fs_mut().set_faults(FsFaults::default());

    // L10: loop until quiet.
    let quiet_bound = 10_000u64;
    let mut quiet_iterations: u64 = 0;
    loop {
        quiet_iterations += 1;
        if quiet_iterations > quiet_bound {
            let fs_stats = process.fs().stats().clone();
            return Report {
                outcome: Outcome::Violation(Violation {
                    checker: "g7_quiesce",
                    message: format!("quiet phase did not converge after {quiet_bound} iterations"),
                }),
                history,
                steps,
                fs_stats,
            };
        }

        // Sync if unsynced.
        if process.has_unsynced() {
            let outputs = process.sync();
            match process_outputs(
                &mut history,
                process,
                &mut checkpoint,
                &process_config,
                &mut bit_flip_injected,
                now,
                steps,
                checkers,
                outputs,
            ) {
                Ok(p) => process = p,
                Err(report) => return report,
            }
        }

        // Apply all pending.
        if process.pending_applies() > 0 {
            let n = process.pending_applies();
            let outputs = process.apply(n);
            match process_outputs(
                &mut history,
                process,
                &mut checkpoint,
                &process_config,
                &mut bit_flip_injected,
                now,
                steps,
                checkers,
                outputs,
            ) {
                Ok(p) => process = p,
                Err(report) => return report,
            }
        }

        // Handle alarms: if wake() is Some(t), advance now and tick.
        if let Some(t) = process.wake() {
            now = Timestamp(std::cmp::max(now.0, t.0));
            let outputs = process.tick(now);
            match process_outputs(
                &mut history,
                process,
                &mut checkpoint,
                &process_config,
                &mut bit_flip_injected,
                now,
                steps,
                checkers,
                outputs,
            ) {
                Ok(p) => process = p,
                Err(report) => return report,
            }
        }

        // Stop when nothing is unsynced, nothing to apply, and no wake.
        if !process.has_unsynced() && process.pending_applies() == 0 && process.wake().is_none() {
            break;
        }
        // No "nothing happened" exit: a stuck alarm must hit the iteration bound and be
        // reported as a G7 violation, not end the quiet phase silently (review).
    }

    // ---- end (L11) ----

    // L11: stop the process (no power loss), start it again.
    let fs = process.stop();
    // No power_loss call here: "no power loss" in L11.

    match Process::start(fs, &checkpoint, &process_config, now) {
        Ok(p) => {
            // L11: call each checker's at_end.
            let recovered = Recovered {
                engine: p.engine(),
                log: p.log(),
            };
            for checker in checkers.iter_mut() {
                if let Err(v) = checker.at_end(&history, &recovered) {
                    return Report {
                        outcome: Outcome::Violation(v),
                        history,
                        steps,
                        fs_stats: p.fs().stats().clone(),
                    };
                }
            }
            let fs_stats = p.fs().stats().clone();
            Report {
                outcome: Outcome::Pass,
                history,
                steps,
                fs_stats,
            }
        }
        Err((returned_fs, e)) => {
            // L7: if bit flip was injected and error is Corrupt => DetectedCorruption.
            if bit_flip_injected && matches!(&e, StorageError::Corrupt(_)) {
                return Report {
                    outcome: Outcome::DetectedCorruption(format!("bit flip detected at end: {e}")),
                    history,
                    steps,
                    fs_stats: returned_fs.stats().clone(),
                };
            }
            let message = format!("final recovery failed: {e}");
            Report {
                outcome: Outcome::Violation(Violation {
                    checker: "recovery",
                    message,
                }),
                history,
                steps,
                fs_stats: returned_fs.stats().clone(),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// L3: Generate `n_ops` random operations.
fn generate_ops(rng: &mut SimRng, now: Timestamp, n_ops: usize) -> Vec<KvOp> {
    let mut ops = Vec::with_capacity(n_ops);
    for _ in 0..n_ops {
        ops.push(generate_op(rng, now));
    }
    ops
}

fn generate_op(rng: &mut SimRng, now: Timestamp) -> KvOp {
    // L3: Fail rarely, about 1 in 30 ops.
    if rng.below(30) == 0 {
        return KvOp::Fail;
    }

    match rng.below(8) {
        0 => {
            // Put: key of 1-2 bytes from 0..4, value 0-3 random bytes.
            let key = random_key(rng);
            let value = random_value(rng);
            KvOp::Put { key, value }
        }
        1 => {
            // Delete
            let key = random_key(rng);
            KvOp::Delete { key }
        }
        2 => {
            // DeleteRange: two keys, sorted.
            let mut a = random_key(rng);
            let mut b = random_key(rng);
            if a > b {
                std::mem::swap(&mut a, &mut b);
            }
            KvOp::DeleteRange { start: a, end: b }
        }
        3 => {
            // Get
            let key = random_key(rng);
            KvOp::Get { key }
        }
        4 => {
            // List: optional bounds, limit 1..5.
            let start = if rng.chance(Ppm::percent(50)) {
                Some(random_key(rng))
            } else {
                None
            };
            let end = if rng.chance(Ppm::percent(50)) {
                Some(random_key(rng))
            } else {
                None
            };
            let limit = rng.between(1, 5) as usize;
            KvOp::List { start, end, limit }
        }
        5 => {
            // SetAlarm: now + rng.between(1, 500).
            let at = Timestamp(now.0 + rng.between(1, 500));
            KvOp::SetAlarm(at)
        }
        6 => KvOp::DeleteAlarm,
        7 => KvOp::GetAlarm,
        _ => unreachable!(),
    }
}

/// L3: A key of 1-2 bytes, each in 0..4.
fn random_key(rng: &mut SimRng) -> Vec<u8> {
    if rng.between(1, 2) == 1 {
        vec![rng.below(5) as u8]
    } else {
        vec![rng.below(5) as u8, rng.below(5) as u8]
    }
}

/// L3: A value of 0-3 random bytes.
fn random_value(rng: &mut SimRng) -> Vec<u8> {
    let len = rng.below(4) as usize;
    (0..len).map(|_| rng.below(256) as u8).collect()
}

/// L4: Record a history event and notify checkers.
fn record_event(
    history: &mut Vec<HistoryEvent>,
    fs: &SimFs,
    checkers: &mut [Box<dyn Checker>],
    event: HistoryEvent,
) -> Result<(), Violation> {
    history.push(event);
    for checker in checkers.iter_mut() {
        checker.on_event(history, fs)?;
    }
    Ok(())
}

/// After every successful start, call each checker's `on_recovered`.
fn call_on_recovered(
    history: &[HistoryEvent],
    process: &Process,
    checkers: &mut [Box<dyn Checker>],
) -> Result<(), Violation> {
    let recovered = Recovered {
        engine: process.engine(),
        log: process.log(),
    };
    for checker in checkers.iter_mut() {
        checker.on_recovered(history, &recovered)?;
    }
    Ok(())
}

/// Process outputs from a process method call.
///
/// Takes ownership of `process` so that a `Fatal` can stop and restart it.
/// Returns the (possibly new) process on success, or a `Report` if the run
/// should end.
#[allow(clippy::too_many_arguments)]
fn process_outputs(
    history: &mut Vec<HistoryEvent>,
    process: Process,
    checkpoint: &mut MemEngine,
    process_config: &ProcessConfig,
    bit_flip_injected: &mut bool,
    now: Timestamp,
    steps: u64,
    checkers: &mut [Box<dyn Checker>],
    outputs: Vec<Output>,
) -> Result<Process, Report> {
    let mut fatal_msg: Option<String> = None;

    for output in outputs {
        match output {
            Output::Reply { call, result } => {
                // L4: Record Reply.
                if let Err(v) = record_event(
                    history,
                    process.fs(),
                    checkers,
                    HistoryEvent::Reply {
                        call,
                        result,
                        at: now,
                    },
                ) {
                    return Err(Report {
                        outcome: Outcome::Violation(v),
                        history: history.clone(),
                        steps,
                        fs_stats: process.fs().stats().clone(),
                    });
                }
            }
            Output::Fatal(msg) => {
                fatal_msg = Some(msg);
                break; // process is dead; remaining outputs don't matter.
            }
        }
    }

    if let Some(_msg) = fatal_msg {
        // L5: stop the process, record Restart, start again.
        let fs = process.stop();

        if let Err(v) = record_event(history, &fs, checkers, HistoryEvent::Restart { at: now }) {
            return Err(Report {
                outcome: Outcome::Violation(v),
                history: history.clone(),
                steps,
                fs_stats: fs.stats().clone(),
            });
        }

        match Process::start(fs, checkpoint, process_config, now) {
            Ok(p) => {
                if let Err(v) = call_on_recovered(history, &p, checkers) {
                    return Err(Report {
                        outcome: Outcome::Violation(v),
                        history: history.clone(),
                        steps,
                        fs_stats: p.fs().stats().clone(),
                    });
                }
                Ok(p)
            }
            Err((returned_fs, e)) => {
                // L7: if bit flip was injected and error is Corrupt => DetectedCorruption.
                if *bit_flip_injected && matches!(&e, StorageError::Corrupt(_)) {
                    return Err(Report {
                        outcome: Outcome::DetectedCorruption(format!("bit flip detected: {e}")),
                        history: history.clone(),
                        steps,
                        fs_stats: returned_fs.stats().clone(),
                    });
                }
                let message = format!("recovery after fatal error failed: {e}");
                Err(Report {
                    outcome: Outcome::Violation(Violation {
                        checker: "recovery",
                        message,
                    }),
                    history: history.clone(),
                    steps,
                    fs_stats: returned_fs.stats().clone(),
                })
            }
        }
    } else {
        Ok(process)
    }
}
