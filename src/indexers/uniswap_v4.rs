// src/indexers/uniswap_v4.rs — UniswapV4 PoolManager swap event indexer.
// Verify UNISWAP_V4_PM address on Monad explorer before deploying.

use crate::{
    price_graph::{update_edge, PriceGraph},
    types::Venue,
};
use alloy::{
    primitives::{Address, B256, U256},
    providers::Provider,
    rpc::types::Filter,
};
use dashmap::DashMap;
use eyre::Result;
use std::sync::Arc;

/// Pool ID → (token0, token1, fee_tier) cache
/// Populated by scanning Initialize events at startup.
type PoolIdCache = Arc<DashMap<B256, (Address, Address, u32)>>;

/// V4 PoolManager Swap event signature
const SWAP_TOPIC: &str =
    "Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24)";

/// Subscribe to V4 Swap events and update the price graph.
pub async fn subscribe_uniswap_v4(
    provider:     Arc<impl Provider + 'static>,
    graph:        PriceGraph,
    pool_manager: Address,
    pool_cache:   PoolIdCache,
) -> Result<()> {
    let filter = Filter::new()
        .address(pool_manager)
        .event(SWAP_TOPIC);

    let mut log_stream = provider.subscribe_logs(&filter).await?;

    tracing::info!("Uniswap V4 indexer subscribed at {:?}", pool_manager);

    while let Some(log) = futures::StreamExt::next(&mut log_stream).await {
        let block    = log.block_number.unwrap_or(0);
        let tx_idx   = log.transaction_index.unwrap_or(0) as u64;
        let pool_id  = log.topics().get(1).copied().unwrap_or_default();

        // Look up token pair and fee tier from pool ID
        let (token0, token1, fee_tier_bps) = match pool_cache.get(&pool_id) {
            Some(v) => *v,
            None => {
                tracing::debug!("Unknown pool_id {:?} — not in cache", pool_id);
                continue;
            }
        };

        match decode_v4_swap_data(&log.data.data) {
            Ok((sqrt_price_x96, liquidity)) => {
                // Finding #H3: normalize the raw token1/token0 price to human units by
                // correcting for the two tokens' decimals.
                let raw_price = sqrt_price_x96_to_price(sqrt_price_x96);
                let dec0 = crate::sizing::token_decimals_for(token0) as i32;
                let dec1 = crate::sizing::token_decimals_for(token1) as i32;
                let price = raw_price * 10f64.powi(dec0 - dec1);
                if price <= 0.0 || !price.is_finite() { continue; }

                // Reserves in human units of each token (constant-product approximation
                // from in-range liquidity L: reserve0 = L/sqrtP, reserve1 = L*sqrtP).
                let liq_f  = liquidity as f64;
                let sqrt_p = raw_price.sqrt();
                let reserve_0 = if sqrt_p > 0.0 { (liq_f / sqrt_p) / 10f64.powi(dec0) } else { 0.0 };
                let reserve_1 = (liq_f * sqrt_p) / 10f64.powi(dec1);
                // USD proxy: reserve1 valued at `price` plus reserve0 (Finding #H4: estimate).
                let liquidity_usd = (reserve_0 + reserve_1 * price).max(0.0);

                // fee_tier_bps from pool cache; market_id = None for AMMs.
                update_edge(
                    &graph,
                    token0, token1, Venue::UniswapV4,
                    price, liquidity_usd, reserve_0.max(0.0), reserve_1.max(0.0), block, tx_idx,
                    fee_tier_bps,   // ← was missing
                    None,           // ← was missing; AMMs don't use market_id
                );
            }
            Err(e) => {
                tracing::warn!("Failed to decode V4 swap at block {}: {}", block, e);
            }
        }
    }

    Ok(())
}

/// Initialize pool cache by scanning historical Initialize events.
pub async fn init_pool_cache(
    provider:     &impl Provider,
    pool_manager: Address,
    from_block:   u64,
) -> Result<PoolIdCache> {
    let cache: PoolIdCache = Arc::new(DashMap::new());

    let filter = Filter::new()
        .address(pool_manager)
        .event("Initialize(bytes32,address,address,uint24,int24,address,uint160,int24)")
        .from_block(from_block);

    let logs = provider.get_logs(&filter).await?;
    tracing::info!("Loaded {} V4 pool initializations from history", logs.len());

    for log in logs {
        if let (Some(&pool_id), Some(&t0_topic), Some(&t1_topic)) = (
            log.topics().get(1),
            log.topics().get(2),
            log.topics().get(3),
        ) {
            let token0: Address = Address::from_slice(&t0_topic[12..]);
            let token1: Address = Address::from_slice(&t1_topic[12..]);
            // Fee in pips from first 3 bytes of data; convert to bps (pips / 100)
            let fee_pips: u32 = if log.data.data.len() >= 4 {
                u32::from_be_bytes([
                    log.data.data[0],
                    log.data.data[1],
                    log.data.data[2],
                    log.data.data[3],
                ])
            } else { 3000 };
            let fee_tier_bps = fee_pips / 100; // 3000 pips = 30 bps

            cache.insert(pool_id, (token0, token1, fee_tier_bps));
        }
    }

    Ok(cache)
}

/// Convert a Q64.96 sqrt price to a raw (un-decimal-adjusted) token1/token0 price.
/// Finding #M4: sqrtPriceX96 can be up to ~2^160, which overflows u128. We build the
/// f64 from the big-endian byte halves instead of calling `.to::<u128>()` (which panics).
fn sqrt_price_x96_to_price(sqrt_price_x96: U256) -> f64 {
    let b  = sqrt_price_x96.to_be_bytes::<32>();
    let hi = u128::from_be_bytes(b[0..16].try_into().unwrap_or([0u8; 16])) as f64;
    let lo = u128::from_be_bytes(b[16..32].try_into().unwrap_or([0u8; 16])) as f64;
    let sp = hi * 2f64.powi(128) + lo;
    let q96 = 2f64.powi(96);
    let sqrt = sp / q96;
    sqrt * sqrt
}

fn decode_v4_swap_data(data: &[u8]) -> Result<(U256, u128)> {
    if data.len() < 96 {
        return Err(eyre::eyre!("V4 swap data too short: {} bytes", data.len()));
    }
    let sqrt_price_x96 = U256::from_be_slice(&data[64..96]);
    let liquidity = if data.len() >= 128 {
        u128::from_be_bytes(data[112..128].try_into().unwrap_or([0u8; 16]))
    } else {
        0u128
    };
    Ok((sqrt_price_x96, liquidity))
}
