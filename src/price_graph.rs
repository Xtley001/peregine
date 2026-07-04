// src/price_graph.rs — Lock-free concurrent price graph over all monitored venues

use crate::types::{PriceEdge, Venue};
use alloy::primitives::Address;
use dashmap::DashMap;
use std::sync::Arc;

/// Key: (token_in, token_out, venue)
pub type EdgeKey = (Address, Address, Venue);

/// Thread-safe, lock-free price graph shared across all indexers and strategy scanners.
pub type PriceGraph = Arc<DashMap<EdgeKey, PriceEdge>>;

pub fn new_price_graph() -> PriceGraph {
    Arc::new(DashMap::with_capacity(512))
}

/// Insert or overwrite an edge (and its reverse) after a DEX event.
/// Always updates both directions so scanners can find arbs in either direction.
///
/// Update or insert a price edge. fee_tier_bps and market_id are required
/// - fee_tier_bps: actual pool fee from creation event (0 = fall back to venue default).
/// - market_id: CLOB market contract address. Required by scan_dive() to build correct
///   marketOrder calldata. Pass None for AMM venues.
pub fn update_edge(
    graph:         &PriceGraph,
    token_in:      Address,
    token_out:     Address,
    venue:         Venue,
    price:         f64,
    liquidity_usd: f64,
    reserve_0:     f64,
    reserve_1:     f64,
    block:         u64,
    tx_idx:        u64,
    fee_tier_bps:  u32,
    market_id:     Option<Address>,
) {
    // Forward edge
    graph.insert(
        (token_in, token_out, venue.clone()),
        PriceEdge {
            price,
            liquidity_usd,
            reserve_0,
            reserve_1,
            last_block:  block,
            last_tx_idx: tx_idx,
            venue:        venue.clone(),
            fee_tier_bps,
            market_id,
        },
    );

    // Reverse edge — always insert so bidirectional scanning works
    if price > 0.0 {
        graph.insert(
            (token_out, token_in, venue.clone()),
            PriceEdge {
                price:         1.0 / price,
                liquidity_usd,
                reserve_0:     reserve_1,
                reserve_1:     reserve_0,
                last_block:    block,
                last_tx_idx:   tx_idx,
                venue,
                fee_tier_bps,
                // Reverse edge keeps same market_id — it represents the same market
                market_id,
            },
        );
    }
}

/// Get a specific price edge by (token_in, token_out, venue).
/// Used by strategy scanners to retrieve fee_tier_bps for accurate calldata encoding.
pub fn get_edge(graph: &PriceGraph, token_in: Address, token_out: Address, venue: &Venue) -> Option<crate::types::PriceEdge> {
    graph.get(&(token_in, token_out, venue.clone())).map(|e| e.value().clone())
}

pub fn prune_stale_edges(graph: &PriceGraph, current_block: u64, max_age_blocks: u64) {
    graph.retain(|_, edge| {
        current_block.saturating_sub(edge.last_block) <= max_age_blocks
    });
}
