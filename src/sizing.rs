// src/sizing.rs — Aggressive flash loan sizing engine

const MAX_SIZING_ITERATIONS: u32 = 64;

/// Compute actual output for an AMM swap using the constant-product formula.
/// Only applies to AMMs (UniV4 pools). CLOBs have different depth/fill models.
///
/// output = reserve_out - (reserve_out * reserve_in) / (reserve_in + amount_in * (1 - fee))
pub fn amm_output(reserve_in: f64, reserve_out: f64, amount_in: f64, fee: f64) -> f64 {
    if reserve_in <= 0.0 || reserve_out <= 0.0 { return 0.0; }
    let amount_in_with_fee = amount_in * (1.0 - fee);
    (reserve_out * amount_in_with_fee) / (reserve_in + amount_in_with_fee)
}

/// Compute net profit accounting for AMM price impact on both legs of a 2-venue arb.
pub fn compute_net_profit_with_impact(
    flash_usd:   f64,
    buy_r_in:    f64,
    buy_r_out:   f64,
    sell_r_in:   f64,
    sell_r_out:  f64,
    buy_is_amm:  bool,
    sell_is_amm: bool,
    buy_fee:     f64,
    sell_fee:    f64,
    gas_usd:     f64,
) -> f64 {
    let token_out_bought = if buy_is_amm {
        amm_output(buy_r_in, buy_r_out, flash_usd, buy_fee)
    } else {
        flash_usd * (1.0 - buy_fee)
    };

    if token_out_bought <= 0.0 { return -gas_usd; }

    let proceeds = if sell_is_amm {
        amm_output(sell_r_out, sell_r_in, token_out_bought, sell_fee)
    } else {
        token_out_bought * (1.0 - sell_fee)
    };

    proceeds - flash_usd - gas_usd
}

/// Golden-section search constant: (√5 - 1) / 2 ≈ 0.618...
/// Used to bracket the profit-maximising flash size in O(log n) evaluations.
const PHI_CONJ: f64 = 0.6180339887498948482;
const GSS_MAX_ITERS: u32 = 128;

/// Find optimal flash size for a 2-venue arb considering price impact.
///
/// Replaces the O(56) 1%-step grid search with a golden-section search.
/// GSS finds the exact profit peak in O(log ε) iterations regardless of profit
/// curve shape — the grid search could miss the peak between 1% step points
/// on thin pools with a steep profit curve (Finding #14).
///
/// Probe start: imbalance-anchored (Stage 1 of audit sizing protocol):
///   probe_frac = (imbalance * 0.5).clamp(0.005, 0.20)
/// Upper bound: 60% of pool_min, capped at max_flash (hard ceiling check before firing).
/// Returns (optimal_size_usd, optimal_profit_usd).
pub fn optimal_flash_size_with_impact(
    buy_r_in:    f64,
    buy_r_out:   f64,
    sell_r_in:   f64,
    sell_r_out:  f64,
    buy_is_amm:  bool,
    sell_is_amm: bool,
    buy_fee:     f64,
    sell_fee:    f64,
    gas_usd:     f64,
    max_flash:   f64,
) -> (f64, f64) {
    let pool_min = buy_r_in.min(sell_r_out).min(buy_r_out).min(sell_r_in).max(1.0);
    let ceiling  = (0.60 * pool_min).min(max_flash).max(1.0);

    // Stage 1: imbalance-anchored lower bound for initial probe.
    // Imbalance = |buy_r_out/buy_r_in - 1.0| (price dislocation as a fraction).
    // probe_frac ∈ [0.5%, 20%] of pool_min.
    let imbalance   = ((buy_r_out / buy_r_in.max(1.0)) - 1.0).abs();
    let probe_frac  = (imbalance * 0.5).max(0.005).min(0.20);
    let lower_bound = (pool_min * probe_frac).min(ceiling);

    // Stage 2: golden-section search over [lower_bound, ceiling].
    // The profit function is unimodal (concave) — GSS is exact for unimodal functions.
    let profit_at = |size: f64| -> f64 {
        compute_net_profit_with_impact(
            size, buy_r_in, buy_r_out, sell_r_in, sell_r_out,
            buy_is_amm, sell_is_amm, buy_fee, sell_fee, gas_usd,
        )
    };

    let mut lo = lower_bound;
    let mut hi = ceiling;
    let mut iter = 0u32;

    while (hi - lo) > 0.01 && iter < GSS_MAX_ITERS {
        let c = hi - PHI_CONJ * (hi - lo);
        let d = lo + PHI_CONJ * (hi - lo);
        if profit_at(c) < profit_at(d) {
            lo = c;
        } else {
            hi = d;
        }
        iter += 1;
    }

    let optimal_size = (lo + hi) * 0.5;
    let optimal_profit = profit_at(optimal_size);

    if optimal_profit <= 0.0 {
        return (0.0, 0.0);
    }
    (optimal_size, optimal_profit)
}

