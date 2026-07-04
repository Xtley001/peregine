// src/indexers/lst.rs — Liquid Staking Token price monitor (MOLT strategy)
//
// lst.rs — LST price indexer (shMON, sMON, gMON) for MOLT strategy.
//          each LST/MON pool and updates dex_price_usd + discount_pct.
//          Previously initialized states with all-zero prices and returned Ok(())
//          immediately — MOLT could never find an opportunity.
//
// Architecture:
//   - For each LST token, we watch its primary DEX pool (Kuru or UniswapV4)
//     for swap events to track the live DEX price.
//   - NAV is approximated from the last recorded exchange rate event from the
//     staking contract (shMON/sMON/gMON each emit a rate update on stake/unstake).
//   - discount_pct = (nav_usd - dex_price_usd) / nav_usd
//
// NOTE: This implementation subscribes to swap events generically.
//       Wire in the exact pool addresses and event signatures for each LST
//       once they are verified on Monad testnet.

use crate::{
    price_graph::{update_edge, PriceGraph},
    types::{LstState, Venue},
};
use alloy::{
    primitives::{Address, B256, U256},
    providers::Provider,
    rpc::types::Filter,
};
use dashmap::DashMap;
use eyre::Result;
use std::sync::Arc;

pub type LstStateMap = Arc<DashMap<Address, LstState>>;

/// Uniswap V4 Swap event topic (same as main indexer)
const SWAP_TOPIC: &str =
    "Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24)";

/// Generic ERC-4626 / LST rate update event (covers shMON, sMON, gMON patterns)
/// Each protocol uses a slightly different event — verify and specialize per LST.
const DEPOSIT_TOPIC:  &str = "Deposit(address,address,uint256,uint256)";
const WITHDRAW_TOPIC: &str = "Withdraw(address,address,address,uint256,uint256)";

