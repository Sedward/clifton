//! Smoke test: a [`Counter`] driven through the [`Driver`] with
//! `run_until_quiet`, asserting replies and gate ordering (G5).

mod support;

use support::{Counter, CounterRequest, Driver};

#[test]
fn smoke_counter_incr_twice_then_get() {
    let mut driver = Driver::<Counter>::new("counter");
    let key = b"test";

    // Two increments, queued in strict mode.
    driver.call(1, key, CounterRequest::Incr);
    driver.call(2, key, CounterRequest::Incr);
    driver.run_until_quiet();

    // A read-only get.
    driver.call(3, key, CounterRequest::Get);
    driver.run_until_quiet();

    // Replies: Incr→1, Incr→2, Get→2.
    assert_eq!(driver.replies.len(), 3);
    assert_eq!(driver.replies[0].0.0, 1);
    assert_eq!(driver.replies[0].1, Ok(1));
    assert_eq!(driver.replies[1].0.0, 2);
    assert_eq!(driver.replies[1].1, Ok(2));
    assert_eq!(driver.replies[2].0.0, 3);
    assert_eq!(driver.replies[2].1, Ok(2));

    // G5: no Reply for a writing turn (Incr) appears before an E:Synced.
    let mut first_synced_seen = false;
    let mut second_synced_seen = false;
    let mut first_incr_replied = false;
    let mut second_incr_replied = false;

    for entry in &driver.trace {
        let is_synced = entry.starts_with("E:Synced");
        let is_reply_ok1 = entry.contains("Reply { call: CallId(1)") && entry.contains("Ok(1)");
        let is_reply_ok2 = entry.contains("Reply { call: CallId(2)") && entry.contains("Ok(2)");

        if is_reply_ok1 {
            assert!(
                first_synced_seen,
                "Reply Ok(1) appeared before any Synced in trace:\n{}",
                driver.trace.join("\n")
            );
            first_incr_replied = true;
        }
        if is_reply_ok2 {
            assert!(
                second_synced_seen,
                "Reply Ok(2) appeared before the Synced that covers it in trace:\n{}",
                driver.trace.join("\n")
            );
            second_incr_replied = true;
        }
        if is_synced {
            if !first_incr_replied {
                first_synced_seen = true;
            }
            if first_incr_replied && !second_incr_replied {
                second_synced_seen = true;
            }
        }
    }

    assert!(first_incr_replied, "First Incr reply not found in trace");
    assert!(second_incr_replied, "Second Incr reply not found in trace");
}
