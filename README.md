# Clifton

Clifton is a **durable objects library** written in Rust, with a Python client.
Each object has a name, runs one turn at a time, and owns transactional storage.
Clifton combines deterministic simulation testing (DST), a formal model in Lean 4,
property tests, and crash tests to show that the system is correct and durable.

**Status: pre-alpha, M0.**

## Documentation

- [Architecture](ARCHITECTURE.md)
- [Specification & Invariants](spec/invariants.md)
- [Agent instructions](AGENTS.md)

## Development

All of these must pass:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
(cd spec/lean && lake build)
```

## License

Licensed under either of

- [MIT license](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)

at your option.