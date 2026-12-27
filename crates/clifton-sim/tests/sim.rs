//! Tests for the simulator run loop (M2 design S7–S11).

use clifton_sim::{Checker, FsFaults, HistoryEvent, Outcome, Ppm, SimConfig, run};

/// A no-op checker used when we just want the sim to run.
struct NoopChecker;
impl Checker for NoopChecker {
    fn name(&self) -> &'static str {
        "noop"
    }
}

// L1: Same seed => same configuration, same run, same history.
#[test]
fn l1_same_seed_same_history() {
    for seed in 0..20 {
        let config = SimConfig::swarm(seed);
        let report1 = run(&config, &mut []);
        let report2 = run(&config, &mut []);
        assert_eq!(
            report1.history, report2.history,
            "seed {seed}: histories differ"
        );
    }
}

// Corpus test: seeds 0..64 run cleanly (Pass or DetectedCorruption).
#[test]
fn corpus_runs_clean_without_checkers() {
    for seed in 0..64 {
        let config = SimConfig::swarm(seed);
        let mut checkers: [Box<dyn Checker>; 1] = [Box::new(NoopChecker)];
        let report = run(&config, &mut checkers);
        match &report.outcome {
            Outcome::Pass | Outcome::DetectedCorruption(_) => {}
            other => {
                let last_events: Vec<_> = report.history.iter().rev().take(20).cloned().collect();
                panic!(
                    "seed {seed}: unexpected outcome {other:?}\n\
                     config: {config:?}\n\
                     steps: {}\n\
                     last 20 events: {last_events:#?}",
                    report.steps
                );
            }
        }
    }
}

// S8: swarm produces varied configs: at least one with power_loss on and one off,
// same for sync_error and bit_flip.
#[test]
fn swarm_varies() {
    let mut power_on = false;
    let mut power_off = false;
    let mut sync_on = false;
    let mut sync_off = false;
    let mut bitflip_on = false;
    let mut bitflip_off = false;

    for seed in 0..64 {
        let config = SimConfig::swarm(seed);
        if config.power_loss == Ppm::NEVER {
            power_off = true;
        } else {
            power_on = true;
        }
        if config.fs_faults.sync_error == Ppm::NEVER {
            sync_off = true;
        } else {
            sync_on = true;
        }
        if config.bit_flip == Ppm::NEVER {
            bitflip_off = true;
        } else {
            bitflip_on = true;
        }
    }

    assert!(power_on, "expected at least one config with power_loss on");
    assert!(
        power_off,
        "expected at least one config with power_loss off"
    );
    assert!(sync_on, "expected at least one config with sync_error on");
    assert!(sync_off, "expected at least one config with sync_error off");
    assert!(bitflip_on, "expected at least one config with bit_flip on");
    assert!(
        bitflip_off,
        "expected at least one config with bit_flip off"
    );
}

// A run with power losses actually has PowerLoss events and Replies after a Restart.
#[test]
fn power_loss_events_and_replies_after_restart() {
    // Use a config that guarantees power losses happen.
    let config = SimConfig {
        seed: 0,
        objects: 2,
        calls: 50,
        max_ops_per_call: 3,
        fs_faults: FsFaults::default(),
        power_loss: Ppm::percent(10), // high rate to ensure at least one
        bit_flip: Ppm::NEVER,
        checkpoint: Ppm::NEVER,
        segment_size: 256,
        max_steps: 200_000,
    };

    let report = run(&config, &mut []);

    let has_power_loss = report
        .history
        .iter()
        .any(|e| matches!(e, HistoryEvent::PowerLoss { .. }));
    assert!(has_power_loss, "expected at least one PowerLoss event");

    let has_restart = report
        .history
        .iter()
        .any(|e| matches!(e, HistoryEvent::Restart { .. }));
    assert!(has_restart, "expected at least one Restart event");

    // Find a Reply that comes after a Restart (meaning the process survived).
    let mut seen_restart = false;
    let mut reply_after_restart = false;
    for event in &report.history {
        if matches!(event, HistoryEvent::Restart { .. }) {
            seen_restart = true;
        }
        if seen_restart && matches!(event, HistoryEvent::Reply { .. }) {
            reply_after_restart = true;
            break;
        }
    }
    assert!(
        reply_after_restart,
        "expected a Reply after a Restart (process survived)"
    );

    match &report.outcome {
        Outcome::Pass | Outcome::DetectedCorruption(_) => {}
        other => panic!("unexpected outcome: {other:?}"),
    }
}
