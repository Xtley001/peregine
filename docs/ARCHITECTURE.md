# Architecture

Peregrine is a single Rust process that watches a Monad node, maintains an in-memory price
graph from DEX and lending events, scans four strategies each block, simulates candidates in
a forked REVM, and submits the profitable ones with per-strategy nonce management. Profit is
booked only from confirmed on-chain receipts.

## Module map

```
src/
├── main.rs            # block loop, task orchestration, node connection/failover
├── config.rs          # env-driven Config with fail-fast validation
├── types.rs           # Venue, Strategy, PriceEdge, BorrowPosition, ArbOpportunity, SimResult
├── price_graph.rs     # lock-free DashMap price graph (token_in, token_out, venue) → edge
├── sizing.rs          # AMM impact model, golden-section flash sizing, decimal helpers
├── simulation.rs      # REVM fork execution of PeregrineExecutor.simulate(bytes)
├── submit.rs          # tx build/sign/submit, receipt poller, flash-liquidity checks, PnL
├── venue_router.rs    # per-venue swap encoders + per-strategy calldata encoders
├── monitor.rs         # node health/failover, gas budgets, win-rate + alert system
├── metrics.rs         # Prometheus registry and HTTP endpoint
├── strategies/
│   ├── dive.rs        # cross-venue arbitrage
│   ├── molt.rs        # LST depeg arbitrage
│   ├── strike.rs      # flash liquidation
│   └── pulse.rs       # Pyth oracle backrun
└── indexers/
    ├── uniswap_v4.rs  # V4 PoolManager Initialize/Swap → price graph
    ├── kuru.rs        # Kuru CLOB fills → price graph
    ├── crystal.rs     # Crystal CLOB fills → price graph
    ├── monday_trade.rs# MondayTrade CLOB fills → price graph
    ├── lst.rs         # LST DEX price + NAV → MOLT discount detection
    ├── lending.rs     # Neverland positions → STRIKE, with pre-sign
    └── pyth.rs        # Pyth mempool watcher → MON price, PULSE, STRIKE repricing
```

## Data flow

```mermaid
flowchart TD
    subgraph node[Monad node]
      B[Block stream]
      L[Log subscriptions]
      MP[Pending tx stream]
    end

    L --> IDX[Indexers]
    IDX --> G[(Price graph · DashMap)]
    IDX --> POS[(Positions · DashMap)]
    IDX --> LST[(LST states · DashMap)]
    MP --> PYW[Pyth watcher]
    PYW --> G
    PYW --> POS
    PYW -->|PULSE opps| CH[[mpsc channel]]

    B --> LOOP[Block loop]
    G --> LOOP
    POS --> LOOP
    LST --> LOOP
    CH --> LOOP

    LOOP -->|spawn_blocking| SCAN[scan_dive · scan_molt · scan_strike]
    LOOP --> SIM[SimEngine · buffer_unordered 8 · 50ms timeout]
    SCAN --> SIM
    SIM -->|passing| SUB[execute_opportunity]
    SUB -->|PendingTx| RP[ReceiptPoller]
    RP -->|status=1| PNL[DailyPnl + Prometheus]
    RP -->|divergence| HALT{{halt flag}}
    HALT --> LOOP
```

## Concurrency model

- **Block loop** (`main.rs`) is the single writer of execution decisions. It runs once per
  block (~500 ms on Monad), merges static and graph-discovered pairs, and dispatches scans.
- **Strategy scans** run on `spawn_blocking` so the CPU-bound graph traversal never stalls
  the async runtime.
- **Simulation** runs each candidate in an isolated REVM fork via `spawn_blocking` behind a
  `buffer_unordered(8)` cap and a 50 ms per-sim timeout, so a slow RPC fork cannot block the
  loop or saturate the node.
- **Indexers** are independent long-lived tasks; each owns a log subscription and writes into
  the shared `DashMap`s. The price graph stores both edge directions (`price` and `1/price`).
- **Pyth watcher** reads the pending-tx stream, updates the shared MON price atomically
  (`f64` bit pattern in an `AtomicU64`), rebuilds STRIKE pre-signs, and feeds PULSE
  opportunities to the block loop over an `mpsc` channel.
- **Receipt poller** is the only component that books profit. It polls every 250 ms, decodes
  the executor's `Profit` event to value realized profit, and sets the halt flag when
  realized profit diverges from simulation.

## Node connection (bare metal)

`connect_node` prefers a local **IPC** socket (co-located node), then the primary WebSocket,
then a backup WebSocket. The health monitor signals the block loop to reconnect on failure.
See [RUNBOOK.md](../RUNBOOK.md#1-bare-metal-deployment).

## Flash-loan lifecycle

1. Scanner sizes the loan and encodes strategy calldata (`venue_router.rs`).
2. `SimEngine` calls `PeregrineExecutor.simulate(bytes)` in a REVM fork; the executor takes
   the flash loan, runs the strategy, and returns the balance delta as profit.
3. If simulated profit clears the threshold, `execute_opportunity` builds an EIP-1559 tx
   with a per-strategy priority-fee bid and submits it via `eth_sendRawTransactionSync`.
4. On-chain, `onFlashLoan` dispatches by strategy id, enforces the profit floor, sweeps
   profit to `PROFIT_WALLET`, and repays the lender — all atomically.
5. The receipt poller confirms `status=1`, books realized profit, and updates metrics.
