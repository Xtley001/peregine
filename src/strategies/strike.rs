// src/strategies/strike.rs — STRIKE: Flash Liquidation
//
// src/strategies/strike.rs — STRIKE: Neverland (Aave-V3 fork) flash liquidation

use crate::{
    metrics,
    price_graph::{get_edge, PriceGraph},
    sizing::compute_liquidation_flash,
    types::{ArbOpportunity, BorrowPosition, FlashSource, Strategy, Venue},
    venue_router::{encode_strike_calldata, encode_swap, VenueRouterMap},
};
use alloy::primitives::{Address, U256};
use dashmap::DashMap;

const FIRE_THRESHOLD:     f64 = 1.0;
/// Pre-sign positions with health factor in [1.0, PRESIGN_THRESHOLD).
/// At Monad's 0.5s block time a position at HF=1.20 can cross HF=1.0 in 2-3
/// blocks during a sharp move — competitors already have their tx signed.
/// Fix: renamed from _PRESIGN_THRESHOLD (dead code) and set to 1.30.
const PRESIGN_THRESHOLD:  f64 = 1.30;

pub fn scan_strike(
    positions:         &DashMap<Address, BorrowPosition>,
    block:             u64,
    min_profit_usd:    f64,
    base_fee_gwei:     u64,
    priority_fee_gwei: u64,
    mon_price_usd:     f64,
) -> Vec<ArbOpportunity> {
    let mut opportunities = Vec::new();

    for entry in positions.iter() {
        let pos = entry.value();
        if pos.health_factor >= FIRE_THRESHOLD { continue; }
        if pos.debt_amount.is_zero()           { continue; }
        if pos.collateral_asset == Address::ZERO { continue; }

        let calldata_bytes = match &pos.pre_signed_tx {
            Some(b) => {
                // Reject pre-signed txs older than 5 blocks (~2.5s on Monad).
                // A position's collateral/debt can change between the pre-sign block and now,
                // making the calldata stale. The lending indexer will rebuild on the next event.
                const MAX_PRESIGN_AGE_BLOCKS: u64 = 5;
                if block.saturating_sub(pos.pre_sign_block) > MAX_PRESIGN_AGE_BLOCKS {
                    tracing::debug!(
                        "[STRIKE] {:?} pre-signed tx is stale (built at block {}, now {}) — skipping",
                        pos.borrower, pos.pre_sign_block, block
                    );
                    continue;
                }
                b.clone()
            }
            None    => {
                tracing::debug!(
                    "[STRIKE] {:?} is liquidatable but no pre-signed tx — skipping",
                    pos.borrower
                );
                continue;
            }
        };

        let flash_usd         = compute_liquidation_flash(pos.debt_usd);
        // H-02 fix: real gas — STRIKE executes liquidationCall + router swap.
        // 600k gas conservative; update toward p90 after 20 confirmed receipts.
        let estimated_gas_usd = crate::sizing::compute_gas_cost_usd(
            600_000, base_fee_gwei, priority_fee_gwei, mon_price_usd,
        );
        let gross             = pos.liquidation_profit_usd();
        let net               = gross - estimated_gas_usd;

        if net < min_profit_usd { continue; }

        tracing::info!(
            "[STRIKE] {:?} | HF={:.4} | debt=${:.0} | flash=${:.0} | net=${:.2} [PRE-SIGNED]",
            pos.borrower, pos.health_factor, pos.debt_usd, flash_usd, net
        );
        metrics::OPPS_DETECTED.inc();

        let flash_token    = pos.debt_asset;
        let flash_decimals = crate::sizing::token_decimals_for(flash_token);

        opportunities.push(ArbOpportunity {
            strategy:             Strategy::Strike,
            flash_size_usd:       flash_usd,
            estimated_net_usd:    net,
            estimated_gas_usd,
            path: vec![(pos.collateral_asset, pos.debt_asset, crate::types::Venue::Kuru)],
            flash_source:         FlashSource::Morpho,
            detected_block:       block,
            calldata:             Some(calldata_bytes),
            mon_addr:             None,
            flash_token,
            flash_amount:         pos.debt_amount,
            flash_token_decimals: flash_decimals,
        });
    }

    opportunities.sort_by(|a, b| b.estimated_net_usd.partial_cmp(&a.estimated_net_usd).unwrap());
    opportunities
}

