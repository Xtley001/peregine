# Monad Deployments & Interfaces

Authoritative registry of the real Monad mainnet contracts Peregrine integrates with, the
exact interfaces the bot/executor must match, and the source for each. **Every address must
be re-verified against the Monad explorer before funding wallets** — protocols upgrade and
docs lag. Chain id is the first thing to confirm.

- **Network:** Monad mainnet — **chain id `143`** (mainnet live since 2025-11-24).

## Core protocol addresses

| Protocol | Contract | Address | Source |
|---|---|---|---|
| Uniswap v4 | PoolManager | `0x188d586ddcf52439676ca21a244753fa19f9ea8e` | Uniswap deployments |
| Uniswap v4 | UniversalRouter | `0x0d97dc33264bfc1c226207428a79b26757fb9dc3` | Uniswap deployments |
| Uniswap v4 | Permit2 | `0x000000000022D473030F116dDEE9F6B43aC78BA3` | canonical |
| Morpho | Morpho (singleton) | `0xD5D960E8c380B724a48AC59E2DfF1b2CB4a1eAee` | Morpho docs |
| Pyth | Pyth (upgraded) | `0xB754BA51E3861Ac0Cb67f73CD046dE790A36508d` | Pyth docs |
| Kuru | KuruFlowRouter | `0x0d3a1BE29E9dEd63c7a5678b31e847D68F71FFa2` | Kuru docs |
| Kuru | Router (market factory) | `0xd651346d7c789536ebf06dc72aE3C8502cd695CC` | Kuru docs |
| Kuru | KuruFlowEntrypoint (aggregator) | `0xb3e6778480b2E488385E8205eA05E20060B813cb` | Kuru docs |
| Kuru | MarginAccount | `0x2A68ba1833cDf93fa9Da1EEbd7F46242aD8E90c5` | Kuru docs |
| Crystal | Router / Factory | `0x4e77071D619Aa164cA6427547aefA41AC51BE7A0` | Crystal docs |
| Aave v3 | Pool | *fill from Aave address book (Monad)* | Aave docs |

> **Naming:** the codebase's "Neverland" refers to the **Aave v3** deployment on Monad
> (the executor already uses Aave's `liquidationCall`/`getReserveData`). Rename to Aave when
> the encoders are finalized, and set `NEVERLAND_POOL` to the real Aave v3 Pool.
>
> **"MondayTrade" has no verified Monad deployment** — treat it as removed until a real
> contract is confirmed. Do not fund a venue that may not exist.

## Interfaces the code must match

### Morpho flash loan (primary, 0 fee)
```solidity
// on the Morpho singleton
function flashLoan(address token, uint256 assets, bytes calldata data) external;
// callback on the borrower (this executor):
function onMorphoFlashLoan(uint256 assets, bytes calldata data) external;
// borrower must approve Morpho to pull back `assets` (no premium).
```
The current executor implements ERC-3156 `onFlashLoan` — **must be changed** to
`onMorphoFlashLoan` (and repay via approve, 0 fee). See INTEGRATION_CHECKLIST §1.

### Aave v3 flash loan (fallback) + liquidation
```solidity
function flashLoanSimple(address receiver, address asset, uint256 amount,
                         bytes calldata params, uint16 referralCode) external;
// callback on the receiver:
function executeOperation(address asset, uint256 amount, uint256 premium,
                          address initiator, bytes calldata params) external returns (bool);
// liquidation (already used):
function liquidationCall(address collateral, address debt, address user,
                         uint256 debtToCover, bool receiveAToken) external;
function getReserveData(address asset) external view returns (/* Aave v3 ReserveData */);
```

### Kuru swap (real interface — replaces coded `marketOrder`)
```solidity
// KuruFlowRouter
function anyToAnySwap(
    address[] calldata marketAddresses,
    bool[]    calldata isBuy,
    bool[]    calldata nativeSend,
    address   debitToken,
    address   creditToken,
    uint256   amount,
    uint256   minAmountOut
) external payable returns (uint256 amountOut);

event KuruRouterSwap(address msgSender, address debitToken, address creditToken,
                     uint256 amountIn, uint256 amountOut);
```
The indexer must decode `KuruRouterSwap` (not `OrderFilled`) and discover markets from the
Router factory. The `venue_router` encoder must build `anyToAnySwap` calldata.

### Uniswap v4 (UniversalRouter)
Swaps go through the UniversalRouter `execute(bytes commands, bytes[] inputs)` with a
`V4_SWAP` command whose input is an encoded **Actions** program
(`SWAP_EXACT_IN_SINGLE` + `SETTLE_ALL` + `TAKE_ALL`) carrying the `PoolKey`. The hand-rolled
encoder in `venue_router.rs` must be replaced with this real encoding and fork-tested.

### Pyth
Use the upgraded contract. Feed ids come from the Pyth price-feed-id registry; set
`PYTH_FEED_MON_USD` to the real MON/USD id (the built-in default is a placeholder).

## Sources
- Uniswap v4 deployments — https://developers.uniswap.org/contracts/v4/deployments
- Morpho addresses — https://docs.morpho.org/get-started/resources/addresses/
- Morpho flash loans — https://docs.morpho.org/learn/concepts/flashloans/
- Pyth EVM addresses — https://docs.pyth.network/price-feeds/core/contract-addresses/evm
- Kuru contracts — https://docs.kuru.io/contracts/Contract-addresses , https://docs.kuru.io/contracts/Router
- Crystal contracts — https://docs.crystal.exchange/developer-resources/contract-addresses
- Aave v3 on Monad — https://blog.monad.xyz/blog/aave-live-on-monad , https://aave.com/docs/aave-v3/smart-contracts/pool
