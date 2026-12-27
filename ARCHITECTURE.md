# Clifton Architecture

> Status: **draft**. This document is the source of truth for the design.
> Code, tests and proofs follow it. When they disagree, fix one of them on purpose.

Clifton is a **durable objects library** written in Rust, with a Python client.
It is a learning project. Its goal is to show, with tests and proofs, that
the system is correct and durable.

---

## 1. Goals and non-goals

### Goals

1. **The Durable Objects programming model as a Rust library.** Each object
   has a name, runs one turn at a time, and owns transactional storage.
2. **Embedded first, then distributed.** The distributed system is built on
   the embedded library. It is not a rewrite.
3. **Correctness you can show.** Clifton combines deterministic simulation
   testing (DST), a formal model in Lean 4, property tests, and crash tests.
   Every guarantee in §4 has a checker and, where it makes sense, a proof.
4. **Pluggable storage.** Swapping the storage engine (Turso first) or the log
   store (local disk, object storage bucket) changes no object code.
5. **A Python client** built with PyO3.
6. **Good material to write about.** Every milestone should teach something
   that can be explained in a blog post.

### Non-goals (for now)

- Running user code written in Python or JavaScript inside objects. Objects are Rust.
- A SQL API for objects. It may come later as an extension for engines that support SQL.
- Compatibility with the Cloudflare Workers API.
- Consensus (Raft or Paxos). The distributed design uses an object storage bucket as the coordinator (§9).
- WebSockets and hibernation.

---

## 2. Decision log