/// Monitor LST DEX prices and NAV for the MOLT strategy.
///
/// Subscribe to on-chain LST price events and maintain the LST price state.
/// Each LST entry is (token_address, name, instant_redeem, dex_pool, lst_contract).
/// dex_pool:      the AMM/CLOB pool for LST↔MON swaps
/// lst_contract:  the staking contract that emits exchange rate events
pub async fn subscribe_lst_prices(
    provider:   Arc<impl Provider + 'static>,
    lst_states: LstStateMap,
    _graph:     PriceGraph, // reserved: LST DEX prices are tracked in lst_states, not the shared graph
    lst_tokens: Vec<(Address, String, bool, Address, Address)>,
    // (token, name, instant_redeem, dex_pool_addr, lst_staking_contract)
    mon_price_atomic: Arc<std::sync::atomic::AtomicU64>,
) -> Result<()> {
    tracing::info!("LST monitor started for {} tokens", lst_tokens.len());

    // Initialize states
    for (token, name, instant_redeem, _dex_pool, _lst_contract) in &lst_tokens {
        lst_states.insert(*token, LstState {
            token:          *token,
            name:           name.clone(),
            dex_price_usd:  0.0,
            nav_usd:        0.0,
            discount_pct:   0.0,
            instant_redeem: *instant_redeem,
            last_block:     0,
        });
    }

    // Collect all pool addresses and LST contract addresses to watch
    let pool_addrs: Vec<Address>     = lst_tokens.iter().map(|(_, _, _, p, _)| *p).collect();
    let contract_addrs: Vec<Address> = lst_tokens.iter().map(|(_, _, _, _, c)| *c).collect();

    // Build a token → (pool, lst_contract) lookup
    let pool_map: std::collections::HashMap<Address, (Address, Address)> = lst_tokens
        .iter()
        .map(|(tok, _, _, pool, contract)| (*tok, (*pool, *contract)))
        .collect();

    // Subscribe to DEX swap events on all LST pools
    let swap_filter = Filter::new()
        .address(pool_addrs.clone())
        .event(SWAP_TOPIC);

    // Subscribe to LST staking contract events for NAV tracking
    let nav_filter = Filter::new()
        .address(contract_addrs)
        .events([DEPOSIT_TOPIC, WITHDRAW_TOPIC]);

    let provider2   = provider.clone();
    let lst_states2 = lst_states.clone();
    let mon_price2  = mon_price_atomic.clone();
    let lst_tokens2 = lst_tokens.clone();

    // Spawn NAV update stream (separate task).
    // Finding #H1: previously this loop decoded nothing and never called
    // handle_nav_event, so nav_usd stayed 0.0 forever and MOLT could never
    // detect a discount. It now forwards each staking-contract event into
    // handle_nav_event, which updates nav_usd and recomputes discount_pct.
    tokio::spawn(async move {
        let Ok(mut nav_stream) = provider2.subscribe_logs(&nav_filter).await else {
            tracing::error!("[LST] failed to subscribe to NAV/staking events — MOLT discount will not update");
            return;
        };
        while let Some(log) = futures::StreamExt::next(&mut nav_stream).await {
            let block     = log.block_number.unwrap_or(0);
            let mon_price = f64::from_bits(mon_price2.load(std::sync::atomic::Ordering::Relaxed));
            handle_nav_event(&log, &lst_tokens2, &lst_states2, mon_price, block);
        }
    });

    // Main DEX swap stream — updates dex_price_usd on every fill
    let Ok(mut swap_stream) = provider.subscribe_logs(&swap_filter).await else {
        tracing::error!("LST: failed to subscribe to swap events");
        return Ok(());
    };

    while let Some(log) = futures::StreamExt::next(&mut swap_stream).await {
        let block        = log.block_number.unwrap_or(0);
        let pool_address = log.address();

        // Find which LST this pool belongs to
        for (token, _, _, dex_pool, _) in &lst_tokens {
            if *dex_pool != pool_address { continue; }

            // Decode amounts from Swap log (int128 amount0, int128 amount1 in data)
            if log.data().data.len() < 32 { continue; }
            let amount0_raw = i128::from_be_bytes(
                log.data().data[16..32].try_into().unwrap_or([0u8; 16])
            );
            let amount1_raw = i128::from_be_bytes(
                log.data().data.get(48..64)
                    .and_then(|s| s.try_into().ok())
                    .unwrap_or([0u8; 16])
            );

            if amount0_raw == 0 { continue; }

            // price = |amount1| / |amount0| — LST per MON
            // dex_price_usd = (MON/LST ratio) × mon_price_usd
            let lst_per_mon  = amount1_raw.unsigned_abs() as f64 / amount0_raw.unsigned_abs() as f64;
            let mon_price = f64::from_bits(mon_price_atomic.load(std::sync::atomic::Ordering::Relaxed));
            let dex_price    = if lst_per_mon > 0.0 { mon_price / lst_per_mon } else { 0.0 };

            if let Some(mut state) = lst_states.get_mut(token) {
                state.dex_price_usd = dex_price;
                state.last_block    = block;
                // Recompute discount
                if state.nav_usd > 0.0 && dex_price > 0.0 {
                    state.discount_pct = (state.nav_usd - dex_price) / state.nav_usd;
                }
                tracing::debug!(
                    "[LST] {} dex_price=${:.4} nav=${:.4} discount={:.3}%",
                    state.name, dex_price, state.nav_usd, state.discount_pct * 100.0
                );
            }
        }
    }

    Ok(())
}

/// Handle a NAV-related event (Deposit or Withdraw on LST staking contract).
/// Extracts the exchange rate (shares issued / assets deposited) to update nav_usd.
fn handle_nav_event(
    log:        &alloy::rpc::types::Log,
    lst_tokens: &[(Address, String, bool, Address, Address)],
    lst_states: &LstStateMap,
    mon_price:  f64,
    block:      u64,
) {
    let contract = log.address();
    for (token, name, _, _, lst_contract) in lst_tokens {
        if *lst_contract != contract { continue; }

        // ERC-4626 Deposit event: (assets, shares) — data bytes 0-31 = assets, 32-63 = shares
        if log.data().data.len() < 64 { continue; }
        let assets_raw = U256::from_be_slice(&log.data().data[0..32]);
        let shares_raw = U256::from_be_slice(&log.data().data[32..64]);

        let assets: f64 = assets_raw.to::<u128>() as f64;
        let shares: f64 = shares_raw.to::<u128>() as f64;
        if shares <= 0.0 || assets <= 0.0 { continue; }

        // exchange_rate = assets / shares (MON per LST share)
        // nav_usd = exchange_rate × mon_price_usd
        let exchange_rate = assets / shares;
        let nav_usd       = exchange_rate * mon_price;

        if let Some(mut state) = lst_states.get_mut(token) {
            state.nav_usd    = nav_usd;
            state.last_block = block;
            if state.dex_price_usd > 0.0 {
                state.discount_pct = (nav_usd - state.dex_price_usd) / nav_usd;
            }
            tracing::debug!(
                "[LST] {} NAV updated: rate={:.6} nav=${:.4}",
                name, exchange_rate, nav_usd
            );
        }
    }
}
