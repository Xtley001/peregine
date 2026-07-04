// src/indexers/monday_trade.rs — MondayTrade CLOB price indexer
//
// monday_trade.rs — MondayTrade CLOB depth event indexer.
//   venue was passed as the 10th argument instead of the 4th.
//   fee_tier_bps and market_id were absent. All three are now fixed.
//
// MondayTrade is a CLOB on Monad. Structure mirrors kuru.rs and crystal.rs.
// Event signatures must be verified against deployed MondayTrade contracts.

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

/// MondayTrade fill event — verify exact signature on Monad explorer.
/// keccak256("TradeExecuted(address,address,uint256,uint256,uint256)")
/// IMPORTANT: confirm topic hash before deployment.
const TRADE_EXECUTED_TOPIC: &str =
    "TradeExecuted(address,address,uint256,uint256,uint256)";

/// Default MondayTrade fee tier in basis points (0.20% = 20 bps).
const MONDAY_DEFAULT_FEE_BPS: u32 = 20;

pub type DepthCache = Arc<DashMap<Address, f64>>;

/// Subscribe to MondayTrade CLOB fill events and maintain the price graph.
///
/// market_list: (market_address, token_in, token_out)
pub async fn subscribe_monday_trade(
    provider:         Arc<impl Provider + 'static>,
    graph:            PriceGraph,
    monday_factory:   Address,
    depth_cache:      DepthCache,
    market_list:      Vec<(Address, Address, Address)>,
) -> Result<()> {
    tracing::info!(
        "MondayTrade CLOB indexer started — {} markets", market_list.len()
    );

    if market_list.is_empty() {
        tracing::warn!(
            "MondayTrade: no markets provided. Populate MONDAY_MARKETS from factory {:?}.",
            monday_factory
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
        .event(TRADE_EXECUTED_TOPIC);

    let mut log_stream = provider.subscribe_logs(&filter).await?;
    tracing::info!("MondayTrade: subscribed to fill events on {} markets", market_list.len());

    while let Some(log) = futures::StreamExt::next(&mut log_stream).await {
        let market_addr = log.address();
        let block       = log.block_number.unwrap_or(0);
        let tx_idx      = log.transaction_index.unwrap_or(0) as u64;

        let (token_in, token_out) = match market_map.get(&market_addr) {
            Some(pair) => *pair,
            None       => continue,
        };

        let (amount_in, amount_out) = decode_trade_executed(log.data().data.as_ref());
        if amount_in == 0 || amount_out == 0 { continue; }

        // Finding #H3: decimal-normalized price and human-unit reserves.
        let price = crate::sizing::normalize_fill_price(amount_in, amount_out, token_in, token_out);
        if price <= 0.0 { continue; }
        let in_human  = crate::sizing::to_human(amount_in,  token_in);
        let out_human = crate::sizing::to_human(amount_out, token_out);
        // Real observed fill notional — no synthetic multiplier (Finding #H4).
        // Production depth should read live market inventory; see docs/INTEGRATION_CHECKLIST.md.
        let depth_approx = in_human;

        // venue, fee_tier_bps, and market_id required for correct edge encoding.
        update_edge(
            &graph,
            token_in, token_out,
            Venue::MondayTrade,            // ← 4th arg (was wrong position before)
            price,
            depth_approx,
            in_human,
            out_human,
            block,
            tx_idx,
            MONDAY_DEFAULT_FEE_BPS,        // ← was missing
            Some(market_addr),             // ← was missing; market contract for CLOB routing
        );

        depth_cache.insert(market_addr, depth_approx);

        tracing::debug!(
            "[MONDAY] {:?} | price={:.6} | depth=${:.0}",
            market_addr, price, depth_approx
        );
    }

    Ok(())
}

fn decode_trade_executed(data: &[u8]) -> (u128, u128) {
    if data.len() < 64 { return (0, 0); }
    let amount_in  = U256::from_be_slice(&data[ 0..32]).to::<u128>();
    let amount_out = U256::from_be_slice(&data[32..64]).to::<u128>();
    (amount_in, amount_out)
}
