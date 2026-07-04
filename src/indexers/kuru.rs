// src/indexers/kuru.rs — Kuru Exchange CLOB order fill subscriber
//
// Kuru is a fully on-chain CLOB on Monad.
// Subscribe to OrderFilled events → track best bid/ask → update price graph.
// Use fill price as the current market price for DIVE detection.
//
// kuru.rs — Kuru CLOB depth event indexer.
//   fee_tier_bps and market_id were missing, causing a compile error.
//   fee_tier_bps = 10 (Kuru default 0.10% = 10 bps).
//   market_id = Some(market) — the CLOB market contract address.
//   scan_dive() uses market_id to build correct marketOrder calldata.

use crate::{
    price_graph::{update_edge, PriceGraph},
    types::Venue,
};
use alloy::{
    primitives::{Address, U256},
    providers::Provider,
    rpc::types::Filter,
};
use dashmap::DashMap;
use eyre::Result;
use std::sync::Arc;

// Kuru OrderFilled — check exact signature on Kuru docs / Monad explorer
// Typical: OrderFilled(bytes32 orderId, address maker, address taker,
//                      address tokenIn, address tokenOut, uint256 amountIn, uint256 amountOut)
const ORDER_FILLED_TOPIC: &str = "OrderFilled(bytes32,address,address,address,address,uint256,uint256)";

/// Default Kuru fee tier in basis points (0.10% = 10 bps).
/// Overridden by real fee from pool creation event once that is wired.
const KURU_DEFAULT_FEE_BPS: u32 = 10;

/// Track running depth estimate per market pair
type DepthCache = Arc<DashMap<(Address, Address), f64>>;

pub async fn subscribe_kuru(
    provider:      Arc<impl Provider + 'static>,
    graph:         PriceGraph,
    kuru_factory:  Address,
    depth_cache:   DepthCache,
    market_list:   Vec<(Address, Address, Address)>, // (market_addr, token_in, token_out)
) -> Result<()> {
    if market_list.is_empty() {
        tracing::warn!(
            "[KURU] No markets configured (factory={:?}). Populate KURU_MARKETS in config.",
            kuru_factory
        );
        std::future::pending::<()>().await;
        return Ok(());
    }

    let market_addrs: Vec<Address> = market_list.iter().map(|(a, _, _)| *a).collect();
    let market_lookup: Arc<DashMap<Address, (Address, Address)>> = Arc::new(
        market_list.into_iter().map(|(a, ti, to)| (a, (ti, to))).collect()
    );

    let filter = Filter::new()
        .address(market_addrs)
        .event(ORDER_FILLED_TOPIC);

    let mut log_stream = provider.subscribe_logs(&filter).await?;

    tracing::info!("Kuru CLOB indexer subscribed");

    while let Some(log) = futures::StreamExt::next(&mut log_stream).await {
        let market = log.address();
        let block   = log.block_number.unwrap_or(0);
        let tx_idx  = log.transaction_index.unwrap_or(0) as u64;

        let (token_in, token_out) = match market_lookup.get(&market) {
            Some(p) => *p,
            None => continue,
        };

        if let Ok((amount_in, amount_out)) = decode_order_filled(&log.data.data) {
            if amount_in == 0 { continue; }

            // Finding #H3: decimal-normalized price (token_out per token_in in human units).
            let fill_price = crate::sizing::normalize_fill_price(amount_in, amount_out, token_in, token_out);
            if fill_price <= 0.0 { continue; }

            // Real observed fill notional in token_in human units — no synthetic
            // multiplier. This is a conservative lower bound on available depth
            // (an actually-executed trade size). Production depth should read the
            // market's live on-chain inventory (quote balanceOf(market)); see
            // docs/INTEGRATION_CHECKLIST.md (Finding #H4).
            let liquidity_usd = crate::sizing::to_human(amount_in, token_in);

            depth_cache.insert((token_in, token_out), liquidity_usd);

            // All required args: venue, fee_tier_bps, market_id, zero_for_one.
            // fee_tier_bps = KURU_DEFAULT_FEE_BPS (10 bps).
            // market_id    = Some(market) — the CLOB market contract.
            update_edge(
                &graph,
                token_in, token_out, Venue::Kuru,
                fill_price, liquidity_usd, 0.0, 0.0, block, tx_idx,
                KURU_DEFAULT_FEE_BPS,
                Some(market),
            );
        }
    }

    Ok(())
}

fn decode_order_filled(data: &[u8]) -> Result<(u128, u128)> {
    if data.len() < 64 {
        return Err(eyre::eyre!("OrderFilled data too short: {} bytes", data.len()));
    }
    let amount_in  = U256::from_be_slice(&data[0..32]).to::<u128>();
    let amount_out = U256::from_be_slice(&data[32..64]).to::<u128>();
    Ok((amount_in, amount_out))
}
