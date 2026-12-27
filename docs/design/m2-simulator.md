# M2: the deterministic simulator (draft for review)

Status: **accepted** (Seth, after review: decisions follow the recommendations in §4). Decisions
are numbered S1–S14; §4 records how Q1–Q4 were resolved.

M2 delivers:

1. `clifton-log-file`: the real on-disk log, written against a filesystem trait.
2. `clifton-sim`: a simulated filesystem with crash and fault semantics, a seeded scheduler, a
   workload, and a simulated process (host + engine + file log) that crashes and restarts.
3. Checkers for G2–G8 that run in every simulation.
4. Protocol mutants that CI requires the checkers to catch.
5. A seed corpus in `cargo test`, a CLI for long runs, and exact replay of any failing seed.

The goal, in one sentence: **run the real `Host` and the real file log against a hostile but
honest disk, under thousands of schedules, and have independent checkers say whether any
acknowledged write was lost, any reply was wrong, or any reply left before its data was durable.**

---

## 1. Shape

```
   seed ─► SimRng ─► swarm config (which faults, how often, how big the workload)
                         │
            ┌────────────┴─────────────────────────────────────────┐
            │ Sim (single thread, virtual time, one event queue)   │
            │                                                      │
            │  Workload ──calls──►  Process                        │
            │                       ├─ Host<KvAlarmObj>  (real)    │
            │                       ├─ SimEngine (MemEngine +      │
            │                       │   checkpoint snapshots)      │
            │                       └─ FileLog<SimFs>    (real)    │
            │                              │                       │
            │                         SimFs (shared, survives      │
            │                         crashes: it is "the disk")   │
            │                                                      │
            │  History (invokes, replies, crashes)  ──► Checkers   │
            └──────────────────────────────────────────────────────┘
```

Everything runs on one thread. "Concurrency" is the scheduler choosing, with the RNG, which pending
event happens next.

---

## 2. Decisions

### S1. The file log is written against an `Fs` trait

`clifton-log-file` never touches `std::fs`. It takes a filesystem:

The trait is path-based (no file handles) and lives in `crates/clifton-log-file/src/fs.rs`:
create, exists, append, read, size, truncate, sync, sync_dir, list, remove. Directories are
implicit (the part of a path before its last `/`).

`StdFs` (real files) lives in `clifton-runtime` (M8 tests it against real disks). `SimFs` lives in
`clifton-sim`. *Why:* the log's framing, torn-tail handling and fsync discipline are exactly the
code most likely to be wrong, so the simulator must run the real thing, not a stand-in like
`MemLog`.

### S2. SimFs: the disk model

Each file has **durable bytes** (what survives a crash) and **cached bytes** (what reads return).
Each directory has durable and cached entries.

| Operation | Effect |
|-----------|--------|
| `append`, `truncate` | change the cached bytes only; recorded as pending writes |
| `sync(file)` | cached bytes become durable (unless a fault fires) |
| `create`, `remove` | change cached directory entries only |
| `sync_dir(dir)` | cached entries become durable |
| **power loss** | cached state is rebuilt from durable state, plus what the crash model keeps |
| **process restart** | nothing: the page cache belongs to the kernel and survives a process exit |

**Crash model** (per file, independently, chosen by the RNG):
- keep none of the pending writes, or
- keep a **prefix** of them, where the last kept write may be **torn** at a 512-byte sector
  boundary (the sectors before the tear are new data, the rest keep their old contents or are zeros).

A file whose creation was not made durable by `sync_dir` may vanish entirely.

This is the refinement of assumption A2 for appends; see Q1 for why it is a prefix and not an
arbitrary subset.

### S3. SimFs reproduces fsyncgate

When an injected fault makes `sync(file)` fail, SimFs does what Linux did before 2018 (and in part
still does):
- the call returns `EIO`;
- a random **prefix** of the pending writes reaches the durable state (the last one possibly torn),
  but **all** of them stay in the cache, so reads still return them;
- the pending writes are marked clean, so the **next `sync` succeeds** without them.

