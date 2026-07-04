// src/strategies/pulse.rs — PULSE: Oracle Backrun Arbitrage (Strategy 7)

use crate::{
    metrics,
    price_graph::PriceGraph,
    sizing::{compute_gas_cost_usd, optimal_flash_size_with_impact},
    types::{ArbOpportunity, FlashSource, Strategy, Venue},
    venue_router::{encode_swap, VenueRouterMap},
};
use alloy::{
    primitives::{Address, Bytes, B256, U256},
    sol_types::SolValue,
};

const MIN_ORACLE_JUMP_PCT: f64 = 0.005;
const MIN_SPREAD_TO_TRADE: f64 = 0.002;

// ─── Pyth Feed Registry ───────────────────────────────────────────────────────

pub struct PythFeedRegistry {
    pub eth_usd:  B256,
    pub mon_usd:  B256,
    pub btc_usd:  B256,
    pub usdc_usd: B256,
}

impl PythFeedRegistry {
    /// Pyth feed IDs. Load from_config() in production; mainnet() is kept for tests.
    pub fn mainnet() -> Self {
        // ETH/USD feed ID (Pyth mainnet)
        let eth_usd = B256::from([
            0xff, 0x61, 0x49, 0x1a, 0x93, 0x11, 0x12, 0xdd,
            0xf1, 0xbd, 0x81, 0x47, 0xcd, 0x1b, 0x64, 0x13,
            0x75, 0xf7, 0x9f, 0x58, 0x25, 0x12, 0x6d, 0x66,
            0x54, 0x80, 0x87, 0x46, 0x34, 0xfd, 0x0a, 0xce,
        ]);
        // BTC/USD feed ID (Pyth mainnet)
        let btc_usd = B256::from([
            0xe6, 0x2d, 0xf6, 0xc8, 0xb4, 0xa8, 0x5f, 0xe1,
            0xa6, 0x7d, 0xb4, 0x4d, 0xc1, 0x2d, 0xe5, 0xdb,
            0x33, 0x0f, 0x7a, 0xc6, 0x6b, 0x72, 0xdc, 0x65,
            0x8a, 0xfe, 0xdf, 0x0f, 0x4a, 0x41, 0x5b, 0x43,
        ]);
        // USDC/USD feed ID (Pyth mainnet)
        let usdc_usd = B256::from([
            0xea, 0xa0, 0x20, 0xc6, 0x1c, 0xc4, 0x79, 0x71,
            0x28, 0x13, 0x46, 0x1c, 0xe1, 0x53, 0x89, 0x4a,
            0x96, 0xa6, 0xc0, 0x0b, 0x21, 0xed, 0x0c, 0xfc,
            0x27, 0x98, 0xd1, 0xf9, 0xa9, 0xe9, 0xc9, 0x4a,
        ]);
        // MON/USD feed ID: placeholder — replace with real Pyth ID once deployed.
        // This B256 is intentionally non-zero (sentinel) so token_for_feed fires.
        // Override via from_config() using PYTH_FEED_MON_USD env var.
        let mon_usd = B256::from([
            0x36, 0x9a, 0xa4, 0x40, 0xd1, 0x2e, 0x6c, 0x68,
            0x7f, 0xd7, 0xf5, 0x20, 0x58, 0x08, 0x0a, 0x4b,
            0xe9, 0xd0, 0xac, 0x84, 0x8b, 0x05, 0x49, 0x3d,
            0xcd, 0x4e, 0xe4, 0xa0, 0xf9, 0x50, 0x22, 0x5e,
        ]);
        PythFeedRegistry { eth_usd, mon_usd, btc_usd, usdc_usd }
    }

    /// Load from config — wires PYTH_FEED_MON_USD so MON backruns actually fire.
    pub fn from_config(cfg: &crate::config::Config) -> Self {
        let mut reg = Self::mainnet();
        // Load MON/USD feed ID from config (required for MON backruns).
        if let Some(ref hex) = cfg.pyth_feed_mon_usd {
            if let Ok(feed_id) = hex.parse::<B256>() {
                reg.mon_usd = feed_id;
                tracing::info!("[PULSE] MON/USD Pyth feed wired: {}", hex);
            }
        }
        if let Some(ref hex) = cfg.pyth_feed_btc_usd {
            if let Ok(feed_id) = hex.parse::<B256>() {
                reg.btc_usd = feed_id;
            }
        }
        reg
    }

    /// Map a Pyth feed ID to its corresponding on-chain token address.
    /// — BTC feed now maps to tokens.wbtc (not tokens.weth).
    /// — USDC feed now maps to tokens.usdc (de-peg opportunities).
    /// — MON feed now fires (mon_usd is non-zero via from_config()).
    pub fn token_for_feed(&self, feed_id: &B256, tokens: &TokenAddresses) -> Option<Address> {
        if feed_id == &self.eth_usd  { return Some(tokens.weth);  }
        if feed_id == &self.mon_usd && self.mon_usd != B256::ZERO {
            return Some(tokens.mon);
        }

        if feed_id == &self.btc_usd && tokens.wbtc != Address::ZERO {
            return Some(tokens.wbtc);
        }
        // USDC de-peg: USDC/USD feed → check pools priced in USDC
        if feed_id == &self.usdc_usd { return Some(tokens.usdc);  }
        None
    }
}