/// Build a pre-signed STRIKE calldata path for a given liquidatable position.
///
/// Looks up the CLOB market address from the PriceGraph edge for the sell leg.
/// If no edge exists for (collateral, debt, sell_venue), returns None so STRIKE
/// is not submitted with Address::ZERO routing.
/// Min_amount_out uses 2% slippage tolerance on the collateral sell.
pub fn build_strike_path(
    pos:         &BorrowPosition,
    router_map:  &VenueRouterMap,
    price_graph: &PriceGraph,
) -> Option<alloy::primitives::Bytes> {
    let (sell_venue, sell_router) = [
        (&Venue::Kuru,      router_map.kuru),
        (&Venue::Crystal,   router_map.crystal),
        (&Venue::UniswapV4, router_map.uniswap_v4),
    ]
    .iter()
    .find_map(|(v, r)| if *r != Address::ZERO { Some(((*v).clone(), *r)) } else { None })?;

    // Fix: look up CLOB market_id from PriceGraph edge.
    // If sell_venue is a CLOB and the graph has no edge, market_id stays None and
    // we fall back to Address::ZERO — in that case the CLOB router will revert,
    // so we skip building the path (return None) unless we have a real market_id.
    let edge = get_edge(price_graph, pos.collateral_asset, pos.debt_asset, &sell_venue);

    let clob_market_id = match &sell_venue {
        Venue::Kuru | Venue::Crystal | Venue::MondayTrade => {
            match edge.as_ref().and_then(|e| e.market_id) {
                Some(mid) if mid != Address::ZERO => mid,
                _ => {
                    // No valid CLOB market_id — skip this path to avoid Address::ZERO routing
                    tracing::debug!(
                        "[STRIKE] No CLOB market_id for ({:?},{:?},{}) — skipping build",
                        pos.collateral_asset, pos.debt_asset, sell_venue
                    );
                    // For non-CLOB fallback: try UniswapV4 recursively
                    if router_map.uniswap_v4 != Address::ZERO {
                        return build_strike_path_univ4(pos, router_map.uniswap_v4, price_graph);
                    }
                    return None;
                }
            }
        }
        // AMM venues (UniswapV4) don't use market_id
        _ => Address::ZERO,
    };

    let sell_fee_bps = edge
        .as_ref()
        .map(|e| if e.fee_tier_bps > 0 { e.fee_tier_bps } else { sell_venue.default_fee_bps() })
        .unwrap_or_else(|| sell_venue.default_fee_bps());

    // 2% slippage tolerance on the collateral sell leg.
    // Expected sell proceeds = collateral_usd / debt_price_per_token.
    // debt_price_per_token derived from (debt_usd, debt_amount) stored on position.
    let flash_dec = crate::sizing::token_decimals_for(pos.debt_asset) as i32;
    let min_amount_out = compute_sell_min_out(pos, flash_dec);

    let sell_calldata = encode_swap(
        &sell_venue,
        pos.collateral_asset,
        pos.debt_asset,
        U256::MAX,       // full collateral balance
        min_amount_out,  // Fix: 2% slippage floor (was U256::ZERO)
        clob_market_id,
        sell_fee_bps,
        false,
    ).unwrap_or_default();

    Some(encode_strike_calldata(
        pos.debt_asset,
        pos.debt_amount,
        pos.borrower,
        pos.collateral_asset,
        sell_router,
        sell_calldata,
    ))
}

/// Fallback path builder for UniswapV4 when no CLOB market_id is available.
fn build_strike_path_univ4(
    pos:          &BorrowPosition,
    univ4_router: Address,
    _price_graph: &PriceGraph,
) -> Option<alloy::primitives::Bytes> {
    let flash_dec = crate::sizing::token_decimals_for(pos.debt_asset) as i32;
    let min_amount_out = compute_sell_min_out(pos, flash_dec);

    let sell_calldata = encode_swap(
        &Venue::UniswapV4,
        pos.collateral_asset,
        pos.debt_asset,
        U256::MAX,
        min_amount_out,
        Address::ZERO,  // not used by UniV4 encoder
        Venue::UniswapV4.default_fee_bps(),
        false,
    ).unwrap_or_default();

    Some(encode_strike_calldata(
        pos.debt_asset,
        pos.debt_amount,
        pos.borrower,
        pos.collateral_asset,
        univ4_router,
        sell_calldata,
    ))
}

/// Compute min_amount_out for the STRIKE sell leg at 2% slippage tolerance.
/// Expected out = collateral_usd / debt_price_per_token.
/// min_out = expected_out * 0.98 (2% slippage buffer for liquidation urgency).
fn compute_sell_min_out(pos: &BorrowPosition, flash_dec: i32) -> U256 {
    let debt_amount_float = pos.debt_amount.to::<u128>() as f64 / 10f64.powi(flash_dec);
    if debt_amount_float <= 0.0 || pos.debt_usd <= 0.0 || pos.collateral_usd <= 0.0 {
        return U256::ZERO;
    }
    // debt_price_usd = pos.debt_usd / debt_amount_float (USD per 1 token unit)
    let debt_price_usd = pos.debt_usd / debt_amount_float;
    // expected_out = collateral_usd / debt_price_usd (in debt token units)
    let expected_out = pos.collateral_usd / debt_price_usd;
    // Apply 2% slippage: min_out = expected * 0.98
    let min_out_raw = (expected_out * 0.98 * 10f64.powi(flash_dec)) as u128;
    U256::from(min_out_raw)
}

/// Returns the pre-sign health factor threshold.
/// Exported so lending.rs can use the same constant for cache invalidation.
pub fn presign_threshold() -> f64 { PRESIGN_THRESHOLD }