/// Compute gas cost in USD from gas estimate and live gas parameters.
/// MON is the gas token on Monad.
pub fn compute_gas_cost_usd(
    gas_used:      u64,
    base_fee_gwei: u64,
    priority_gwei: u64,
    mon_price_usd: f64,
) -> f64 {
    let total_gwei = (base_fee_gwei + priority_gwei) as f64;
    let total_mon  = gas_used as f64 * total_gwei * 1e-9;
    total_mon * mon_price_usd
}

/// Legacy formula-based flash size. Used as a fallback or for CLOB-only arbs.
pub fn compute_flash_size(
    r0a:           f64,
    r0b:           f64,
    price_b_over_a: f64,
    fee_pct:       f64,
) -> (f64, f64, f64) {
    let ratio = price_b_over_a;
    let formula_optimal = ((r0a * r0b * ratio).sqrt() - r0a).max(0.0);

    let pool_min = r0a.min(r0b);
    let aggressive_floor = 0.10 * pool_min;

    let mut candidate = formula_optimal.max(aggressive_floor);

    let mut prev_profit = compute_net_profit(candidate, price_b_over_a - 1.0, fee_pct, 0.0);
    let mut iterations = 0u32;
    loop {
        if iterations >= MAX_SIZING_ITERATIONS { break; }
        iterations += 1;
        let next = candidate * 1.10;
        let next_profit = compute_net_profit(next, price_b_over_a - 1.0, fee_pct, 0.0);
        if next_profit <= prev_profit { break; }
        candidate = next;
        prev_profit = next_profit;
    }

    let pool_impact = candidate / pool_min;
    if pool_impact > 0.60 { candidate = 0.60 * pool_min; }

    (formula_optimal, aggressive_floor, candidate)
}

/// Simple linear net profit (no price impact). Used for quick pre-filtering.
pub fn compute_net_profit(flash_usd: f64, spread_pct: f64, loan_fee_pct: f64, gas_cost_usd: f64) -> f64 {
    let gross    = flash_usd * spread_pct;
    let loan_fee = flash_usd * loan_fee_pct;
    gross - loan_fee - gas_cost_usd
}

/// Full debt liquidation — Morpho has no 50% cap.
pub fn compute_liquidation_flash(debt_usd: f64) -> f64 { debt_usd }

/// Gas limit with 12% buffer.
pub fn compute_gas_limit(sim_gas_used: u64) -> u64 {
    (sim_gas_used as f64 * 1.12) as u64
}

/// Compute priority fee for an opportunity.
/// Formula: max(min_gwei, min(max_gwei, profit_fraction × net_profit / gas_units))
pub fn compute_priority_fee(
    net_profit_usd: f64,
    gas_limit:      u64,
    mon_price_usd:  f64,
    fraction:       f64,
    min_gwei:       u64,
    max_gwei:       u64,
) -> u64 {
    if net_profit_usd <= 0.0 || gas_limit == 0 { return min_gwei; }
    let profit_in_mon  = net_profit_usd / mon_price_usd;
    let profit_in_gwei = (profit_in_mon * 1e9) as u64;
    let per_gas_gwei   = profit_in_gwei / gas_limit;
    let bid = (per_gas_gwei as f64 * fraction) as u64;
    bid.clamp(min_gwei, max_gwei)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_amm_output_basic() {
        let out = amm_output(1_000_000.0, 1_000_000.0, 10_000.0, 0.003);
        assert!(out > 9_900.0, "Expected >9900, got {:.2}", out);
        println!("amm_output: {:.4}", out);
    }

    #[test]
    fn test_optimal_size_with_impact() {
        // 1% spread scenario: UniV4 pool R=1M each, Kuru (CLOB) fill at market
        let (size, profit) = optimal_flash_size_with_impact(
            1_000_000.0, 1_010_000.0, // buy reserves (1% price diff)
            1_010_000.0, 1_000_000.0, // sell reserves
            true, false,              // buy is AMM, sell is CLOB
            0.003, 0.001,             // fees
            0.10,                     // gas
            100_000.0,                // max flash
        );
        assert!(profit > 0.0, "Expected positive profit, got {:.4}", profit);
        assert!(size > 0.0,   "Expected non-zero size, got {:.2}", size);
        println!("optimal size=${:.0} profit=${:.2}", size, profit);
    }

    #[test]
    fn test_gas_cost_usd() {
        // 350k gas, 1 gwei base, 0 priority, MON=$1
        let cost = compute_gas_cost_usd(350_000, 1, 0, 1.0);
        let expected = 350_000.0 * 1e-9 * 1.0;
        let diff = (cost - expected).abs();
        assert!(diff < 1e-12, "gas cost mismatch: {:.12} vs {:.12}", cost, expected);
    }

    #[test]
    fn test_iteration_cap() {
        // Infinite-spread scenario should still terminate
        let (_, _, _) = compute_flash_size(f64::MAX, f64::MAX, 2.0, 0.0);
    }

    #[test]
    fn test_sizing_aggressive_floor() {
        let (formula, floor, recommended) = compute_flash_size(
            12_500_000.0, 4_200_000.0, 1.0055, 0.003,
        );
        assert!(floor >= 420_000.0);
        assert!(recommended >= floor);
        assert!(recommended <= 0.60 * 4_200_000.0);
        println!("Formula=${:.0} Floor=${:.0} Rec=${:.0}", formula, floor, recommended);
    }

    #[test]
    fn test_net_profit_morpho_flash() {
        let net = compute_net_profit(420_000.0, 0.0055, 0.0, 0.001);
        assert!(net > 2_000.0, "Expected >$2000, got ${:.2}", net);
    }

    #[test]
    fn test_compute_priority_fee() {
        // $100 profit, 350k gas, MON=$1, 10% fraction
        let fee = compute_priority_fee(100.0, 350_000, 1.0, 0.10, 1, 500);
        assert!(fee >= 1, "Must be >= min");
        assert!(fee <= 500, "Must be <= max");
        println!("priority fee: {} gwei", fee);
    }

    #[test]
    fn test_full_liquidation_flash() {
        assert_eq!(compute_liquidation_flash(450_000.0), 450_000.0);
    }

    #[test]
    fn test_gas_limit_buffer() {
        assert_eq!(compute_gas_limit(150_000), 168_000);
    }
}