pub struct TokenAddresses {
    pub usdc: Address,
    pub weth: Address,
    pub mon:  Address,
    pub wbtc: Address,
}

// ─── PULSE Main Scan ──────────────────────────────────────────────────────────

pub fn scan_pulse(
    decoded_updates: &[(B256, f64)],
    graph:           &PriceGraph,
    feed_registry:   &PythFeedRegistry,
    tokens:          &TokenAddresses,
    router_map:      &VenueRouterMap,
    max_flash_usd:   f64,
    block:           u64,
    base_fee_gwei:   u64,
    mon_price_usd:   f64,
    min_profit_usd:  f64,
) -> Vec<ArbOpportunity> {
    let mut opportunities = Vec::new();

    for (feed_id, new_price) in decoded_updates {
        if *new_price <= 0.0 { continue; }
        let asset = match feed_registry.token_for_feed(feed_id, tokens) {
            Some(a) => a,
            None    => continue,
        };
        let quote = tokens.usdc;

        let (lagging_venue, lagging_price) = match find_lagging_dex(graph, asset, quote, block) {
            Some(v) => v,
            None    => continue,
        };
        if lagging_price <= 0.0 { continue; }

        let jump_pct = (new_price - lagging_price) / lagging_price;
        if jump_pct.abs() < MIN_ORACLE_JUMP_PCT { continue; }

        let (fast_venue, fast_price) = find_fastest_venue(graph, asset, quote, block);

        // Get fee_tier_bps from the actual price graph edges.
        let lagging_fee_bps = get_edge_fee_bps(graph, asset, quote, &lagging_venue);
        let fast_fee_bps    = get_edge_fee_bps(graph, asset, quote, &fast_venue);

        let gas_usd = compute_gas_cost_usd(420_000, base_fee_gwei, 0, mon_price_usd);

        if jump_pct > 0.0 {
            // Upward oracle move: buy cheap on lagging AMM, sell on fast CLOB
            process_pulse_direction(
                asset, quote,
                &lagging_venue, lagging_price, lagging_fee_bps,
                &fast_venue, fast_price.max(*new_price * 0.99), fast_fee_bps,
                true,
                graph, router_map, max_flash_usd, gas_usd, min_profit_usd,
                block, feed_id, jump_pct, *new_price,
                &mut opportunities,
            );
        } else {
            // Downward oracle move: buy on fast CLOB (already repriced low), sell on lagging AMM
            process_pulse_direction(
                asset, quote,
                &fast_venue, fast_price, fast_fee_bps,
                &lagging_venue, lagging_price, lagging_fee_bps,
                false,
                graph, router_map, max_flash_usd, gas_usd, min_profit_usd,
                block, feed_id, jump_pct, *new_price,
                &mut opportunities,
            );
        }
    }
    opportunities
}

