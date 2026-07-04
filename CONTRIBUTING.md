# Contributing

## Development setup

```bash
# Rust toolchain
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# Foundry (contracts)
curl -L https://foundry.paradigm.xyz | bash && foundryup
```

## Build and test

```bash
cargo build --release
cargo test                                   # unit + integration
cargo clippy --all-targets -- -D warnings    # lint
cargo fmt --all -- --check                    # formatting

cd contracts
forge build
forge test --fuzz-runs 10000
```

## Repository layout

```
peregrine/
├── src/            # Rust bot: block loop, strategies, indexers, sim, submit
├── contracts/      # Solidity executor + timelock, Foundry tests, deploy script
├── scripts/        # ops shell scripts (pause, unpause, pre-flight)
├── docs/           # architecture, integration checklist
├── tests/          # integration tests
└── peregrine.service  # systemd unit
```

## Conventions

- Rust must pass `cargo fmt` and `cargo clippy -D warnings` before a PR.
- Match the surrounding style: aligned struct/field blocks, module-level doc comments.
- Every finding-driven fix references its identifier in a comment (e.g. `Finding #H3`).
- Solidity targets `solc 0.8.28` with `via_ir` and the Cancun EVM (Monad supports
  EIP-1153 transient storage and EIP-5656 `MCOPY`).
- No new panics in the hot path — prefer saturating/`try_into` conversions over `.unwrap()`.

## Pull requests

1. Branch from `main`.
2. Keep changes focused; one concern per PR.
3. Include tests for new behavior.
4. Ensure `cargo test` and `forge test` pass locally.
5. Do not commit `.env`, keys, or `target/`.

## Verifying venue integrations

Any change to a router encoder, event decoder, or flash interface must be validated against
the real deployed contract on a Monad mainnet fork before merge. See
[docs/INTEGRATION_CHECKLIST.md](./docs/INTEGRATION_CHECKLIST.md).
