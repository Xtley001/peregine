// src/types.rs — Core domain types for Peregrine MEV system

use alloy::primitives::{Address, Bytes, TxHash, U256};
use std::fmt;
use serde::{Deserialize, Serialize};

// ─── Venues ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Hash, Eq, PartialEq, Serialize, Deserialize)]
pub enum Venue {
    UniswapV4,
    Kuru,
    Crystal,
    MondayTrade,
    Curve, // kept as sentinel — no router, no encoder, no active strategy fires through it
}

impl Venue {
    pub fn default_fee(&self) -> f64 {
        match self {
            Venue::UniswapV4   => 0.003,
            Venue::Kuru        => 0.001,
            Venue::Crystal     => 0.001,
            Venue::MondayTrade => 0.002,
            Venue::Curve       => 0.0004,
        }
    }

    /// Default fee in basis points — fallback when edge.fee_tier_bps == 0.
    /// Used by get_edge_fee_bps() in PULSE and DIVE to encode correct pool keys.
    pub fn default_fee_bps(&self) -> u32 {
        match self {
            Venue::UniswapV4   => 30,   // 0.30% — most common V4 pool
            Venue::Kuru        => 10,   // 0.10%
            Venue::Crystal     => 10,   // 0.10%
            Venue::MondayTrade => 20,   // 0.20%
            Venue::Curve       => 4,    // 0.04%
        }
    }

    pub fn short_name(&self) -> &'static str {
        match self {
            Venue::UniswapV4   => "UNI-V4",
            Venue::Kuru        => "KURU",
            Venue::Crystal     => "CRYSTAL",
            Venue::MondayTrade => "MONDAY",
            Venue::Curve       => "CURVE",
        }
    }
}

impl fmt::Display for Venue {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.short_name())
    }
}

// ─── Strategies ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq, Serialize, Deserialize)]
pub enum Strategy {
    Dive,   // ID 1
    Molt,   // ID 4
    Strike, // ID 5
    Pulse,  // ID 7
}

impl Strategy {
    pub fn id(&self) -> u8 {
        match self {
            Strategy::Dive   => 1,
            Strategy::Molt   => 4,
            Strategy::Strike => 5,
            Strategy::Pulse  => 7,
        }
    }

    pub fn daily_gas_budget_usd(&self) -> f64 {
        match self {
            Strategy::Dive   => 50.0,
            Strategy::Molt   => 20.0,
            Strategy::Strike => 40.0,
            Strategy::Pulse  => 30.0,
        }
    }

    pub fn gas_budget_from_config(&self, cfg: &crate::config::Config) -> f64 {
        match self {
            Strategy::Dive   => cfg.dive_gas_budget_usd,
            Strategy::Molt   => cfg.molt_gas_budget_usd,
            Strategy::Strike => cfg.strike_gas_budget_usd,
            Strategy::Pulse  => cfg.pulse_gas_budget_usd,
        }
    }
}

impl fmt::Display for Strategy {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Strategy::Dive   => write!(f, "DIVE"),
            Strategy::Molt   => write!(f, "MOLT"),
            Strategy::Strike => write!(f, "STRIKE"),
            Strategy::Pulse  => write!(f, "PULSE"),
        }
    }
}

// ─── Flash Sources ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum FlashSource {
    Morpho,    // 0% fee — always preferred
    Neverland, // 0.05% fee — fallback when Morpho lacks token liquidity
}

impl FlashSource {
    pub fn fee(&self) -> f64 {
        match self {
            FlashSource::Morpho    => 0.0,
            FlashSource::Neverland => 0.0005,
        }
    }
}

// ─── Price Graph ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct PriceEdge {
    pub price: f64,
    pub liquidity_usd: f64,
    pub reserve_0: f64,
    pub reserve_1: f64,
    pub last_block: u64,
    pub last_tx_idx: u64,
    pub venue: Venue,
    /// Actual pool fee in basis points (e.g. 30 = 0.30%).
    /// Sourced from pool creation event. Replaces flat per-Venue default.
    pub fee_tier_bps: u32,
    /// CLOB market contract address for this edge (Address::ZERO for AMMs).
    /// Populated from market_list at index time. Used by scan_dive() to build
    /// the correct marketOrder(market, ...) calldata — NOT pair.token_in.
    /// None for AMM venues (UniswapV4) where the pool address is not needed.
    pub market_id: Option<Address>,
}

