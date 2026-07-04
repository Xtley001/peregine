# Changelog

All notable changes to Peregrine are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions follow SemVer.

## [Unreleased]

### Fixed
- Removed a duplicated `lazy_static!` block in `metrics.rs` that redefined every metric and
  broke compilation.
- Corrected an undefined `debt_asset` binding in the lending `Repay` handler.
- Passed the price graph to `subscribe_neverland` so STRIKE pre-signs can resolve CLOB
  market ids (argument-arity fix).
- Introduced `src/lib.rs` so the binary and the integration tests link against one crate;
  fixed the `BorrowPosition` literal in the integration test.
- MOLT now computes NAV: the staking-event stream calls `handle_nav_event`, so `discount_pct`
  updates and the strategy can detect opportunities (previously NAV stayed zero).
- STRIKE now recomputes health factors from Pyth mempool updates: the collateral→feed map is
  wired at startup (previously the price-aware liquidation path was dead).
- MOLT routes CLOB legs through the real market contract address from the price-graph edge
  instead of the LST token address.

### Changed
- Prices from every indexer (Kuru, Crystal, MondayTrade, Uniswap V4) are decimal-normalized,
  so cross-venue spreads are meaningful for pairs with mismatched token decimals.
- CLOB depth uses the real observed fill notional — the synthetic `×10` multiplier was
  removed. Accurate book-depth sourcing is tracked in the integration checklist.
- PnL books **realized** profit decoded from the executor's on-chain `Profit` event, feeding
  `peregrine_profit_usd_actual`; the phantom-profit guard now compares realized-vs-simulated
  (with an added early halt on three consecutive sub-50% shortfalls).
- Per-strategy priority-fee fractions (`DIVE/MOLT/STRIKE/PULSE_PRIORITY_FEE_FRACTION`) are
  read from config and applied per strategy, matching the documented bidding policy.
- STRIKE uses `MIN_LIQUIDATION_PROFIT_USD` as its own floor, never below `MIN_PROFIT_USD`.
- Uniswap V4 `sqrtPriceX96` conversion no longer risks a `u128` overflow panic.
- Reverts are classified by reason into `peregrine_reverts_by_class`.

### Removed
- Dead code: the non-PULSE `watch_pyth_mempool`, `select_flash_source`, `CascadeModel`,
  `get_spread`, `count_fresh_edges`, `log_graph_summary`, `GasBudget::new`,
  `GasBudget::remaining`, `build_strike_access_list_hint`, and the unused
  `latency_target_ms` config field.

### Added
- `src/lib.rs`, `LICENSE`, `SECURITY.md`, `CONTRIBUTING.md`, this changelog,
  `docs/ARCHITECTURE.md`, and `docs/INTEGRATION_CHECKLIST.md`.

## [1.0.0]

- Initial Peregrine release: DIVE, MOLT, STRIKE, PULSE strategies; REVM simulation;
  `PeregrineExecutor` + `PeregrineTimelock`; systemd deployment and Prometheus metrics.
