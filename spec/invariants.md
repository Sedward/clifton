# Clifton invariants

This file is the **contract** of Clifton. Each guarantee from
`ARCHITECTURE.md` §4 has an ID, a precise statement, the assumptions it
relies on, and every check that enforces it.

Rules:

- Code, tests and proofs refer to these IDs (`// G4`, `checker::g4_durable_acks`, `Clifton.G4`).
- **Only the maintainers change this file.** Implementers (including subagents) propose changes in their report or PR description.
- A guarantee is only "enforced" when at least one check is `done` **and** at least one protocol mutant is caught by it.

Check status values: `planned`, `in progress`, `done`.

---

## Vocabulary

- **History:** the sequence of events observed at the boundary of the system: `Invoke(call_id, object, request)`, `Reply(call_id, response | error)`, `Crash(node)`, `Restart(node)`.
- **Acknowledged batch:** the batch of a turn whose caller received a successful `Reply`.
- **Durable:** present in storage that survives a crash under the assumptions below (after a successful `fsync` for local disk; after a successful conditional create for a bucket).
- **Committed:** the batch is durable in the object's log at its LSN.
- **Recovered state of an object:** the state produced by the recovery procedure (`ARCHITECTURE.md` §7.5) from the durable bytes.
- **Applying a log:** `apply(s, [b1..bn]) = apply_batch(..apply_batch(s, b1).., bn)`, starting from the empty state.

---

## Assumptions (the fault model)

| ID | Assumption | Notes |
|----|------------|-------|
| **A1** | After `fsync` of a file (and of its directory, for create/rename) returns success, its data survives power loss. | We do **not** survive a lying `fsync`. The simulator has an optional mode to show this. |
| **A2** | Writes that were not synced may be lost, kept, partially kept or torn after a crash. | Modeled by the simulated disk. |
| **A3** | Bit flips and latent corruption can happen. They are detected (CRC), never silently accepted. | Detection, not correction. |
| **A4** | Bucket conditional create/overwrite are linearizable. Reads and lists are strongly consistent. | Checked by `clifton diagnose` (M7). |
| **A5** | Bucket and network operations can fail, be delayed, or have **ambiguous outcomes** (applied, but the reply was lost). | |
| **A6** | A crashed process is eventually restarted (by a supervisor). | Needed only for liveness. |
| **A7** | Clocks can drift and jump. **Safety never depends on clocks**; liveness and lease-based reads do. | Any guarantee depending on a clock bound says so explicitly. |
| **A8** | No Byzantine faults: nodes run Clifton's code faithfully. | |

---

## Guarantees

### G1 — Single activation

**Statement.** For every ObjectId, at any moment at most one instance executes turns.
In distributed mode: for every object and epoch, at most one node commits batches.

**Assumptions.** A4 (distributed). Embedded: the process holds an exclusive lock on its data directory.

| Check | Name | Status |
|-------|------|--------|
| DST checker | `checker::g1_single_activation` | planned |
| Lean | `Clifton.Ownership.single_writer_per_epoch` | planned |
| Mutant | `mutant_skip_dir_lock`, `mutant_skip_epoch_record` | planned |

### G2 — Serial turns

**Statement.** The turns of one object are totally ordered by LSN, and the
committed state of an object equals `apply(empty, committed_batches_in_lsn_order)`.

| Check | Name | Status |
|-------|------|--------|
| Property test | `core::prop_state_equals_log_replay` | planned |
| DST checker | `checker::g2_state_matches_log` | planned |
| Lean | `Clifton.Turns.state_eq_replay` | planned |

### G3 — Atomic turns

**Statement.** Every batch is either applied completely or not at all, in
every recovered state, including after a crash at any point during commit or
engine application. A turn that fails (error or panic) applies nothing.

**Assumptions.** A1, A2, A3.

