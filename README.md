# Peregrine

Flash-loan MEV system for the Monad L1. Four atomic strategies, zero capital at rest.

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](./LICENSE)
[![Rust](https://img.shields.io/badge/rust-2021-orange.svg)](https://www.rust-lang.org)
[![Chain: Monad](https://img.shields.io/badge/chain-Monad-8247e5.svg)](https://monad.xyz)
[![Status: pre-mainnet](https://img.shields.io/badge/status-pre--mainnet-yellow.svg)](./docs/INTEGRATION_CHECKLIST.md)

Peregrine detects and executes atomic, flash-loan-funded MEV on Monad: cross-venue
arbitrage, LST depeg arbitrage, lending liquidations, and Pyth oracle backruns. Every
opportunity is simulated in a forked REVM before submission, and profit is booked only
from confirmed on-chain receipts. No strategy holds inventory — all capital is borrowed
and repaid inside a single transaction. Before mainnet, complete the
[integration checklist](./docs/INTEGRATION_CHECKLIST.md).

## Strategies

| ID | Name   | Edge |
|----|--------|------|
| 1  | DIVE   | Cross-venue arbitrage — buy on the underpriced venue, sell on the other (AMM ↔ CLOB) |
| 4  | MOLT   | LST depeg arbitrage — buy shMON/sMON/gMON at a discount, redeem or sell at NAV |
| 5  | STRIKE | Flash liquidation — repay an unhealthy Neverland position, seize and sell collateral |
| 7  | PULSE  | Oracle backrun — trade the lag between a Pyth price update and DEX repricing |

## Architecture

```mermaid
flowchart TD
    N[Monad node · IPC/WS] --> BL[main.rs block loop · ~500ms]
    N --> PY[Pyth mempool watcher]
    IDX[Indexers: UniV4 · Kuru · Crystal · MondayTrade · LST · Neverland] --> G[(Price graph)]
    G --> BL
    PY --> G
    BL --> SC[scan_dive / scan_molt / scan_strike]
    PY --> SP[scan_pulse]
    SC --> SIM[SimEngine · REVM fork · 50ms timeout]
    SP --> SIM
    SIM --> EX[execute · eth_sendRawTransactionSync · per-strategy nonce]
    EX --> RP[ReceiptPoller · books realized profit on status=1]
    RP --> M[Prometheus :9090 → Grafana]
```

See [docs/ARCHITECTURE.md](./docs/ARCHITECTURE.md) for the full data flow, module map, and
concurrency model.

## Build

```bash
cargo build --release
```

## Deploy contracts

```bash
cd contracts
forge install
forge test
forge script script/Deploy.s.sol --rpc-url "$MONAD_RPC_URL" --broadcast
```

`Deploy.s.sol` deploys `PeregrineTimelock` first, then `PeregrineExecutor` with the
timelock as its sixth constructor argument. Both addresses are logged.

## Configure

```bash
cp .env.example .env
# Fill in every value — CHAIN_ID has no default and is a hard startup failure if missing.
```

Peregrine is designed to run co-located with a Monad node on bare metal and connects over
a local IPC socket by default, falling back to WebSocket. See
[RUNBOOK.md](./RUNBOOK.md#1-bare-metal-deployment) for the bare-metal deployment guide.

## Deployed contracts

| Contract | Address | Notes |
|---|---|---|
| `PeregrineExecutor` | `set post-deploy` | Flash callback + strategy dispatch |
| `PeregrineTimelock` | `set post-deploy` | 24h delay on `unpause()` and admin ops |

| Protocol dependency | Env var | Notes |
|---|---|---|
| Morpho flash vault | `MORPHO_VAULT` | Primary flash source (0 bps) |
| Neverland pool | `NEVERLAND_POOL` | Liquidations + fallback flash (verify interface) |
| Uniswap V4 PoolManager | `UNISWAP_V4_PM` | AMM price feed + swap venue |
| Pyth | `PYTH_CONTRACT` | Oracle updates for PULSE and STRIKE |

## Run

```bash
./target/release/peregrine
```

For production, run under systemd (`peregrine.service`) with the pre-flight validator —
see [RUNBOOK.md](./RUNBOOK.md).

## Testing

```bash
cargo test                                  # unit + integration
cd contracts && forge test --fuzz-runs 10000  # contract fuzz suite
```

## Security

Four dedicated EOA signers (one per strategy, nonces never shared); a 24-hour timelock on
resume/admin operations; an operator kill switch; and an automatic phantom-profit halt
when REVM predictions stop matching on-chain results. Full model and disclosure process in
[SECURITY.md](./SECURITY.md).

## Status

Pre-mainnet. The venue integrations (flash-loan callback interface, DEX router calldata,
CLOB order ABIs, Pyth payload decode) must be verified against the live Monad deployments
before running with real capital — the required steps are tracked in
[docs/INTEGRATION_CHECKLIST.md](./docs/INTEGRATION_CHECKLIST.md).

## Contributing

See [CONTRIBUTING.md](./CONTRIBUTING.md) for the dev setup, build, and PR process.

## License

Released under the [MIT License](./LICENSE).