So after a failed fsync, reading the file shows data that may not be on disk, and a retried fsync
lies. Hence S4.

### S4. After a failed sync, the log rewinds to its last good sync

M1's `Command::Reload` asks the driver to make the engine reflect the durable log. With a file log,
re-reading the files is wrong after a failed fsync (S3): the page cache still holds records that
may not be on disk. **Restarting the process is not enough either**, because the page cache
survives a process restart. (A first draft of this document said "restart", and was wrong.)

What the log does know is the length of each segment at its **last successful sync**: everything up
to there is durable. So `Reload` is handled by **rewinding**:

1. `FileLog::rewind()`: truncate the current segment to its last synced length (and delete any
   segment created after the last successful sync), then `sync` and `sync_dir`. If that sync fails
   too, the disk is not usable: the process stops (a fatal error; the supervisor restarts it, A6).
2. Rebuild the engine from the log (`recover`), then feed `Reloaded`.

**The log is poisoned until it rewinds.** The log is shared by all objects, so after one failed
sync, every `append` and `sync` fails (`StorageError::Io("log poisoned")`) until `rewind`. Without
this, another object could append after the failure, get a "successful" (lying, S3) sync and an
acknowledgement, and then be cut off by the rewind: a lost acknowledged write. The driver turns the
errors into `SyncFailed` for every object with pending appends, and handles every `Reload` with a
rewind (a no-op if the log is not poisoned).

Every record that is dropped belonged to a turn whose caller got `Indeterminate` or no reply, so
nothing acknowledged is lost. Afterwards, cached and durable bytes agree again, so new appends cannot
land after a hole.

**Known limitation** (documented, not tested by default): if the process is killed between the
failed sync and the rewind, the restarted process reads the cache and cannot know what is durable.
PostgreSQL has the same window. A swarm option `kill_after_sync_failure` (off in the corpus)
demonstrates it, the way a "lying fsync" mode would.

Mutant: `mutant_reload_from_page_cache` (reload by re-reading the files without rewinding). The
checkers must catch it: a later power loss leaves a hole followed by acknowledged records.

### S5. Log record format and torn-tail rule

The format is ARCHITECTURE.md §7.2 (epoch is written as 0 until M7), encoded little-endian, with
CRC32C over the whole record. CRC32C is implemented in-crate (about 30 lines, table-driven) instead
of adding a dependency; it is also a good first Kani target.

Recovery reads the segments in order and decodes records until the end:
- **End of the last segment, cleanly:** done.
- **An invalid record** (bad magic, bad length, bad CRC, or too short) **in the last segment, with
  nothing valid after it:** this is a torn tail. Truncate the file there (and `sync` it).
- **An invalid record followed by any valid record**, or in any segment but the last: this is
  corruption. Recovery fails with `StorageError::Corrupt`. Never skip it silently (A3).
- LSNs per object must increase by exactly 1 across the log, or recovery fails with `Corrupt`.

### S6. Segments and checkpoints

- One shared log for all objects; one `sync` covers many turns (group commit).
- Segment files `log/<first-global-seq>.seg`, rolled at a size limit (small in the simulator, so it
  rolls often). **Before rolling, the current segment is synced**, then the new one is created;
  `sync` covers `sync_dir` for new segments. Syncing before the roll guarantees that only the last
  segment can have a torn tail, which is what the recovery rule in S5 assumes (found while writing
  the task for the file log).
- The sim engine (`SimEngine`) is a `MemEngine` plus a **checkpoint snapshot**: `checkpoint()` copies
  the state; a crash resets the engine to the last snapshot. So the engine is "durable at the last
  checkpoint", like a real engine with lazy flushing.
- After a checkpoint the driver may delete segments whose records are all covered by the
  checkpoint (`LogStore::truncate`). Mutant: `mutant_truncate_before_checkpoint`.

### S7. One seed decides everything

`SimRng` is a small PRNG implemented in-crate (SplitMix64 to seed, xoshiro256** to generate), not
the `rand` crate. *Why:* the stream for a given seed must never change when a dependency is
upgraded, or every saved failing seed stops reproducing.