impl Default for PriceEdge {
    fn default() -> Self {
        Self {
            price: 0.0,
            liquidity_usd: 0.0,
            reserve_0: 0.0,
            reserve_1: 0.0,
            last_block: 0,
            last_tx_idx: 0,
            venue: Venue::UniswapV4,
            fee_tier_bps: 0,
            market_id: None,
        }
    }
}

impl PriceEdge {
    /// Edge is stale after 15 blocks (~7.5s on Monad).
    /// A CLOB with 1 fill per 5s would appear stale for >75% of all blocks, causing
    /// DIVE to skip real spread opportunities on thinly-traded pairs.
    /// Use venue-specific staleness: AMMs (UniV4) tolerate 5 blocks; CLOBs 20 blocks.
    pub fn is_stale(&self, current_block: u64) -> bool {
        let threshold = match self.venue {
            Venue::UniswapV4 | Venue::Curve => 5,   // AMMs reprice on every swap
            Venue::Kuru | Venue::Crystal | Venue::MondayTrade => 20, // CLOBs: lower fill freq
        };
        current_block.saturating_sub(self.last_block) > threshold
    }

    /// Actual fee as a fraction. Falls back to venue default if fee_tier_bps not set.
    pub fn fee(&self) -> f64 {
        if self.fee_tier_bps > 0 {
            self.fee_tier_bps as f64 / 10_000.0
        } else {
            self.venue.default_fee()
        }
    }
}

// ─── Arbitrage Opportunity ────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct ArbOpportunity {
    pub strategy: Strategy,
    pub flash_size_usd: f64,
    pub estimated_net_usd: f64,
    pub estimated_gas_usd: f64,
    pub path: Vec<(Address, Address, Venue)>,
    pub flash_source: FlashSource,
    pub detected_block: u64,
    pub calldata: Option<Bytes>,
    /// For MOLT: the MON token address. None for other strategies.
    pub mon_addr: Option<Address>,
    /// Flash loan token address.
    /// Required by SimEngine to call onFlashLoan with the correct token.
    pub flash_token: Address,
    /// Flash loan amount in raw token units (correct decimals per token).
    pub flash_amount: U256,
    /// Flash token decimals (set at scan time via token_decimals_for()).
    /// Used by simulation.rs to parse profit from REVM return data correctly.
    pub flash_token_decimals: u32,
}

impl ArbOpportunity {
    /// Rank by absolute net profit — maximises dollars in wallet, not profit/gas ratio.
    /// This is only useful when gas-constrained across many opportunities per block.
    /// Peregrine fires one tx per strategy per block (nonce model), so the correct
    /// metric is ABSOLUTE net profit — a $10 profit at 5:1 ratio beats $2 at 20:1.
    /// gas_usd is used only as a kill-switch filter (net < gas × 1.5 → skip), not ranking.
    pub fn rank_score(&self) -> f64 {
        self.estimated_net_usd  // sort by absolute net profit descending
    }

    /// Returns true if this opportunity fails to clear a minimum profit-to-gas ratio.
    /// Used as a kill-switch filter; not for ranking between profitable opportunities.
    pub fn below_gas_threshold(&self) -> bool {
        self.estimated_gas_usd > 0.0
            && self.estimated_net_usd < self.estimated_gas_usd * 1.5
    }
}

// ─── Simulation Result ────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct SimResult {
    pub profit_usd: f64,
    pub gas_used: u64,
    pub gas_limit: u64,
    pub reverted: bool,
    pub revert_reason: Option<String>,
    pub sim_ms: f64,
    pub flash_token_decimals: u32,
}

// ─── Borrow Position (STRIKE / lending monitor) ───────────────────────────────