| Check | Name | Status |
|-------|------|--------|
| DST checker | `checker::g3_no_partial_batches` | planned |
| Fuzz | `fuzz_recovery_arbitrary_bytes` | planned |
| Lean | `Clifton.Recovery.atomic_batches` | planned |
| Mutant | `mutant_apply_ops_individually`, `mutant_skip_crc` | planned |

### G4 — Durable acks

**Statement.** If a batch is acknowledged, then every later recovered state of
the object contains it (and all batches with lower LSNs).

**Assumptions.** A1–A3; A4–A5 in distributed mode.

| Check | Name | Status |
|-------|------|--------|
| DST checker | `checker::g4_durable_acks` | planned |
| Crash test | `crash::log_file_power_loss` | planned |
| Lean | `Clifton.Recovery.ack_durable` | planned |
| Mutant | `mutant_ack_before_fsync`, `mutant_skip_dir_fsync`, `mutant_ack_out_of_order` | planned |

### G5 — No uncommitted output

**Statement.** No reply or effect leaves an object before every batch with an
LSN lower than or equal to the turn's own is committed. A read-only turn's
reply waits for all earlier batches.

| Check | Name | Status |
|-------|------|--------|
| DST checker | `checker::g5_output_gate` | planned |
| Lean | `Clifton.Gates.pipelined_refines_strict` | planned |
| Mutant | `mutant_release_reply_early`, `mutant_readonly_skips_gate` | planned |

### G6 — Read your writes

**Statement.** Within a turn, a read of key `k` returns the value of the
turn's last write to `k`, if any, otherwise the value in the state after all
earlier turns. Across turns, a turn observes every earlier turn of the same
object (including pending ones, in pipelined mode).

| Check | Name | Status |
|-------|------|--------|
| Property test | `core::prop_read_your_writes` | planned |
| Lean | `Clifton.Turns.read_your_writes` | planned |

### G7 — Alarms fire (liveness)

**Statement.** If an alarm with time `t` is committed and is not replaced or
deleted by a later committed batch, then once the clock passes `t` and faults
stop, the alarm turn eventually runs and commits at least once.

**Assumptions.** A6, A7 (needs eventual clock progress).

| Check | Name | Status |
|-------|------|--------|
| DST checker | `checker::g7_alarms_fire` (after quiescence) | planned |
| Mutant | `mutant_drop_alarm_on_recovery` | planned |

### G8 — Deterministic recovery

**Statement.** Recovery is a function of the durable bytes: recovering twice
from the same bytes yields the same state, the same alarm and the same next LSN.
Recovery also never changes the meaning of the durable data (it is idempotent:
recovering from the bytes left by a recovery yields the same state).

| Check | Name | Status |
|-------|------|--------|
| Property test | `storage::prop_recovery_deterministic` | planned |
| DST checker | `checker::g8_double_recovery` | planned |
| Lean | `Clifton.Recovery.deterministic` | planned |

### G9 — Linear log (distributed)

**Statement.** For every object, the sequence of committed batches is a
single chain: no two different batches are committed at the same LSN, and
every reader determines the same committed sequence (records superseded by a
later epoch record are ignored consistently).

**Assumptions.** A4, A5.

| Check | Name | Status |
|-------|------|--------|
| DST checker | `checker::g9_linear_log` | planned |
| Lean | `Clifton.Ownership.linear_log` | planned |
| Mutant | `mutant_unconditional_log_put`, `mutant_pipelined_ack_without_prefix` | planned |

### G10 — Ownership converges (liveness, distributed)

**Statement.** If faults stop and at least one node is alive, every object
that receives calls eventually has exactly one owner that commits its turns.

**Assumptions.** A6, A7.

| Check | Name | Status |
|-------|------|--------|
| DST checker | `checker::g10_ownership_settles` | planned |

---

## Delivery (not a guarantee of the core)

A call is executed **at most once per attempt**. With client-supplied
**idempotency keys** stored in the object's own batch, retries give
exactly-once effects (M5). Checks: `checker::idempotent_retries` (planned).

## Changelog

- M0: initial version.