Every choice the simulation makes comes from that one stream, in a fixed order: the swarm config,
the workload, the scheduling order, fault injection and the crash model.

### S8. Swarm testing

Each seed first draws its configuration: which fault kinds are on (sync failures, write errors,
`ENOSPC`, crashes, torn writes, bit flips), their rates, the number of objects (1 to 8), the number
of calls (10 to 300), engine lag, checkpoint frequency and segment size. A seed with only crashes
tests different things from a seed with only fsync failures, and both find bugs that a seed with
everything on at a low rate misses.

### S9. The scheduler

The sim keeps a queue of pending happenings, each with a virtual due time: client calls, log syncs
(group commit: one sync covers every append so far), engine applies (may lag), alarm wake-ups,
crashes, and faults. At each step it picks the earliest due time; among happenings due at the same
time it picks one with the RNG. Latencies are drawn from the RNG.

Constraints the scheduler respects because the driver contract (M1) requires them: engine applies
per object in LSN order; `Tick`s never go backwards.

### S10. The test object and workload

`KvAlarmObj`: a request is a list of ops (`Put`, `Delete`, `DeleteRange`, `Get`, `List`,
`SetAlarm(delay)`, `DeleteAlarm`, `Fail`). Its alarm handler writes the key `fired/<time>` and never
re-arms. Requests and alarms are drawn by the workload from the RNG over a small key space, so turns
read each other's writes.

### S11. The history and the checkers

The sim records a **history**: `Invoke { call, object, ops, at }`, `Reply { call, result, at }`,
`Crash { at }`, `Restart { at }`, plus `AlarmCommitted { object, lsn, at }`. Checkers read the
history and, where needed, the **durable state of SimFs**, never the host's private state. They are
written by the maintainer (AGENTS.md rule 1).

| Checker | Checks | How |
|---------|--------|-----|
| `g4_durable_acks` | G4, G3 | After every restart, the recovered engine state of each object equals the model state after **exactly** the batches in the recovered log, and every call that got `Ok` and wrote is in that log at its LSN with its batch. |
| `g5_output_gate` | G5 | At each `Reply(Ok)` of a writing call, the sim runs a **shadow crash**: it clones SimFs, crashes the clone, runs real recovery on it, and requires the batch to be there. (Sampled: a configurable fraction of replies, because it is expensive.) |
| `g2_g6_linearizable` | G2, G6 | Per object, the recovered log is a total order. A writing call's reply must equal the model run on the log prefix before its LSN. A read-only call's reply must equal the model on **some** prefix `k` with `k ≥` the last LSN acknowledged before the call was invoked and `k ≤` the last LSN appended before it replied. (A linearizability check that needs no search, because the log fixes the order.) |
| `g7_alarms_fire` | G7 | After the workload ends, the sim turns faults off and runs until quiet. Then no object may still have an alarm due before the end time, and every alarm that was due fired (has a `fired/...` key) at least once. |
| `g8_recovery_deterministic` | G8 | After every crash, recover from two clones of the durable state and compare (state, alarms, LSNs); then recover a third time from the bytes the first recovery left and compare again. |
| `determinism` | the simulator itself | Run each seed twice; the hashes of the two histories must match. |

`Indeterminate` replies are handled by the log: the checker does not guess whether the batch
committed; the recovered log says so.

Corruption is a pass, not a failure, **if it is detected**: when bit flips are on and recovery
returns `Corrupt`, the run ends there as "detected corruption" (A3). If a bit flip goes undetected
and a checker fails, that is a real bug.

### S12. Mutants

Mutants are cargo features named `mutant_*`, off by default, each a small `#[cfg(feature = ...)]`
change in the code under test. They are written by the maintainer, not by implementers.

