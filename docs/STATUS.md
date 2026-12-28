# Project status and how to continue

For a maintainer agent picking up the project. (Implementer subagents follow `AGENTS.md`.)

## Roles

- **Seth** owns the project. The goal is learning and writing about advanced testing
  (deterministic simulation testing, Lean 4 proofs) by building a durable objects library.
- **The maintainer agent** designs with Seth: it writes `ARCHITECTURE.md`, `spec/invariants.md`,
  the interfaces in `docs/design/`, the checkers and the theorem statements, and it reviews all
  delegated work. `AGENTS.md`'s "do not edit" rules are for implementers, not the maintainer;
  the maintainer edits the spec only with Seth's agreement.
- **Implementer subagents** (DeepSeek: `deepseek/deepseek-v4-pro` with **medium** thinking for core
  work, flash models for scaffolding) implement against fixed interfaces.

## Rules from Seth

- Hobby project: **no paid services.** CI uses only free GitHub-hosted runners on the public repo; long simulation runs stay modest (10–20 minutes).
- Licenses: dual MIT / Apache-2.0, keep both.

## Lessons about delegating (M1)

- Tasks must be small: one file or one goal per task, `cargo check` after each edit. Large tasks or
  "high" thinking hit the provider's 5-minute response timeout.
- Long subagent conversations get slow; prefer a fresh subagent per step, with everything it needs
  written in files (the design note, the review findings), not in chat.
- Review everything. In M1 the subagents' own tests found 0 of 7 real bugs; reading the code found
  6, and the maintainer's model-based test (`crates/clifton-core/tests/model.rs`) is the strongest
  test. Mutation-check each important test by planting the bug by hand.

## Done

- **M0**: workspace, CI (`.github/workflows/ci.yml`), `spec/invariants.md`, Lean project, licenses.
  `crates/clifton-core/clippy.toml` enforces the sans-I/O rule mechanically.
- **M1** (merged to `main`): `clifton-storage` (types, `ReadView`/`Engine`/`LogStore`, `recover`,
  `mem::{MemEngine, MemLog}`), `clifton-core` (`DurableObject`, `Ctx`, `Host` in strict mode).
  Design: `docs/design/m1-interfaces.md` (decisions I1–I11, D10). Review: `docs/design/m1-review.md`
  (bugs B1–B7, all fixed with regression tests). 35 tests; all four checks pass.

## Open items

1. `spec/invariants.md`: check names don't match the real test names (e.g. it lists
   `core::prop_state_equals_log_replay`; the test is `prop_g2_state_equals_log_replay`), and every
   status is still `planned`. Update with Seth's go-ahead.
2. Test-driver shortcuts to fix in M2: `Reload` in `tests/support` crashes the whole `MemLog`;
   `MemLog` can't report which records are synced vs buffered.
3. ~~Repository URL placeholder~~: done, `https://github.com/Sedward/clifton`.
4. Lean (`elan`) is installed in `~/.elan` but not on PATH: `export PATH="$HOME/.elan/bin:$PATH"`.

## Next: M2, the deterministic simulator

Proposed (not yet started), same process as M1: the maintainer drafts interfaces and checkers in
`docs/design/m2-*.md` for Seth's review, then delegates in small steps.

- `clifton-sim`: a seeded scheduler (one `u64` seed decides event order, I/O completion and faults).
- A simulated disk: unsynced writes may be lost, kept, partially kept or torn on crash; injectable
  `EIO`, `ENOSPC`, slow fsync, bit flips (ARCHITECTURE.md §11.2).
- Checkers from `spec/invariants.md` (G1–G8) run during and after each simulation.
- Protocol mutants as `mutant_*` cargo features; CI fails if a checker misses one. Start with the two
  hand-checked in M1 (reads ignore the overlay; reply before sync).
- `clifton-log-file`: the on-disk log (record format in ARCHITECTURE.md §7.2), run under the
  simulated disk.