#[allow(clippy::too_many_arguments)]
fn process_pulse_direction(
    asset:        Address,
    quote:        Address,
    buy_venue:    &Venue,
    buy_price:    f64,
    buy_edge_fee_bps: u32,
    sell_venue:   &Venue,
    sell_price:   f64,
    sell_edge_fee_bps: u32,
    upward:       bool,
    graph:        &PriceGraph,
    router_map:   &VenueRouterMap,
    max_flash_usd: f64,
    gas_usd:      f64,
    min_profit_usd: f64,
    block:        u64,
    feed_id:      &B256,
    jump_pct:     f64,
    new_price:    f64,
    opportunities: &mut Vec<ArbOpportunity>,
) {
    let spread = (sell_price - buy_price) / buy_price;
    if spread < MIN_SPREAD_TO_TRADE { return; }

    let buy_router = match router_map.router_for(buy_venue) {
        Some(r) => r,
        None    => {
            tracing::warn!("[PULSE] No router for buy venue {:?}", buy_venue);
            return;
        }
    };
    let sell_router = match router_map.router_for(sell_venue) {
        Some(r) => r,
        None    => {
            tracing::warn!("[PULSE] No router for sell venue {:?}", sell_venue);
            return;
        }
    };

    let pool_depth = get_pool_depth(graph, asset, quote, buy_venue, block);
    if pool_depth < 10_000.0 { return; }

    let buy_is_amm  = matches!(buy_venue,  Venue::UniswapV4);
    let sell_is_amm = matches!(sell_venue, Venue::UniswapV4);

    let (flash_size, net) = optimal_flash_size_with_impact(
        pool_depth, pool_depth, pool_depth, pool_depth,
        buy_is_amm, sell_is_amm,
        buy_venue.default_fee(), sell_venue.default_fee(),
        gas_usd, max_flash_usd,
    );
    if net < min_profit_usd { return; }

    // USDC quote: 6-decimal scaling is correct here.
    // The bug was in MOLT (MON = 18 dec) not PULSE (USDC = 6 dec).
    let flash_amount_u256 = U256::from((flash_size * 1_000_000.0) as u128);
    let min_out_u256      = U256::from((sell_price * flash_size * 0.995 * 1_000_000.0 / buy_price) as u128);

    // Fee from edge (not a hardcoded constant).
    // Encoding 30bps on a 5bps pool generates wrong pool key in UniV4 → routes to non-existent pool.
    let buy_cd = encode_swap(
        buy_venue, quote, asset, flash_amount_u256, U256::ZERO, quote, buy_edge_fee_bps, true,
    ).unwrap_or_default();
    let sell_cd = encode_swap(
        sell_venue, asset, quote, U256::MAX, min_out_u256, asset, sell_edge_fee_bps, false,
    ).unwrap_or_default();

    // PULSE path: begins with (flashToken, flashAmount) header.
    // _executePULSE's abi.decode skips those two header words correctly.
    // Previous encoding started with (asset, quote) where Solidity expected
    // (flashToken, flashAmount), shifting every field and causing wrong-token swaps.
    // flashToken = quote (USDC — what we flash to buy the asset)
    // flashAmount = flash_amount_u256
    let flash_token       = quote;
    let flash_token_decimals = crate::sizing::token_decimals_for(flash_token);
    let inner: Vec<u8> = (
        flash_token, flash_amount_u256,   // ← header: (flashToken, flashAmount)
        asset, quote,
        buy_router, sell_router,
        min_out_u256,
        alloy::primitives::Bytes::from(buy_cd.to_vec()),
        alloy::primitives::Bytes::from(sell_cd.to_vec()),
    ).abi_encode();
    let outer: Vec<u8> = (7u8, alloy::primitives::Bytes::from(inner)).abi_encode();
    let calldata = Bytes::from(outer);

    let direction = if upward { "UP" } else { "DOWN" };
    tracing::info!(
        "[PULSE-{}] Feed {:?} | jump={:+.3}% | spread={:.3}% | flash=${:.0} | net=${:.2}",
        direction, &feed_id.to_string()[..10], jump_pct * 100.0, spread * 100.0, flash_size, net
    );
    metrics::OPPS_DETECTED.inc();
    let _ = new_price;

    // Set flash loan fields on the opportunity.
    // flash_token = quote (USDC — the flash currency), decimals = 6.
    opportunities.push(ArbOpportunity {
        strategy:          Strategy::Pulse,
        flash_size_usd:    flash_size,
        estimated_net_usd: net,
        estimated_gas_usd: gas_usd,
        path: vec![
            (quote, asset, buy_venue.clone()),
            (asset, quote, sell_venue.clone()),
        ],
        flash_source:         FlashSource::Morpho,
        detected_block:       block,
        calldata:             Some(calldata),
        mon_addr:             None,
        flash_token:          flash_token,
        flash_amount:         flash_amount_u256,
        flash_token_decimals: flash_token_decimals,
    });
}

/// Get fee_tier_bps for a specific venue edge from the price graph.
/// Falls back to the venue's default if edge not found.
fn get_edge_fee_bps(graph: &PriceGraph, token_in: Address, token_out: Address, venue: &Venue) -> u32 {
    use crate::price_graph::get_edge;
    if let Some(edge) = get_edge(graph, token_in, token_out, venue) {
        if edge.fee_tier_bps > 0 { return edge.fee_tier_bps; }
    }
    venue.default_fee_bps()
}

fn find_lagging_dex(graph: &PriceGraph, asset: Address, quote: Address, block: u64) -> Option<(Venue, f64)> {
    // Slowest-first: UniV4 → Crystal → Kuru (Curve removed)
    for venue in &[Venue::UniswapV4, Venue::Crystal, Venue::Kuru] {
        if let Some(edge) = graph.get(&(quote, asset, venue.clone())) {
            if !edge.is_stale(block) && edge.price > 0.0 {
                return Some((venue.clone(), edge.price));
            }
        }
    }
    None
}

fn find_fastest_venue(graph: &PriceGraph, asset: Address, quote: Address, block: u64) -> (Venue, f64) {
    for venue in &[Venue::Kuru, Venue::Crystal, Venue::MondayTrade, Venue::UniswapV4] {
        if let Some(edge) = graph.get(&(asset, quote, venue.clone())) {
            if !edge.is_stale(block) && edge.price > 0.0 {
                return (venue.clone(), edge.price);
            }
        }
    }
    (Venue::UniswapV4, 0.0)
}

fn get_pool_depth(graph: &PriceGraph, asset: Address, quote: Address, venue: &Venue, block: u64) -> f64 {
    graph.get(&(quote, asset, venue.clone()))
        .filter(|e| !e.is_stale(block))
        .map(|e| e.liquidity_usd.max(e.reserve_0))
        .unwrap_or(0.0)
}