| Mutant | Crate | Must be caught by |
|--------|-------|-------------------|
| `mutant_ack_before_fsync` | core | `g5_output_gate`, `g4_durable_acks` |
| `mutant_reads_skip_overlay` | core | `g2_g6_linearizable` |
| `mutant_ignore_sync_error` (treat `SyncFailed` as `Synced`) | core | `g4_durable_acks` |
| `mutant_reload_from_page_cache` (S4) | log-file | `g4_durable_acks` |
| `mutant_no_poison` (S4: keep accepting appends after a failed sync) | log-file | `g4_durable_acks` |
| `mutant_skip_crc` | log-file | `g4_durable_acks` (bit flips) |
| `mutant_skip_dir_fsync` | log-file | `g4_durable_acks` (segment vanishes) |
| `mutant_no_tail_truncate` | log-file | `g4_durable_acks` / recovery error after the next crash |
| `mutant_truncate_before_checkpoint` | sim driver | `g4_durable_acks` |
| `mutant_drop_alarm_on_recovery` | storage | `g7_alarms_fire` |

`scripts/mutants.sh` builds each mutant and runs the seed corpus. It **succeeds only if every mutant
is caught**, and CI runs it. This is how we test the tests.

### S13. Seeds, replay and regressions

- `cargo test -p clifton-sim` runs a fixed corpus (seeds `0..256`, small workloads) in well under a
  minute.
- `cargo run -p clifton-sim --release -- run --seeds 0..100000` for long runs; nightly CI runs fresh
  random seeds.
- A failure prints the seed, its swarm config, the checker's message, the last 50 history entries,
  and the command that replays it: `cargo run -p clifton-sim -- replay <seed> --trace`.
- **Shrinking (simple):** `replay <seed> --shrink` reruns the same seed with smaller workload limits
  (fewer calls, fewer objects) while it still fails, and reports the smallest. Not as good as
  proptest's shrinking, but cheap and good enough to start.
- Every seed that ever found a bug goes in `crates/clifton-sim/regressions.txt` with a one-line
  note, and is part of the corpus forever.

### S14. What stays out of M2

- `buggify!()` inside `clifton-core`: it needs randomness, which the core may not have. Faults come
  only from the simulated world for now.
- A "lying fsync" mode (we do not survive it; documenting that is enough for now).
- Network, buckets, multiple processes (M7).
- Pipelined gates and cross-object group commit in the host (M3). Group commit at the log level
  (one `sync` per batch of appends) is in M2.

---

## 3. Delegation plan (small tasks, in order)

| Task | Who | Content |
|------|-----|---------|
| T1 | maintainer | Skeletons: `Fs`, `SimFs` API, `SimRng`, history types, checker trait, mutant feature names. |
| T2 | maintainer | `SimRng` + `SimFs` with unit tests of every row of S2 and S3 (Q4). |
| T3 | subagent | `clifton-log-file`: CRC32C, record codec (+ proptest round-trip), `FileLog<F: Fs>: LogStore`, recovery per S5, segments per S6, `rewind` per S4. |
| T4 | subagent | The sim driver and scheduler (S4, S6, S9), workload (S10), history (S11). |
| T5 | maintainer | The checkers (S11) and the mutants (S12). |
| T6 | subagent | CLI (run / replay / shrink), corpus test, `scripts/mutants.sh`, CI jobs. |
| T7 | maintainer | Run, triage what the simulator finds, update `spec/invariants.md` (with Seth). |

---

## 4. Resolved questions

Seth asked for the recommendations to be adopted; revisit them when the project has taught us more.

- **Q1. Crash model:** a **prefix** of pending writes per file, the last possibly torn. Stated as an
  assumption (refines A2). Filesystems that reorder appends are future work and a blog post.
- **Q2. Bit flips:** injected only into records that have a later valid record (detectable). The
  limitation (a flip in the final record looks like a torn tail) goes into `spec/invariants.md`
  under A3. Redundant headers are a later milestone.
- **Q3. Corpus size:** tuned after T4 so the corpus stays under a minute in debug builds.
- **Q4. SimFs:** written by the **maintainer** (task T2 moves from subagent to maintainer). It is the
  fault model: a bug in it would hide bugs everywhere.
