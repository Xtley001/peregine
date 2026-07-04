// src/strategies/dive.rs — DIVE: Two-DEX Flash Arbitrage
//
// src/strategies/dive.rs — DIVE: cross-venue arbitrage (AMM ↔ CLOB)

use crate::{
    price_graph::PriceGraph,
    sizing::{compute_gas_cost_usd, optimal_flash_size_with_impact, token_decimals_for},
    types::{ArbOpportunity, FlashSource, Strategy, Venue},
    venue_router::{encode_dive_calldata, encode_swap, VenueRouterMap},
};
use alloy::primitives::{Address, U256};

const VENUE_PAIRS: &[(Venue, Venue)] = &[
    (Venue::UniswapV4,   Venue::Kuru),
    (Venue::UniswapV4,   Venue::Crystal),
    (Venue::UniswapV4,   Venue::MondayTrade),
    (Venue::Kuru,        Venue::Crystal),
    (Venue::Kuru,        Venue::MondayTrade),
    (Venue::Crystal,     Venue::MondayTrade),
];

const SPREAD_NOISE_FLOOR: f64 = 0.0008; // 0.08%

/// Min profit including a slippage buffer for the 2–4 block scan-to-execution delay.
/// Opportunity must clear min_profit + this buffer to fire.
const SLIPPAGE_BUFFER_PCT: f64 = 0.003; // 0.3%

pub struct AssetPair {
    pub token_in:  Address,
    pub token_out: Address,
    pub name:      &'static str,
}

pub fn build_monitored_pairs(
    usdc: Address, usdt: Address, weth: Address, mon: Address,
) -> Vec<AssetPair> {
    vec![
        AssetPair { token_in: usdc, token_out: weth, name: "USDC/ETH"  },
        AssetPair { token_in: usdc, token_out: mon,  name: "USDC/MON"  },
        AssetPair { token_in: mon,  token_out: weth, name: "MON/ETH"   },
        AssetPair { token_in: usdc, token_out: usdt, name: "USDC/USDT" },
    ]
}

/// Build monitored pairs dynamically from all edges in the price graph.
/// Called each block to pick up newly listed tokens automatically.
pub fn discover_pairs_from_graph(
    graph:             &PriceGraph,
    block:             u64,
    min_liquidity_usd: f64,
) -> Vec<AssetPair> {
    let mut seen  = std::collections::HashSet::<(Address, Address)>::new();
    let mut pairs = Vec::new();

    for entry in graph.iter() {
        let (token_in, token_out, _venue) = entry.key();
        let edge = entry.value();
        if edge.is_stale(block)                   { continue; }
        if edge.liquidity_usd < min_liquidity_usd { continue; }
        let key = if token_in < token_out {
            (*token_in, *token_out)
        } else {
            (*token_out, *token_in)
        };
        if seen.insert(key) {
            pairs.push(AssetPair {
                token_in:  *token_in,
                token_out: *token_out,
                name:      "dynamic",
            });
        }
    }
    pairs
}

