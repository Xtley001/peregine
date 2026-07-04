// src/indexers/crystal.rs — Crystal CLOB price indexer
//
// crystal.rs — Crystal CLOB depth event indexer.
//   were missing. The venue was being passed as the 10th argument (where a u64
//   is expected) instead of the 4th. The call now matches the 12-arg signature.
//
// Crystal is a CLOB on Monad. Structure mirrors kuru.rs.
// Event signatures must be verified against the deployed Crystal contracts on Monad.

use crate::price_graph::{update_edge, PriceGraph};
use crate::types::Venue;
use alloy::{
    primitives::{Address, U256},
    providers::Provider,
    rpc::types::Filter,
};
use dashmap::DashMap;
use eyre::Result;
use std::sync::Arc;

/// Crystal OrderFilled event — verify exact signature on Monad explorer.
/// Pattern mirrors Kuru's OrderFilled structure (both are CLOBs).
/// keccak256("OrderFilled(address,bool,uint256,uint256,address,address)")
/// IMPORTANT: confirm topic hash before deployment.
const ORDER_FILLED_TOPIC: &str =
    "OrderFilled(address,bool,uint256,uint256,address,address)";

/// Default Crystal fee tier in basis points (0.10% = 10 bps).
const CRYSTAL_DEFAULT_FEE_BPS: u32 = 10;

pub type DepthCache = Arc<DashMap<Address, f64>>;

/// Subscribe to Crystal CLOB fill events and maintain the price graph.
///
/// market_list: (market_address, token_in, token_out)
pub async fn subscribe_crystal(
    provider:        Arc<impl Provider + 'static>,
    graph:           PriceGraph,
    crystal_factory: Address,
    depth_cache:     DepthCache,
    market_list:     Vec<(Address, Address, Address)>,
) -> Result<()> {
    tracing::info!(
        "Crystal CLOB indexer started — {} markets", market_list.len()
    );

    if market_list.is_empty() {
        tracing::warn!(
            "Crystal: no markets provided. Populate CRYSTAL_MARKETS from factory {:?}.",
            crystal_factory
        );
        std::future::pending::<()>().await;
        return Ok(());
    }

    let market_map: DashMap<Address, (Address, Address)> = market_list
        .iter()
        .map(|(m, ti, to)| (*m, (*ti, *to)))
        .collect();

    let market_addrs: Vec<Address> = market_list.iter().map(|(m, _, _)| *m).collect();

    let filter = Filter::new()
        .address(market_addrs)
        .event(ORDER_FILLED_TOPIC);

    let mut log_stream = provider.subscribe_logs(&filter).await?;
    tracing::info!("Crystal: subscribed to fill events on {} markets", market_list.len());

    while let Some(log) = futures::StreamExt::next(&mut log_stream).await {
        let market_addr = log.address();
        let block       = log.block_number.unwrap_or(0);
        let tx_idx      = log.transaction_index.unwrap_or(0) as u64;

        let (token_in, token_out) = match market_map.get(&market_addr) {
            Some(pair) => *pair,
            None       => continue,
        };

        let (amount_in, amount_out) = decode_order_filled(log.data().data.as_ref());
        if amount_in == 0 || amount_out == 0 { continue; }

        // Finding #H3: decimal-normalized price and human-unit reserves.
        let price = crate::sizing::normalize_fill_price(amount_in, amount_out, token_in, token_out);
        if price <= 0.0 { continue; }
        let in_human  = crate::sizing::to_human(amount_in,  token_in);
        let out_human = crate::sizing::to_human(amount_out, token_out);
        // Real observed fill notional — no synthetic multiplier (Finding #H4).
        // Production depth should read live market inventory; see docs/INTEGRATION_CHECKLIST.md.
        let depth_approx = in_human;

        // venue, fee_tier_bps, and market_id all required for correct edge encoding.
        update_edge(
            &graph,
            token_in, token_out,
            Venue::Crystal,                // ← 4th arg (was wrong position before)
            price,
            depth_approx,
            in_human,
            out_human,
            block,
            tx_idx,
            CRYSTAL_DEFAULT_FEE_BPS,       // ← was missing
            Some(market_addr),             // ← was missing; market contract for CLOB routing
        );

        depth_cache.insert(market_addr, depth_approx);

        tracing::debug!(
            "[CRYSTAL] {:?} | price={:.6} | depth=${:.0}",
            market_addr, price, depth_approx
        );
    }

    Ok(())
}

fn decode_order_filled(data: &[u8]) -> (u128, u128) {
    if data.len() < 64 { return (0, 0); }
    let amount_in  = U256::from_be_slice(&data[ 0..32]).to::<u128>();
    let amount_out = U256::from_be_slice(&data[32..64]).to::<u128>();
    (amount_in, amount_out)
}
