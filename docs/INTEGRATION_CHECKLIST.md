# Integration Checklist

Peregrine's logic is exchange-agnostic; its correctness on Monad depends on matching each
external contract's real interface. This checklist enumerates every point where the bot or
executor touches a third-party contract, what must be confirmed against the **live Monad
deployment**, and how to verify it. Complete every item on a mainnet fork before running
with real capital.

> Verify on a Monad mainnet **fork** (`anvil --fork-url`), not a public testnet — the goal
> is to exercise the real deployed bytecode and ABIs, not a separate test chain.

## 1. Flash-loan interface (highest priority)

`PeregrineExecutor` implements an ERC-3156-style callback: `onFlashLoan(...)` returning
`keccak256("ERC3156FlashBorrower.onFlashLoan")`, and `simulate()` calls
`flashLoan(address,address,uint256,bytes)`.

- [ ] Confirm the **Morpho** deployment's flash entrypoint and callback selector. Morpho
      Blue natively uses `flashLoan(address token, uint256 assets, bytes data)` with an
      `onMorphoFlashLoan(uint256,bytes)` callback — **not** ERC-3156. If the Monad Morpho
      is not an ERC-3156 wrapper, align `simulate()`, `onFlashLoan`, and the return magic.
- [ ] Confirm the **Neverland** (Aave-V3 fork) flash entrypoint. Aave V3 uses
      `flashLoanSimple(...)` with an `executeOperation(address,uint256,uint256,address,bytes)`
      callback. Align the executor accordingly, or confirm an ERC-3156 adapter exists.
- [ ] Confirm the flash **fee** basis points read by `read_neverland_fee()`
      (`FLASHLOAN_PREMIUM_TOTAL()` selector `0xbc0604a0`).

Verification: run `_executeDIVE` end-to-end against the real lender on a fork; assert the
`Profit` event fires and the loan is repaid.

## 2. DEX router calldata

### Uniswap V4 (`encode_univ4_swap`)
- [ ] Replace the hand-rolled `execute(bytes,bytes[])` body with the real UniversalRouter
      `V4_SWAP` action program (`SWAP_EXACT_IN_SINGLE` + `SETTLE_ALL` + `TAKE_ALL`) encoding
      the correct `PoolKey`. Confirm against a real V4 swap on a fork — a passing
      "selector present" unit test does **not** prove the calldata executes.
- [ ] Confirm `fee_to_tick_spacing` matches the fee tiers actually deployed on Monad.

### CLOB routers (Kuru / Crystal / MondayTrade)
- [ ] Confirm each venue's market-order selector and argument order. The current encoders
      assume `marketOrder(address,bool,uint256,uint256)` (`0xc7debd7e`) for all three; verify
      each independently on the Monad explorer — they are different exchanges.
- [ ] Confirm `min_received` / slippage semantics per venue.

## 3. Event decoders (price graph)

- [ ] Confirm the exact **OrderFilled/TradeExecuted** signatures and which fields are
      indexed for Kuru, Crystal, and MondayTrade. The decoders read `amount_in`/`amount_out`
      from the first two data words; if the real events place other non-indexed fields first,
      adjust the offsets. Prices are decimal-normalized (`normalize_fill_price`), so token
      decimals must be registered via `SIX_DECIMAL_TOKENS`.
- [ ] Confirm the **Uniswap V4** `Swap` and `Initialize` signatures and the `sqrtPriceX96`
      position in the swap data.
- [ ] Confirm the **Neverland** `Supply`/`Borrow`/`Repay`/`LiquidationCall` signatures and
      indexed layout (Aave-V3 fork).

## 4. Market depth (sizing input)

- [ ] The CLOB indexers currently use the real observed fill notional as a conservative
      depth lower bound (no synthetic multiplier). For accurate sizing, wire a real depth
      source: the market contract's on-chain inventory (`balanceOf(market)` of the quote
      token) or a book-snapshot query. Do not size large flash loans off a single fill.

## 5. Pyth payload decode

- [ ] Validate `decode_pyth_price_update` against real Pyth `updatePriceFeeds` calldata on
      Monad (Accumulator "PNAU" and legacy VAA paths). Confirm the attestation field offsets
      and that the plausibility guards do not drop valid feeds.
- [ ] Set `PYTH_FEED_MON_USD` to the real MON/USD feed id (the built-in default is a
      placeholder sentinel).

## 6. Reserve configuration (STRIKE)

- [ ] Confirm Neverland's `getReserveData(address)` return layout and the
      liquidation-bonus/threshold bit positions used by `fetch_liquidation_bonus`.

## 7. Addresses and feeds

- [ ] Every address in `.env` set to a real Monad deployment (no zero addresses;
      `Config::validate()` enforces the required ones at startup).
- [ ] `CHAIN_ID` set to Monad mainnet.
- [ ] `NEVERLAND_DEPLOY_BLOCK` and `PEREGRINE_DEPLOY_BLOCK` set to skip genesis scans.

## Sign-off

Do not fund strategy wallets until sections 1–7 are checked and an independent review of the
executor contract has been completed.