| # | Decision | Status | Why |
|---|----------|--------|-----|
| D1 | Rust core, Python client through PyO3 | Decided | Performance, control over nondeterminism, and the ecosystem (Kani, loom, Aeneas). |
| D2 | Embedded library first, distributed later on top of it | Decided | Smaller first step. Distributed mode reuses the same core. |
| D3 | Python is a client only | Decided | The core stays fully deterministic and can be simulated. |
| D4 | User API is key-value with atomic turns | Decided | The most common model (Cloudflare KV API, Restate, Dapr, Orleans). It is easy to make pluggable and easy to model in Lean. |
| D5 | Storage engine is pluggable. Turso is the first engine | Decided | Learning goal. Turso is a Rust rewrite of SQLite designed around async I/O. |
| D6 | Replication uses a **logical log** of committed batches, not database pages | Decided | Independent of the engine, simpler to model. We give up "every object is a full SQLite database" (celld's model). |
| D7 | Distributed mode coordinates through an object storage bucket with conditional writes and epoch fencing, without consensus | Proposed | Proven by celld. The protocol is small enough to prove. |
| D8 | The core is "sans-I/O": a pure state machine driven by events | Decided | Needed for DST, and it maps directly onto the Lean model. |
| D9 | Lean 4 is the proof assistant | Proposed | Executable models, current momentum, and Aeneas translates Rust to Lean. |
| D10 | M1 interface decisions I1–I11 (`docs/design/m1-interfaces.md`): sync driver-side storage traits, append + sync, poison on failed sync, drop the instance on a failed turn | Decided | Simple to fake and simulate; matches the fsync model; safe under fsync failures. |

---

## 3. Concepts

| Term | Meaning |
|------|---------|
| **Class** | A Rust type that implements `DurableObject`, registered under a name, for example `"counter"`. |
| **ObjectId** | `(class, key)`, where `key` is bytes. There is exactly one logical instance per ObjectId, forever. |
| **Turn** | Handling one input (a message or an alarm) from start to finish. A turn is atomic: all of its writes commit, or none do. |
| **Batch** | The writes a turn made (`put`, `delete`, `set_alarm`). One turn produces one batch. |
| **Log** | The ordered, durable list of an object's committed batches. It is the source of truth. |
| **LSN** | Log sequence number. It is per object and increases by 1 with each committed batch. |
| **Engine** | The materialized state: the result of applying the log. It is a cache that can be rebuilt from the log. |
| **Epoch** | In distributed mode, a counter that increases on every change of owner. It fences out stale owners. |
| **Gates** | The rules that tie execution to durability (§5.4). |

---

## 4. Guarantees

These are the properties we test and prove. Each has an ID that tests and
proofs refer to.

| ID | Guarantee |
|----|-----------|
| **G1 Single activation** | At any moment at most one instance of an ObjectId executes turns. In distributed mode: at most one owner can commit for each epoch. |
| **G2 Serial turns** | Turns of one object run one at a time. The committed state equals applying the committed batches in LSN order. |
| **G3 Atomic turns** | A turn's batch is applied completely or not at all, including across crashes. |
| **G4 Durable acks** | If a caller received a successful reply, the turn's batch survives any crash and any number of restarts. |
| **G5 No uncommitted output** | No reply or other effect leaves an object before every batch it depends on is durable (the output gate). |
| **G6 Read your writes** | Within a turn, reads see that turn's own earlier writes. Across turns, a turn sees every earlier committed turn. |
| **G7 Alarms fire** | A durably set alarm eventually fires at least once after its time, unless it is replaced or deleted first. (Liveness.) |
| **G8 Recovery is deterministic** | Recovering from the same durable bytes always produces the same state. |

Distributed mode adds:

| ID | Guarantee |
|----|-----------|
| **G9 Linear log** | Each object's log is a single chain. Two owners can never both commit at the same LSN. |
| **G10 Ownership converges** | After failures stop, ownership of each object settles on one live node. (Liveness.) |

**Delivery semantics.** A call gets **at most one** execution per attempt. If
the caller does not get a reply (for example, because of a timeout or a
crash), the turn may or may not have committed. The client retries with an
**idempotency key**, and the object stores the keys it has seen inside its
own batch. So with retries the effect is exactly-once. (Milestone M5.)

---

## 5. Programming model

### 5.1 Defining an object (sketch)

```rust
pub trait DurableObject: Sized + 'static {
    type Request: Codec;
    type Response: Codec;

    /// Called on activation. In-memory fields are a cache. Storage is the truth.
    fn activate(ctx: &mut Ctx<'_>) -> Result<Self>;

    /// One turn. Synchronous: storage reads come from local state,
    /// and writes are buffered in the turn's batch.
    fn handle(&mut self, ctx: &mut Ctx<'_>, req: Self::Request) -> Result<Self::Response>;

    /// One turn triggered by the alarm.
    fn alarm(&mut self, ctx: &mut Ctx<'_>) -> Result<()> { Ok(()) }
}

impl Ctx<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Bytes>>;
    fn list(&self, range: impl RangeBounds<Bytes>, limit: usize) -> Result<Vec<(Bytes, Bytes)>>;
    fn put(&mut self, key: &[u8], value: &[u8]);
    fn delete(&mut self, key: &[u8]);
    fn set_alarm(&mut self, at: Timestamp);
    fn delete_alarm(&mut self);
    fn now(&self) -> Timestamp;  // from the injected clock, never the system clock
}
```

### 5.2 Why handlers are synchronous (v1)

Cloudflare and celld allow `await` inside a handler, which interleaves
requests. v1 handlers are **synchronous**: a turn cannot be suspended in the
middle. This gives us:

- No interleaving inside an object, so G2 is trivial to state and prove.
- A turn is a pure function: `(state, input) -> (batch, response)`.
- Outbound calls to other objects become **effects** that are released after
  commit (the outbox, M6). They are not awaited inside the turn.

Async handlers are an open question (§14), not a v1 feature.

### 5.3 Turn lifecycle

```
input ─► [run handler on state + pending batches] ─► batch + response
                                                       │
                                       append batch to log (durable)
                                                       │
                                 release response / effects (output gate)
```

- If the handler returns an error or panics, the batch is discarded and the
  caller gets an error. Nothing is written.
- An empty batch (a read-only turn) still waits behind earlier batches before
  replying. It never replies with data that is not yet durable (G5).

### 5.4 Gates and pipelining

**Strict mode (M1):** turn *n+1* starts only after turn *n*'s batch is durable.
This is simple and slow.

**Pipelined mode (M3):** turn *n+1* may run against the state including turn
*n*'s *pending* batch. Batches are group-committed. Replies are released in
order, and only once every batch up to and including their own is durable.
If a commit fails, every turn that ran after it is discarded and its caller
gets an error.

**Proof obligation:** pipelined mode is observationally equivalent to strict
mode. No caller can tell them apart except by latency. This is a central
theorem for the Lean model (§11.3).

### 5.5 Activation and eviction

- An object activates on its first input: the runtime loads the engine state
  and replays any log records past the engine's applied LSN.
- An idle object is evicted from memory. Because all state is durable,
  eviction is free. Struct fields are lost, and that is by design.

### 5.6 Alarms

- Each object has at most one alarm (as in Cloudflare). `set_alarm` is part of
  the turn's batch, so it is durable exactly when the turn commits.
- The runtime keeps an index of the next alarm time across objects, and is
  driven by the injected clock.
- An alarm turn that fails is retried with backoff, so delivery is
  at-least-once (G7).

---

## 6. System structure

### 6.1 Layers

```
┌────────────────────────────────────────────────────────────┐
│ clifton-py (PyO3)     Python client: ns.get(id).call(msg)  │
├────────────────────────────────────────────────────────────┤
│ clifton-runtime       Real drivers: threads/tokio, files,  │
│                       system clock, S3 client              │
│ clifton-sim           Simulated drivers: seeded scheduler, │
│                       fake disk/bucket/clock/network       │
├────────────────────────────────────────────────────────────┤
│ clifton-core          Pure state machines (sans-I/O):      │
│                       object host, turn execution, gates,  │
│                       alarms, recovery, ownership protocol │
├────────────────────────────────────────────────────────────┤
│ clifton-storage       Traits: Engine, LogStore            │
│                       Log record format and codec          │
│                       Reference engine (in-memory BTreeMap)│
├──────────────────┬──────────────────┬──────────────────────┤
│ clifton-turso    │ clifton-log-file │ clifton-log-bucket   │
│ (Engine)         │ (LogStore, local)│ (LogStore, S3, M7)   │
└──────────────────┴──────────────────┴──────────────────────┘
```

### 6.2 Sans-I/O core

The core never performs I/O, reads the clock, spawns threads or draws random
numbers. It consumes **events** and emits **commands**:

```rust
enum Event   { Request{..}, LogAppended{lsn}, LogAppendFailed{..}, Tick{now}, EngineLoaded{..}, BucketReply{..}, .. }
enum Command { AppendLog{object, batch}, ApplyToEngine{..}, Reply{..}, SetTimer{at}, BucketOp{..}, .. }

fn step(&mut self, event: Event) -> Vec<Command>;
```

A **driver** executes commands and feeds the results back as events.
`clifton-runtime` is the real driver. `clifton-sim` is the simulated driver,
which decides the order of events from a seed.

Rule: **anything nondeterministic lives in a driver.** That covers time,
randomness, I/O completion order, scheduling and failures. If the core needs
one of these, it must receive it as an event.

### 6.3 Repository layout

```
Cargo.toml                 # workspace
crates/
  clifton-core/
  clifton-storage/
  clifton-turso/
  clifton-log-file/
  clifton-log-bucket/      # M7
  clifton-runtime/
  clifton-sim/
  clifton-py/
  clifton-examples/        # counter, chat room, rate limiter
spec/
  lean/                    # Lean 4 models and proofs
  invariants.md            # G1..G10 mapped to checkers and theorems
docs/
  posts/                   # drafts for articles
```

---

## 7. Storage

### 7.1 Two traits

The exact signatures are in `crates/clifton-storage/src/lib.rs` (decisions I1–I11 in
`docs/design/m1-interfaces.md`). Both traits are **synchronous and driver-side**: the core
never calls them. It emits `Append` / `Apply` / `Reload` commands; a driver executes them
and reports the results as events, and the simulator decides when (and whether) they
complete. The core reads through a separate `ReadView` trait.

```rust
/// Durable, ordered, per-object log. The source of truth.
/// Durability follows write + fsync: `append` buffers, `sync` makes everything appended durable.
trait LogStore {
    fn append(&mut self, record: &LogRecord) -> Result<(), StorageError>; // rejects gaps/duplicates
    fn sync(&mut self) -> Result<(), StorageError>;   // on Err: durability of pending records unknown
    fn read_from(&self, object: &ObjectId, from: Lsn) -> Result<Vec<LogRecord>, StorageError>;
    fn tail(&self, object: &ObjectId) -> Result<Lsn, StorageError>;
    fn objects(&self) -> Result<Vec<ObjectId>, StorageError>;
    fn truncate(&mut self, object: &ObjectId, upto: Lsn) -> Result<(), StorageError>;
}

/// Materialized state. A cache of the log that can be rebuilt.
trait Engine: ReadView {   // ReadView: get, range, alarm, applied_lsn
    fn apply(&mut self, record: &LogRecord) -> Result<(), StorageError>; // idempotent for lsn <= applied
    fn checkpoint(&mut self) -> Result<(), StorageError>;
    fn alarms(&self) -> Result<Vec<(ObjectId, Timestamp)>, StorageError>;
}
```

**A failed `sync` poisons the object** ("fsyncgate"): the pending caller gets
`Indeterminate`, queued callers get `Unavailable`, and the engine is rebuilt from what is
actually durable before the object serves again. A sync is never retried and assumed to
have succeeded.

Key point: the **engine does not need to be durable at commit time.** The
log is. The engine is synced lazily in checkpoints. This is the classic
write-ahead-log design, and it lets us plug in engines with very different
durability behavior. A buggy engine cannot violate G4 as long as recovery
replays the log.

### 7.2 Log record format (v1)

```
| magic u32 | version u8 | flags u8 | object_id len+bytes | epoch u64 | lsn u64 |
| payload_len u32 | payload (ops) | crc32c u32 (over everything before it) |

ops: Put{key, value} | Delete{key} | DeleteRange{start, end} | SetAlarm{ts} | DeleteAlarm
```

- Recovery reads records in order. A torn or corrupt **final** record is
  truncated, because it was never acknowledged. Corruption **before** the tail
  is a hard error that is reported, never silently skipped.
- The format is versioned from day one and documented in `spec/`.

### 7.3 Local log (`clifton-log-file`, embedded mode)

- One shared write-ahead log file per process, carrying records for many
  objects. This gives cheap group commit: one `fsync` for many turns.
- Segment files are rolled at a size limit, and old segments are deleted
  after a checkpoint.
- The durability rules are explicit and tested: `fsync` the file, and
  `fsync` the directory when a segment is created or renamed.

### 7.4 Engines

| Engine | Role |
|--------|------|
| `MemEngine` (BTreeMap) | Reference engine. It is the test oracle, and the default in the simulator. |
| `clifton-turso` | First real engine. Stores keys in a table `(object_id, key, value)` and keeps `applied_lsn` in a meta table. |
| Later | `redb`, `fjall`, SlateDB. Each one is a short blog post comparing the engines. |

**Turso and DST.** Investigate whether Turso's pluggable I/O layer can run on
our simulated disk. If it can, Turso runs inside the simulator. If it can't,
Turso is tested with real crash tests (§11.5), and the simulator uses
`MemEngine` with injected engine faults. Either way, G4 must not depend on
the engine being correct, because the log is the truth.

### 7.5 Recovery

1. Open the engine. For each object, read `applied_lsn`.
2. Replay log records with `lsn > applied_lsn`, in order.
3. Rebuild the alarm index.
4. Start accepting inputs.

G8 requires that steps 1 to 3 are a deterministic function of the durable bytes.

---

## 8. Commit path (embedded mode)

```
turn finishes ─► batch(lsn=n) appended to in-memory WAL buffer
                          │   (group commit window / size threshold)
                          ▼
                write segment + fsync ─► LogAppended{n} event
                          │
                          ├─► engine.apply(n) (can be async/lazy)
                          └─► release replies for all turns ≤ n (output gate)
```

---

## 9. Distributed mode (M7+, proposed)

The design follows celld's lessons: **the bucket is the coordinator.** There
is no consensus, membership protocol or failure detector. Machines are
replaceable, and the bucket holds the truth.

### 9.1 What the bucket must provide

- **Conditional create**: the write fails if the object already exists (`If-None-Match: *`).
- **Conditional overwrite**: the write fails if the object changed since it was read (`If-Match: <etag>`).
- **Strongly consistent reads and lists** after a write.

S3, GCS and Azure Blob support these today. A `clifton diagnose` command checks them.

### 9.2 Bucket layout

```
objects/<object_id>/log/<lsn>      # one batch (or a group of batches) per bucket object, conditional create
objects/<object_id>/snap/<lsn>     # snapshot of the object's state at lsn
objects/<object_id>/owner          # {epoch, node, lease_until}, conditional overwrite
nodes/<node_id>                    # node heartbeat/lease (routing and liveness only)
alarms/<bucketed time>/<object_id> # wake index, so alarms of inactive objects fire
```

### 9.3 Ownership and fencing (to be model-checked before coding)

Idea: **the log itself is the fence.** Log entries are created with a
conditional create at deterministic names (`log/<lsn>`). That makes each LSN
a slot that exactly one writer can fill.

1. To take over object `o`, node B reads `owner`, sees that the lease
   expired, and overwrites it conditionally to `epoch = e+1`.
2. B lists the log and finds the tail `n`. Then it conditionally creates
   `log/<n+1>` holding an **epoch record** `{epoch: e+1}`.
   - If that succeeds, the old owner A can never commit at `n+1` again, and
     because A writes LSNs in order, it can never commit anything again. A is
     fenced.
   - If it fails, A committed `n+1` first. B re-lists and tries again at the new tail.
3. A writes `log/<n+1>` with a conditional create too. If that fails, A
   learns it lost ownership, fails all pending turns and stops serving `o`.
4. **Pipelined uploads:** if A uploads `n+1` and `n+2` concurrently, `n+2`
   can succeed after B has claimed `n+1`. So: (a) A acknowledges a batch
   only once every lower LSN also succeeded, and (b) readers ignore any
   record whose epoch is lower than an earlier epoch record. The model must
   cover this case explicitly. It is exactly the kind of bug DST and Lean
   should catch.

**Safety (G1, G4, G9) does not depend on clocks.** Leases only provide
liveness and routing. One caveat must be stated honestly: **reads.** A
deposed owner can serve a stale read from memory until it notices that it
lost ownership. Options:
(a) read leases with a bounded clock drift assumption (stated explicitly), or
(b) read turns also commit a no-op marker. That is linearizable, at the cost
of latency. This must be decided in the model first (§14).

**Ambiguous bucket operations.** A request can succeed even though its
response is lost. The protocol must treat "unknown" as possibly succeeded:
re-read and compare contents. Turso and S3 clients both produce these cases,
and the simulator must inject them.

### 9.4 Optional fleet durability (later)

Like celld's `fleet` mode: acknowledge once one or two follower machines
hold the batch on disk, and upload to the bucket afterwards. This trades
dependency on the bucket's latency for a more complex protocol. It is only
worth doing after M7 is proven.

---

## 10. Python client (`clifton-py`)

- **Embedded mode:** the extension module embeds the runtime in the Python
  process. Rust object classes are compiled into a crate that the user builds
  with `maturin`. Python calls `ns = clifton.open(path); ns.get("counter", b"alice").call(msg)`.
- **Distributed mode:** a network client (HTTP or gRPC, to be decided) to a
  `clifton-server` binary that hosts the Rust classes.
- Messages are bytes on the wire. Both sides use the same `Codec`
  (MessagePack proposed).
- The API is both sync and asyncio (`pyo3-async-runtimes`). The GIL is
  released while waiting.
- The Python layer adds no guarantees and does no retries beyond those in
  §4. It is a thin wrapper and is tested with `pytest` plus Hypothesis.

---

## 11. Verification strategy

The core idea: **one specification, several ways of checking it.**

```
         spec/invariants.md  (G1..G10, in plain language)
           │                 │                    │
     Lean 4 model      DST checkers +       property tests,
     + proofs          reference model      Kani, loom, crash tests
           │                 │                    │
           └──── traces ─────┘                    │
                 (the Lean model run as a test oracle)
```

### 11.1 Ladder of techniques

| Level | Technique | Target |
|-------|-----------|--------|
| 1 | Unit tests | Everything |
| 2 | Property tests (`proptest`) | Codec round-trips, log format, engine vs `MemEngine` (differential) |
| 3 | Fuzzing (`cargo-fuzz`) | Log record parser, recovery on arbitrary bytes |
| 4 | Kani (bounded model checking) | Codec, CRC framing, LSN arithmetic, small state machines |
| 5 | loom | Any concurrent code in `clifton-runtime` (queues, group commit) |
| 6 | **DST** | Whole system: core + storage + simulated faults |
| 7 | Crash tests on real disks | `clifton-log-file`, Turso. Kill the process, reboot a VM, or use dm-flakey / LazyFS |
| 8 | Linearizability checking | Histories recorded from DST and from real runs |
| 9 | **Lean 4 proofs** | Turn semantics, gates, recovery, ownership/fencing protocol |

### 11.2 Deterministic simulation testing (`clifton-sim`)

**Controlled sources of nondeterminism:** clock, randomness, task and event
ordering, I/O completion order and results, network delivery, and crashes.
All of it is derived from one `u64` seed.

**Simulated disk:**
- Writes go to a volatile buffer and become durable only after `fsync`.
- A crash may drop unsynced writes, keep a random subset of them, or tear the
  last write at the level of a sector or page.
- Faults that can be injected: `EIO`, `ENOSPC`, a slow `fsync`, latent
  corruption (bit flips, which the CRC must catch).
- An optional "lying fsync" mode documents what we do **not** survive.

**Simulated bucket:** latency distributions, transient errors, **ambiguous
results** (the operation applied but the reply was lost), and correct
conditional-write semantics. An optional mode injects consistency bugs to
check that our checkers catch them.

**Workloads:** randomized clients that call objects with idempotency keys,
timers and alarms, node crashes and restarts, and partitions in distributed
mode.

**Checkers** (run during and after every simulation):
- A reference model (a per-object `BTreeMap` together with the acknowledged
  history). After each crash and recovery, the state must contain every
  acknowledged batch (G4), with no partial batches (G3) and no gaps (G9).
- An at-most-one-active-instance monitor (G1).
- Output gate: no reply was observed before its LSN was durable in the
  simulated disk or bucket (G5).
- Liveness: once faults stop, every pending alarm fires and ownership settles
  within a bound (G7, G10).

**Techniques borrowed from FoundationDB, TigerBeetle and celld:**
- `buggify!()` points in the code that misbehave only in simulation.
- **Swarm testing:** each seed randomly turns fault types on or off.
- **Mutation testing of the protocol:** deliberately broken variants behind
  feature flags. For example: "acknowledge before fsync", "skip the epoch
  record", "replay without the CRC check". CI fails if the checkers do *not*
  catch them. This tests the tests.
- Every failing seed is replayable, can be shrunk, and is saved as a
  regression test.
- CI runs a fixed seed corpus. A nightly job runs millions of fresh seeds.

### 11.3 Lean 4 (`spec/lean`)

Scope: **the protocols, not the whole codebase.**

1. **Turn semantics:** objects as state machines over batches. Prove G2, G3
   and G6.
2. **Durability and recovery:** a model of the log and engine with crashes at
   any point, including partial engine application and torn tail records.
   Prove G4 and G8 for the recovery algorithm in §7.5.
3. **Pipelining:** prove that pipelined mode is observationally equivalent
   to strict mode (§5.4), including commit failures.
4. **Ownership and fencing (§9.3):** any interleaving of nodes, crashes,
   ambiguous bucket operations and lease expiry. Prove G1 and G9, and prove
   that no acknowledged batch is lost across a change of owner.

**Connecting the proofs to the Rust code:**
- Lean 4 models are *executable*. We export model traces and compare them
  with traces from `clifton-sim` (differential testing against the proven
  model).
- `clifton-core` is written in a subset of Rust that Aeneas can translate
  (safe Rust, no trait objects in the hot core), so the real code of selected
  functions can be translated to Lean and proved, not just the model.
- Optional: a TLA+ or Stateright model of §9.3 for fast exploration of the
  state space before investing in proofs.

### 11.4 Invariant traceability

`spec/invariants.md` maps every guarantee to its checks:

```
G4 Durable acks
  - Lean:  Clifton.Recovery.ack_durable
  - DST:   checker::durable_acks
  - Mutants: ack_before_fsync, skip_dir_fsync
  - Crash tests: crash/log_file_power_loss
```

### 11.5 Crash testing on real disks

The simulator tests our assumptions about disks. Real crash tests check
those assumptions against actual filesystems: kill -9 loops, LazyFS (which
drops unsynced data), and VM power-off tests in CI on Linux. Results feed back
into the disk model in the simulator.

---

## 12. Working with subagents

Implementation is done by subagents (DeepSeek V4). The responsibilities are split:

| Owned by us (design) | Delegated (implementation) |
|----------------------|----------------------------|
| This document, `spec/invariants.md` | Crate implementations against fixed traits |
| Public traits and types, log format | Drivers, codecs, engines |
| Checkers, reference model, protocol mutants | Workload generators, scaffolding |
| Lean statements of theorems | Proof attempts, reviewed by us |

Rules for each task:
1. The task names its crate, the traits it implements, and the acceptance
   criteria: which tests or seeds must pass, and which mutants must be caught.
2. Subagents may not change checkers, invariants or theorem statements.
   They propose changes, and we decide.
3. Every PR runs: `cargo fmt`, `clippy -D warnings`, unit and property tests,
   a DST seed corpus, and mutant detection.
4. Model choice: `deepseek-v4-pro` for the core, the simulator and storage;
   flash models for scaffolding, bindings and docs.

Writing angle: *does DST catch bugs that an LLM wrote?* Track each bug the
simulator finds: who wrote it, which checker caught it, and which seed.

---

## 13. Roadmap

| Milestone | Content | Main lesson / article |
|-----------|---------|------------------------|
| **M0** | Workspace, CI, `spec/invariants.md`, Lean project skeleton | Specifying before building |
| **M1** | `clifton-core` (strict mode) + `MemEngine` + in-memory log | Sans-I/O design |
| **M2** | `clifton-sim` with simulated disk, crashes, checkers, mutants. `clifton-log-file` | DST from scratch |
| **M3** | Pipelined gates + group commit. Lean proof of equivalence to strict mode | Output gates, proofs |
| **M4** | Lean: recovery and durability proofs. Trace comparison with the simulator | Linking proofs and code |
| **M5** | `clifton-turso` engine, idempotency keys, alarms | Pluggable engines, exactly-once |
| **M6** | Python client (embedded), outbox for object-to-object calls | PyO3 |
| **M7** | Distributed: bucket log store, ownership protocol (model first, then code) | Coordinating without consensus |
| **M8** | Real crash tests, linearizability checking, benchmarks | Simulation vs reality |

---

## 14. Open questions

1. **Async handlers?** Allow `await` within a turn, with input gates as in
   Cloudflare, or keep turns synchronous and use effects?
2. **Reads in distributed mode:** read leases (assumes a bound on clock
   drift) or committed read markers (§9.3)?
3. **Object-to-object calls:** outbox semantics and delivery guarantees (M6).
4. **Codec:** MessagePack, bincode or protobuf for messages?
5. **Network protocol** for distributed mode and the remote Python client:
   HTTP/JSON, gRPC or a custom protocol?
6. **Turso inside the simulator:** is its I/O layer pluggable enough? (§7.4)
7. **Snapshots in the bucket:** format and frequency, and how they interact
   with truncating the log.
8. **Lean vs Rocq (Coq):** confirm Lean 4 after a small prototype in M0.

---

## 15. References

- Cloudflare Durable Objects documentation, and the blog posts on input/output gates and SQLite-backed storage.
- celld (denoland/celld, archived; merged into Cloudflare workerd): its guarantees, testing and DST articles.
- FoundationDB: "Testing Distributed Systems w/ Deterministic Simulation" (Will Wilson).
- TigerBeetle: the VOPR simulator and its write-ups on storage faults.
- Litestream / LTX format.
- "Files are hard" (Dan Luu); "All File Systems Are Not Created Equal" (OSDI '14); LazyFS.
- Jepsen / Elle; Porcupine (linearizability checking).
- Aeneas (Rust to Lean); Kani; loom; Stateright; madsim; turmoil.
