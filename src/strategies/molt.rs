// src/strategies/molt.rs — MOLT: LST Discount Arbitrage

use crate::{
    price_graph::PriceGraph,
    sizing::{compute_gas_cost_usd, optimal_flash_size_with_impact},
    types::{ArbOpportunity, FlashSource, LstState, Strategy, Venue},
    venue_router::{encode_molt_calldata, encode_swap, VenueRouterMap},
};
use alloy::primitives::{Address, U256};
use dashmap::DashMap;

const MIN_DISCOUNT: f64 = 0.002; // 0.2%

pub fn scan_molt(
    lst_states:      &DashMap<Address, LstState>,
    external_prices: &PriceGraph,
    block:           u64,
    min_profit_usd:  f64,
    mon_price_usd:   f64,
    router_map:      &VenueRouterMap,
    max_flash_usd:   f64,
    base_fee_gwei:   u64,
    mon_addr:        Address,
) -> Vec<ArbOpportunity> {
    let mut opportunities = Vec::new();

    for entry in lst_states.iter() {
        let lst = entry.value();
        if lst.last_block < block.saturating_sub(5) { continue; }
        if !lst.is_opportunity(MIN_DISCOUNT)         { continue; }

        // Convert MON-denominated pool depth to USD using live price
        let pool_depth_usd = lookup_lst_pool_depth(external_prices, lst.token, block) * mon_price_usd;
        if pool_depth_usd <= 0.0 {
            tracing::debug!("[MOLT] No live pool depth for {} — skipping", lst.name);
            continue;
        }

        let spread   = lst.discount_pct;
        // L-03: MOLT with LST redemption path ~520k gas. Was 350k (too low).
        let gas_usd  = compute_gas_cost_usd(520_000, base_fee_gwei, 0, mon_price_usd);

        let (flash_usd, net) = optimal_flash_size_with_impact(
            pool_depth_usd, pool_depth_usd,
            pool_depth_usd, pool_depth_usd,
            false, false, // CLOBs — no AMM price impact model
            0.001, 0.001,
            gas_usd,
            max_flash_usd,
        );

        if net <= min_profit_usd { continue; }

        // Buy router: Kuru first (deepest LST/MON CLOB), then Crystal
        let buy_venue = Venue::Kuru;
        let buy_router = match router_map.router_for(&buy_venue) {
            Some(r) => r,
            None    => {
                tracing::warn!("[MOLT] No router for buy venue {:?} — skipping {}", buy_venue, lst.name);
                continue;
            }
        };

        // Require different venues for buy and sell — same-venue is not an arb.
        // Mode B: if instant_redeem available, sell via staking contract (Crystal/UniV4).
        // Mode A: sell on Crystal if available, else UniV4 — not back on Kuru.
        let sell_venue = if lst.instant_redeem {
            // Mode B: instant redemption through LST contract; use Crystal for MON output
            if router_map.crystal != Address::ZERO { Venue::Crystal } else { Venue::UniswapV4 }
        } else {
            // Mode A: DEX-to-DEX; must be a different venue than Kuru
            if router_map.crystal != Address::ZERO { Venue::Crystal } else { Venue::UniswapV4 }
        };
        let sell_router = match router_map.router_for(&sell_venue) {
            Some(r) => r,
            None    => {
                tracing::warn!("[MOLT] No router for sell venue {:?} — skipping {}", sell_venue, lst.name);
                continue;
            }
        };

        // MON is 18 decimals — scale accordingly.
        let flash_amount_u256 = U256::from((flash_usd * 1e18) as u128);
        let min_out_u256      = U256::from(((flash_usd + net) * 0.995 * 1e18) as u128);

        // Finding #M6: a CLOB marketOrder needs the market **contract** address, not the
        // LST token. Look it up from the price-graph edge; skip if a CLOB venue has no
        // known market (routing with a token address would revert on-chain).
        use crate::price_graph::get_edge;
        let buy_edge  = get_edge(external_prices, mon_addr, lst.token, &buy_venue);
        let buy_market = match buy_edge.as_ref().and_then(|e| e.market_id) {
            Some(m) if m != Address::ZERO => m,
            _ => {
                tracing::debug!("[MOLT] no CLOB market_id for buy {:?} on {} — skipping", buy_venue, lst.name);
                continue;
            }
        };
        let sell_edge = get_edge(external_prices, lst.token, mon_addr, &sell_venue);
        let sell_market = match &sell_venue {
            Venue::UniswapV4 => Address::ZERO, // AMM: market_id unused by the encoder
            _ => match sell_edge.as_ref().and_then(|e| e.market_id) {
                Some(m) if m != Address::ZERO => m,
                _ => {
                    tracing::debug!("[MOLT] no CLOB market_id for sell {:?} on {} — skipping", sell_venue, lst.name);
                    continue;
                }
            },
        };
        let buy_fee_bps  = buy_edge.as_ref()
            .map(|e| if e.fee_tier_bps > 0 { e.fee_tier_bps } else { buy_venue.default_fee_bps() })
            .unwrap_or_else(|| buy_venue.default_fee_bps());
        let sell_fee_bps = sell_edge.as_ref()
            .map(|e| if e.fee_tier_bps > 0 { e.fee_tier_bps } else { sell_venue.default_fee_bps() })
            .unwrap_or_else(|| sell_venue.default_fee_bps());

        // Buy discounted LST with MON (flash borrowed)
        let buy_calldata = encode_swap(
            &buy_venue, mon_addr, lst.token,
            flash_amount_u256, U256::ZERO,
            buy_market, buy_fee_bps, true,
        ).unwrap_or_default();

        // Sell LST for MON (either redeem or DEX sell)
        let sell_calldata = encode_swap(
            &sell_venue, lst.token, mon_addr,
            U256::MAX, min_out_u256,
            sell_market, sell_fee_bps, false,
        ).unwrap_or_default();

        // Encode MOLT calldata.
        //   (flash_token, flash_amount, lst_token, buy_router, sell_router,
        //    instant_redeem, redeem_target, buy_calldata, sell_calldata)
        // Previously: buy_router was passed as flash_amount (Address as U256),
        //   lst.instant_redeem as buy_router (bool as Address), causing 3 type errors.
        let calldata = encode_molt_calldata(
            mon_addr,           // flash_token  = MON (18 dec)
            flash_amount_u256,  // flash_amount = U256
            lst.token,          // lst_token
            buy_router,         // buy_router
            sell_router,        // sell_router
            lst.instant_redeem, // instant_redeem
            mon_addr,           // redeem_target = MON address
            buy_calldata,
            sell_calldata,
        );

        let mode = if lst.instant_redeem { "B (instant-redeem)" } else { "A (dex-to-dex)" };
        tracing::info!(
            "[MOLT-{}] {} | discount={:.3}% | flash=${:.0} | net=${:.2}",
            mode, lst.name, lst.discount_pct * 100.0, flash_usd, net
        );
        crate::metrics::OPPS_DETECTED.inc();

        opportunities.push(ArbOpportunity {
            strategy:          Strategy::Molt,
            flash_size_usd:    flash_usd,
            estimated_net_usd: net,
            estimated_gas_usd: gas_usd,
            path:              vec![
                (mon_addr,  lst.token, buy_venue),
                (lst.token, mon_addr,  sell_venue),
            ],
            flash_source:         FlashSource::Morpho,
            detected_block:       block,
            calldata:             Some(calldata),
            mon_addr:             Some(mon_addr),
            // Flash loan fields required by simulation and submission.
            flash_token:          mon_addr,           // MON is the flash token
            flash_amount:         flash_amount_u256,  // raw 18-dec units
            flash_token_decimals: 18,                 // MON = 18 decimals
        });
    }

    opportunities
}

fn lookup_lst_pool_depth(graph: &PriceGraph, lst_token: Address, block: u64) -> f64 {
    for venue in &[Venue::Kuru, Venue::UniswapV4, Venue::Crystal, Venue::MondayTrade] {
        for entry in graph.iter() {
            let (ti, _to, v) = entry.key();
            if *ti == lst_token && v == venue && !entry.value().is_stale(block) {
                let depth = entry.value().liquidity_usd.max(entry.value().reserve_0);
                if depth > 0.0 { return depth; }
            }
        }
    }
    0.0
}
