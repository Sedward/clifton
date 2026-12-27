//! Model-based test of the host across many turns, objects, engine lag and crashes.
//!
//! Written by the maintainer during the M1 review: the acceptance tests check G2 and
//! G6 within a single turn from an empty state, and G4 without a crash. This test runs
//! random schedules and compares every reply, and the recovered state after every
//! crash, with a simple model (G2, G3, G4, G5, G6, I4).

mod support;

use std::collections::BTreeMap;

use clifton_core::{CallError, ObjectError};
use clifton_storage::{KeyRange, ObjectId, ReadView};
use proptest::prelude::*;
use support::{Driver, KvObj, KvOp, KvResult};

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

/// Runs one turn on the model. `Err` means the turn fails and writes nothing (G3).
fn run_model(state: &Model, ops: &[KvOp]) -> Result<(Model, Vec<KvResult>), ()> {
    let mut s = state.clone();
    let mut out = Vec::new();
    for op in ops {
        match op {
            KvOp::Put { key, value } => {
                s.insert(key.clone(), value.clone());
                out.push(KvResult::Ok);
            }
            KvOp::Delete { key } => {
                s.remove(key);
                out.push(KvResult::Ok);
            }
            KvOp::DeleteRange { start, end } => {
                s.retain(|k, _| !(k >= start && k < end));
                out.push(KvResult::Ok);
            }
            KvOp::Get { key } => out.push(KvResult::Get(s.get(key).cloned())),
            KvOp::List { start, end, limit } => {
                let entries = s
                    .iter()
                    .filter(|(k, _)| {
                        (start.is_empty() || *k >= start) && (end.is_empty() || *k < end)
                    })
                    .take(*limit)
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                out.push(KvResult::List(entries));
            }
            KvOp::Fail | KvOp::Panic => return Err(()),
        }
    }
    Ok((s, out))
}

#[derive(Clone, Debug)]
enum Action {
    Call { object: u8, ops: Vec<KvOp> },
    Sync,
    Apply,
    Crash { keep_engine: bool },
}

fn small_key() -> impl Strategy<Value = Vec<u8>> {
    // Few distinct keys, so turns read each other's writes.
    prop::collection::vec(0u8..4, 1..3)
}

fn kv_op() -> impl Strategy<Value = KvOp> {
    let val = prop::collection::vec(any::<u8>(), 0..3);
    prop_oneof![
        4 => (small_key(), val).prop_map(|(key, value)| KvOp::Put { key, value }),
        2 => small_key().prop_map(|key| KvOp::Delete { key }),
        1 => (small_key(), small_key()).prop_map(|(start, end)| KvOp::DeleteRange { start, end }),
        4 => small_key().prop_map(|key| KvOp::Get { key }),
        2 => (prop::option::of(small_key()), prop::option::of(small_key()), 1usize..6)
            .prop_map(|(s, e, limit)| KvOp::List {
                start: s.unwrap_or_default(),
                end: e.unwrap_or_default(),
                limit,
            }),
        1 => Just(KvOp::Fail),
        1 => Just(KvOp::Panic),
    ]
}

fn action() -> impl Strategy<Value = Action> {
    prop_oneof![
        6 => (0u8..3, prop::collection::vec(kv_op(), 0..5))
            .prop_map(|(object, ops)| Action::Call { object, ops }),
        3 => Just(Action::Sync),
        2 => Just(Action::Apply),
        1 => any::<bool>().prop_map(|keep_engine| Action::Crash { keep_engine }),
    ]
}

fn oid(object: u8) -> ObjectId {
    ObjectId::new("kv", vec![object])
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn model_random_schedules_match(actions in prop::collection::vec(action(), 1..60)) {
        // The panics from KvOp::Panic are expected; keep the output readable.
        std::panic::set_hook(Box::new(|_| {}));

        let mut d = Driver::<KvObj>::new("kv");
        // Acknowledged state per object: every Ok reply applied in order.
        let mut model: BTreeMap<u8, Model> = BTreeMap::new();
        // Calls without a reply yet: call id -> (object, ops).
        let mut pending: BTreeMap<u64, (u8, Vec<KvOp>)> = BTreeMap::new();
        let mut next_call = 1u64;
        let mut seen_replies = 0usize;

        for a in actions {
            match a {
                Action::Call { object, ops } => {
                    pending.insert(next_call, (object, ops.clone()));
                    d.call(next_call, &[object], ops);
                    next_call += 1;
                }
                Action::Sync => d.sync_all(),
                Action::Apply => d.apply_all(),
                Action::Crash { keep_engine } => {
                    d.crash_and_restart(keep_engine);
                    // Unanswered calls are lost; their effects must be too (G4 only
                    // covers acknowledged batches; strict mode never acks early).
                    pending.clear();
                    // G4 + G3 + G2: the recovered state is exactly the acked state.
                    for o in 0u8..3 {
                        let got = d.engine().range(&oid(o), &KeyRange::all(), usize::MAX).unwrap();
                        let want: Vec<_> = model
                            .get(&o)
                            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                            .unwrap_or_default();
                        prop_assert_eq!(got, want, "recovered state of object {} differs", o);
                    }
                }
            }
            // Check every new reply against the model, in the order emitted. In strict
            // mode a turn runs on exactly the acknowledged state of its object (G2, G6,
            // I4: even while the engine lags).
            while seen_replies < d.replies.len() {
                let (call, result) = d.replies[seen_replies].clone();
                seen_replies += 1;
                let (object, ops) = pending.remove(&call.0).expect("reply for an unknown call");
                let state = model.entry(object).or_default();
                match (run_model(state, &ops), result) {
                    (Ok((next, want)), Ok(got)) => {
                        prop_assert_eq!(got, want);
                        *state = next;
                    }
                    (Err(()), Err(CallError::Object(ObjectError::App(_))))
                    | (Err(()), Err(CallError::Panicked)) => {}
                    (m, r) => prop_assert!(false, "model {:?} vs reply {:?}", m.map(|x| x.1), r),
                }
            }
        }
        let _ = std::panic::take_hook();
    }
}
