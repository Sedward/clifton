# Instructions for agents working on Clifton

Read `ARCHITECTURE.md` before you change anything. `spec/invariants.md` is the contract.

## Hard rules

1. **Do not edit** `ARCHITECTURE.md`, `spec/invariants.md`, checkers in `clifton-sim`, protocol mutants, or the *statements* of Lean theorems. Propose changes in your report instead.
2. `clifton-core` is sans-I/O: no `std::fs`, `std::net`, `std::time::{SystemTime, Instant}`, threads, `rand`, or async runtimes. Everything nondeterministic arrives as an event.
3. No `unsafe` code. No `unwrap()`/`expect()` outside tests, except where an invariant makes failure impossible and a comment says which one.
4. Iterate deterministically: no `HashMap`/`HashSet` iteration that affects behavior in core, storage or sim. Use `BTreeMap`/`BTreeSet` (or an index map).
5. Refer to invariants by ID in code comments and test names (`G4`, `g4_durable_acks`).
6. Do not add dependencies without stating why in your report.

## Before you finish

All of these must pass:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
(cd spec/lean && lake build)
```

## Your report

State: what you changed, which acceptance criteria pass (with the commands you ran), anything you could not do, and any changes you propose to the spec.