#[derive(Debug, Clone)]
pub struct BorrowPosition {
    pub borrower: Address,
    pub collateral_asset: Address,
    pub collateral_usd: f64,
    /// Raw collateral token balance in native token units (e.g. wei for WETH).
    /// Stored so collateral_usd_at_price() can produce exact USD at any oracle price
    /// without requiring a stored "old price" — the amount itself is the invariant.
    pub collateral_amount_raw: U256,
    /// Decimal exponent for the collateral asset (6 for USDC/USDT, 18 for WETH/MON).
    pub collateral_decimals: u32,
    pub debt_asset: Address,
    pub debt_usd: f64,
    /// Raw debt amount in token units (correct decimals).
    /// Used as flash loan amount for STRIKE — not debt_usd × 1e6.
    pub debt_amount: U256,
    pub health_factor: f64,
    pub liq_threshold: f64,
    pub last_updated_block: u64,
    pub pre_signed_tx: Option<Bytes>,
    /// Block at which pre_signed_tx was built — stale after 5 blocks (~2.5s).
    /// STRIKE rejects pre-signed txs built more than 5 blocks ago to prevent
    /// submitting stale calldata after collateral/debt values have moved.
    pub pre_sign_block: u64,
    /// Liquidation bonus from Neverland ReserveData (e.g. 0.05 = 5%).
    /// Default 0.05 until wired to live protocol getReserveData() call.
    pub liquidation_bonus: f64,
}

impl BorrowPosition {
    pub fn compute_health_factor(collateral_usd: f64, liq_threshold: f64, debt_usd: f64) -> f64 {
        if debt_usd == 0.0 { return f64::MAX; }
        (collateral_usd * liq_threshold) / debt_usd
    }

    pub fn liquidation_profit_usd(&self) -> f64 {
        self.debt_usd * self.liquidation_bonus
    }

    pub fn is_liquidatable(&self) -> bool { self.health_factor < 1.0 }

    /// Recompute collateral USD at a new oracle price using the stored token amount.
    /// This is the exact computation — no approximation needed because we store
    /// collateral_amount_raw at Supply/Liquidation events.
    pub fn collateral_usd_at_price(&self, new_price_usd: f64) -> f64 {
        if new_price_usd <= 0.0 { return self.collateral_usd; }
        if self.collateral_amount_raw.is_zero() {
            // Fallback for positions loaded before this field was added.
            return self.collateral_usd;
        }
        let scale = 10f64.powi(self.collateral_decimals as i32);
        let amount_normalised = self.collateral_amount_raw.to::<u128>() as f64 / scale;
        amount_normalised * new_price_usd
    }

    // Presign zone: HF < 1.30. Provides 30% margin before liquidation threshold
    // On Monad's 0.5s blocks, a position at HF=1.20 can cross HF=1.0 in 2-3 blocks
    // during a sharp price move. Competitors watching on-chain will already be pre-signed.
    // Store pre-signed txs for all positions in [1.0, 1.30) — storage cost is trivial.
    pub fn in_presign_zone(&self) -> bool { self.health_factor >= 1.0 && self.health_factor < 1.30 }
}

// ─── LST State (MOLT) ─────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct LstState {
    pub token: Address,
    pub name: String,
    pub dex_price_usd: f64,
    pub nav_usd: f64,
    pub discount_pct: f64,
    pub instant_redeem: bool,
    pub last_block: u64,
}

impl LstState {
    pub fn is_opportunity(&self, min_discount_pct: f64) -> bool {
        self.discount_pct > min_discount_pct
    }
}

// ─── Alerts ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub enum AlertSeverity { Critical, Warning, Info }

#[derive(Debug, Clone, Serialize)]
pub struct Alert {
    pub severity: AlertSeverity,
    pub message: String,
    pub timestamp: u64,
    pub strategy: Option<Strategy>,
}

// ─── Execution Record ────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct ExecutionRecord {
    pub strategy: Strategy,
    pub tx_hash: Option<TxHash>,
    pub flash_size_usd: f64,
    pub net_profit_usd: f64,
    pub gas_cost_usd: f64,
    pub success: bool,
    pub revert_reason: Option<String>,
    pub block: u64,
    pub timestamp: u64,
    pub sim_ms: f64,
    pub total_ms: f64,
}
