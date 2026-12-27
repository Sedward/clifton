//! The test object the simulator runs (M2 design S10), and its reference model.
//!
//! Written by the maintainer: the model is part of the oracle. It is deliberately independent of
//! `MemEngine` and of `Ctx`: it applies ops to a `BTreeMap` in the simplest possible way.

use std::collections::BTreeMap;
use std::ops::Bound;

use clifton_core::{Ctx, DurableObject, KeyRange, ObjectError, Op, Timestamp};

/// The class name the simulator registers.
pub const CLASS: &str = "kv";

/// The key prefix the alarm handler writes under. Workload keys never start with it.
pub const FIRED_PREFIX: &[u8] = b"fired/";

/// One operation of a [`KvAlarmObj`] turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KvOp {
    /// Set a key.
    Put {
        /// Key.
        key: Vec<u8>,
        /// Value.
        value: Vec<u8>,
    },
    /// Remove a key.
    Delete {
        /// Key.
        key: Vec<u8>,
    },
    /// Remove the keys in `[start, end)`.
    DeleteRange {
        /// Inclusive start.
        start: Vec<u8>,
        /// Exclusive end.
        end: Vec<u8>,
    },
    /// Read a key.
    Get {
        /// Key.
        key: Vec<u8>,
    },
    /// List up to `limit` entries with `start <= key < end` (`None`: unbounded).
    List {
        /// Inclusive start.
        start: Option<Vec<u8>>,
        /// Exclusive end.
        end: Option<Vec<u8>>,
        /// Maximum number of entries.
        limit: usize,
    },
    /// Set the alarm to an absolute time (the workload computes it from the sim clock).
    SetAlarm(Timestamp),
    /// Remove the alarm.
    DeleteAlarm,
    /// Read the alarm.
    GetAlarm,
    /// Make the turn fail: nothing it wrote may be committed (G3).
    Fail,
}

/// The result of one [`KvOp`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KvResult {
    /// A write op or `Fail`'s predecessors.
    Ok,
    /// The value read by `Get`.
    Value(Option<Vec<u8>>),
    /// The entries read by `List`.
    Entries(Vec<(Vec<u8>, Vec<u8>)>),
    /// The alarm read by `GetAlarm`.
    Alarm(Option<Timestamp>),
}

/// The durable object the simulator runs.
pub struct KvAlarmObj;

impl DurableObject for KvAlarmObj {
    type Request = Vec<KvOp>;
    type Response = Vec<KvResult>;

    fn activate(_ctx: &Ctx<'_>) -> Result<Self, ObjectError> {
        Ok(KvAlarmObj)
    }

    fn handle(&mut self, ctx: &mut Ctx<'_>, ops: Vec<KvOp>) -> Result<Vec<KvResult>, ObjectError> {
        let mut out = Vec::with_capacity(ops.len());
        for op in ops {
            out.push(match op {
                KvOp::Put { key, value } => {
                    ctx.put(&key, &value);
                    KvResult::Ok
                }
                KvOp::Delete { key } => {
                    ctx.delete(&key);
                    KvResult::Ok
                }
                KvOp::DeleteRange { start, end } => {
                    ctx.delete_range(&start, &end);
                    KvResult::Ok
                }
                KvOp::Get { key } => KvResult::Value(ctx.get(&key)?),
                KvOp::List { start, end, limit } => {
                    let range = KeyRange {
                        start: start.map_or(Bound::Unbounded, Bound::Included),
                        end: end.map_or(Bound::Unbounded, Bound::Excluded),
                    };
                    KvResult::Entries(ctx.list(&range, limit)?)
                }
                KvOp::SetAlarm(at) => {
                    ctx.set_alarm(at);
                    KvResult::Ok
                }
                KvOp::DeleteAlarm => {
                    ctx.delete_alarm();
                    KvResult::Ok
                }
                KvOp::GetAlarm => KvResult::Alarm(ctx.alarm()?),
                KvOp::Fail => return Err(ObjectError::App("injected failure".into())),
            });
        }
        Ok(out)
    }

    /// Records that the alarm fired, under `fired/<now as 20 digits>`, and does not re-arm.
    fn alarm(&mut self, ctx: &mut Ctx<'_>) -> Result<(), ObjectError> {
        ctx.put(&fired_key(ctx.now()), b"");
        Ok(())
    }
}

/// The key the alarm handler writes when it fires at `now`.
pub fn fired_key(now: Timestamp) -> Vec<u8> {
    let mut k = FIRED_PREFIX.to_vec();
    k.extend_from_slice(format!("{:020}", now.0).as_bytes());
    k
}

/// The reference model of one object: its keys and its alarm.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Model {
    /// The key-value state.
    pub kv: BTreeMap<Vec<u8>, Vec<u8>>,
    /// The alarm.
    pub alarm: Option<Timestamp>,
}

impl Model {
    /// Applies one committed op (from the log).
    pub fn apply_op(&mut self, op: &Op) {
        match op {
            Op::Put { key, value } => {
                self.kv.insert(key.clone(), value.clone());
            }
            Op::Delete { key } => {
                self.kv.remove(key);
            }
            Op::DeleteRange { start, end } => self.kv.retain(|k, _| !(k >= start && k < end)),
            Op::SetAlarm(at) => self.alarm = Some(*at),
            Op::DeleteAlarm => self.alarm = None,
        }
    }

    /// Applies a committed batch.
    pub fn apply_batch(&mut self, ops: &[Op]) {
        for op in ops {
            self.apply_op(op);
        }
    }

    /// Runs a turn's ops on a copy of the model: the state after the turn and its results, or
    /// `None` if the turn fails (and then writes nothing, G3).
    pub fn run(&self, ops: &[KvOp]) -> Option<(Model, Vec<KvResult>)> {
        let mut m = self.clone();
        let mut out = Vec::with_capacity(ops.len());
        for op in ops {
            out.push(match op {
                KvOp::Put { key, value } => {
                    m.kv.insert(key.clone(), value.clone());
                    KvResult::Ok
                }
                KvOp::Delete { key } => {
                    m.kv.remove(key);
                    KvResult::Ok
                }
                KvOp::DeleteRange { start, end } => {
                    m.kv.retain(|k, _| !(k >= start && k < end));
                    KvResult::Ok
                }
                KvOp::Get { key } => KvResult::Value(m.kv.get(key).cloned()),
                KvOp::List { start, end, limit } => KvResult::Entries(
                    m.kv.iter()
                        .filter(|(k, _)| start.as_ref().is_none_or(|s| *k >= s))
                        .filter(|(k, _)| end.as_ref().is_none_or(|e| *k < e))
                        .take(*limit)
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect(),
                ),
                KvOp::SetAlarm(at) => {
                    m.alarm = Some(*at);
                    KvResult::Ok
                }
                KvOp::DeleteAlarm => {
                    m.alarm = None;
                    KvResult::Ok
                }
                KvOp::GetAlarm => KvResult::Alarm(m.alarm),
                KvOp::Fail => return None,
            });
        }
        Some((m, out))
    }

    /// Whether a turn's ops write anything (a read-only turn commits no batch, I6).
    pub fn writes(ops: &[KvOp]) -> bool {
        ops.iter().any(|op| {
            matches!(
                op,
                KvOp::Put { .. }
                    | KvOp::Delete { .. }
                    | KvOp::DeleteRange { .. }
                    | KvOp::SetAlarm(_)
                    | KvOp::DeleteAlarm
            )
        })
    }
}