pub fn scan_dive(
    graph:           &PriceGraph,
    block:           u64,
    min_profit_usd:  f64,
    monitored_pairs: &[AssetPair],
    router_map:      &VenueRouterMap,
    max_flash_usd:   f64,
    base_fee_gwei:   u64,
    priority_fee_gwei: u64,
    mon_price_usd:   f64,
) -> Vec<ArbOpportunity> {
    let mut opportunities = Vec::new();

    // Net profit threshold includes slippage buffer for the 2–4 block scan-to-execution delay.
    let effective_min_profit = min_profit_usd * (1.0 + SLIPPAGE_BUFFER_PCT);

    for pair in monitored_pairs {
        for (venue_a, venue_b) in VENUE_PAIRS {
            let edge_a = graph.get(&(pair.token_in, pair.token_out, venue_a.clone()));
            let edge_b = graph.get(&(pair.token_in, pair.token_out, venue_b.clone()));
            let (edge_a, edge_b) = match (edge_a, edge_b) {
                (Some(a), Some(b)) => (a, b),
                _ => continue,
            };

            if edge_a.is_stale(block) || edge_b.is_stale(block) { continue; }

            let (buy_edge, sell_edge, buy_venue, sell_venue) =
                if edge_b.price > edge_a.price {
                    (&*edge_a, &*edge_b, venue_a, venue_b)
                } else {
                    (&*edge_b, &*edge_a, venue_b, venue_a)
                };

            let spread = (sell_edge.price - buy_edge.price) / buy_edge.price;
            if spread < SPREAD_NOISE_FLOOR { continue; }

            let buy_router  = match router_map.router_for(buy_venue) {
                Some(r) => r,
                None => { tracing::warn!("[DIVE] No router for {:?}", buy_venue); continue; }
            };
            let sell_router = match router_map.router_for(sell_venue) {
                Some(r) => r,
                None => { tracing::warn!("[DIVE] No router for {:?}", sell_venue); continue; }
            };

            let buy_is_amm  = matches!(buy_venue,  Venue::UniswapV4);
            let sell_is_amm = matches!(sell_venue, Venue::UniswapV4);
            let buy_fee  = buy_edge.fee();
            let sell_fee = sell_edge.fee();

            // Include priority fee in the gas cost filter (matches submission-time check).
            let gas_usd = compute_gas_cost_usd(450_000, base_fee_gwei, priority_fee_gwei, mon_price_usd);

            let (flash_usd, net) = optimal_flash_size_with_impact(
                buy_edge.reserve_0.max(buy_edge.liquidity_usd),
                buy_edge.reserve_1.max(buy_edge.liquidity_usd),
                sell_edge.reserve_0.max(sell_edge.liquidity_usd),
                sell_edge.reserve_1.max(sell_edge.liquidity_usd),
                buy_is_amm, sell_is_amm,
                buy_fee, sell_fee,
                gas_usd,
                max_flash_usd,
            );

            if net <= effective_min_profit { continue; }

            // Token decimals for flash_amount encoding
            let flash_decimals = token_decimals_for(pair.token_in);
            let scale = 10f64.powi(flash_decimals as i32);
            let flash_amount_u256 = U256::from((flash_usd * scale) as u128);
            let min_out_u256      = U256::from(((flash_usd + net) * 0.995 * scale) as u128);

            // Use edge.market_id for CLOB venues (not token address).
            // market_id is the CLOB market contract address stored by the indexer.
            // For AMM venues market_id is None; we pass Address::ZERO (unused by UniV4 encoder).
            let buy_market  = buy_edge.market_id.unwrap_or(Address::ZERO);
            let sell_market = sell_edge.market_id.unwrap_or(Address::ZERO);

            // Use fee_tier_bps from the edge directly.
            // low-fee stable pools as expensive 0.30% pools.
            let buy_calldata = encode_swap(
                buy_venue, pair.token_in, pair.token_out,
                flash_amount_u256, U256::ZERO,
                buy_market,
                buy_edge.fee_tier_bps,
                true,  // buy leg: zero_for_one = true
            ).unwrap_or_default();

            let sell_calldata = encode_swap(
                sell_venue, pair.token_out, pair.token_in,
                U256::MAX, min_out_u256,
                sell_market,
                sell_edge.fee_tier_bps,
                false, // sell leg: zero_for_one = false (was ignoring this before the fix)
            ).unwrap_or_default();

            let calldata = encode_dive_calldata(
                pair.token_in,  // flash_token
                flash_amount_u256,
                buy_router,
                sell_router,
                pair.token_out,
                min_out_u256,
                alloy::primitives::Bytes::from(buy_calldata.to_vec()),
                alloy::primitives::Bytes::from(sell_calldata.to_vec()),
            );

            tracing::info!(
                "[DIVE] {} | {} → {} | spread={:.3}% | flash=${:.0} | net=${:.2}",
                pair.name, buy_venue, sell_venue, spread * 100.0, flash_usd, net
            );
            crate::metrics::OPPS_DETECTED.inc();

            opportunities.push(ArbOpportunity {
                strategy:               Strategy::Dive,
                flash_size_usd:         flash_usd,
                estimated_net_usd:      net,
                estimated_gas_usd:      gas_usd,
                path: vec![
                    (pair.token_in,  pair.token_out, buy_venue.clone()),
                    (pair.token_out, pair.token_in,  sell_venue.clone()),
                ],
                flash_source:           FlashSource::Morpho,
                detected_block:         block,
                calldata:               Some(calldata),
                mon_addr:               None,
                flash_token:            pair.token_in,
                flash_amount:           flash_amount_u256,
                flash_token_decimals:   flash_decimals,
            });
        }
    }

    opportunities.sort_by(|a, b| b.estimated_net_usd.partial_cmp(&a.estimated_net_usd).unwrap());
    opportunities
}