// ─── Token Decimal Helpers ────────────────────────────────────────────────────
//
// Use these instead of hardcoded scaling factors. Tokens not in the 6-decimal
// set default to 18 decimals (correct for ETH-like assets).
// Populate the 6-decimal set via SIX_DECIMAL_TOKENS in .env.

use alloy::primitives::Address;

// Six-decimal token set populated from config at startup via init_decimals_cache().
// See SIX_DECIMAL_TOKENS in .env.example for mainnet addresses.

use std::sync::OnceLock;
use std::collections::HashMap as DecimalsMap;

static DECIMALS_CACHE: OnceLock<DecimalsMap<[u8; 20], u32>> = OnceLock::new();

/// Call once at process startup with the list of 6-decimal token addresses
/// from config (USDC_ADDRESS, USDT_ADDRESS, ...).
pub fn init_decimals_cache(six_dec_tokens: Vec<Address>) {
    let map: DecimalsMap<[u8; 20], u32> = six_dec_tokens
        .into_iter()
        .map(|a| (*a.as_ref(), 6u32))
        .collect();
    let _ = DECIMALS_CACHE.set(map);
}

/// Derive ERC-20 decimals for a token address.
/// Returns 6 for known stablecoins (populated from config), 18 otherwise.
pub fn token_decimals_for(token: Address) -> u32 {
    if let Some(cache) = DECIMALS_CACHE.get() {
        if let Some(&dec) = cache.get(token.as_ref() as &[u8; 20]) {
            return dec;
        }
    }
    18 // Default: ETH-like assets (MON, WETH, WBTC, LSTs)
}

/// Convert a USD value to raw token units using the correct decimals.
pub fn usd_to_raw(usd: f64, token: Address, token_price_usd: f64) -> u128 {
    let decimals  = token_decimals_for(token);
    let scale     = 10f64.powi(decimals as i32);
    ((usd / token_price_usd.max(0.000001)) * scale) as u128
}

/// Convert a raw ERC-20 amount to human units using the token's decimals.
pub fn to_human(amount_raw: u128, token: Address) -> f64 {
    amount_raw as f64 / 10f64.powi(token_decimals_for(token) as i32)
}

/// Normalize a raw fill ratio into a human-unit price of `token_out` per `token_in`,
/// correcting for differing ERC-20 decimals (Finding #H3).
///
/// Raw `amount_out / amount_in` is meaningless whenever the two tokens have
/// different decimals (e.g. USDC 6 vs WETH 18 is off by 10^12). The correct price is:
///   price = (amount_out / 10^dec_out) / (amount_in / 10^dec_in)
pub fn normalize_fill_price(
    amount_in_raw:  u128,
    amount_out_raw: u128,
    token_in:       Address,
    token_out:      Address,
) -> f64 {
    let in_human  = to_human(amount_in_raw,  token_in);
    let out_human = to_human(amount_out_raw, token_out);
    if in_human <= 0.0 { return 0.0; }
    out_human / in_human
}
