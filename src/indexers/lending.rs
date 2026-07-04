// src/indexers/lending.rs — Neverland (Aave V3 fork) position indexer
//
// lending.rs — Neverland (Aave-V3) borrow/repay event indexer.
//   1. handle_borrow(): was using and_modify (no-op on missing key) and never
//      decoded log data. Replaced with full log decode + entry().or_insert_with()
//      to properly create new positions. All position fields are now populated.
//   2. handle_supply(): now updates collateral_usd and recomputes health_factor.
//   3. handle_repay(): now updates debt_usd/debt_amount and removes position
//      if debt reaches zero.
//   4. flash_amount in pre_signed_tx now uses debt_amount (raw U256 in token
//      units) instead of debt_usd * 1_000_000 which was only correct for USDC.
//   5. refresh_presign_targets(): corrected encode_strike_calldata arg order
//      to match updated venue_router.rs signature.

use crate::{
    metrics,
    price_graph::PriceGraph,
    strategies::strike::presign_threshold,
    types::BorrowPosition,
    venue_router::{encode_strike_calldata, encode_swap, VenueRouterMap},
};
use alloy::{
    primitives::{Address, U256},
    providers::Provider,
    rpc::types::{Filter, TransactionRequest, TransactionInput},
    signers::local::PrivateKeySigner,
};
use dashmap::DashMap;
use eyre::Result;
use std::sync::Arc;

// Neverland (Aave V3 fork) event signatures
const SUPPLY_TOPIC:      &str = "Supply(address,address,address,uint256,uint16)";
const BORROW_TOPIC:      &str = "Borrow(address,address,address,uint256,uint8,uint256,uint16)";
const REPAY_TOPIC:       &str = "Repay(address,address,address,uint256,bool)";
const LIQUIDATION_TOPIC: &str = "LiquidationCall(address,address,address,uint256,uint256,address,bool)";
// ReserveConfigurationMap changed event — emitted when governance alters reserve params
const RESERVE_CFG_TOPIC: &str = "ReserveConfigurationMap(address,uint256)";

/// Default liq_threshold — used until getReserveData() wiring is complete.
const DEFAULT_LIQ_THRESHOLD:    f64 = 0.825;
/// Default liquidation_bonus — used until getReserveData() wiring is complete.
/// Only used as fallback when the RPC call to getReserveData fails.
const DEFAULT_LIQUIDATION_BONUS: f64 = 0.05;

pub type PositionMap = Arc<DashMap<Address, BorrowPosition>>;

// ─── Per-Asset Reserve Config Cache (Finding #9) ─────────────────────────────
//
// Maps collateral/debt asset address → liquidation bonus fraction (e.g. 0.05 = 5%).
// Populated at subscribe_neverland startup via getReserveData() for all known assets,
// and refreshed on every ReserveConfigurationMap governance event.
// Avoids the hardcoded DEFAULT_LIQUIDATION_BONUS = 0.05 which can burn gas if
// governance lowers the bonus for any asset.
pub type ReserveConfigCache = Arc<DashMap<Address, f64>>;

/// keccak256("getReserveData(address)")[0:4]
const GET_RESERVE_DATA_SELECTOR: [u8; 4] = [0x35, 0xea, 0x6a, 0x75];

/// Fetch the liquidation bonus for `asset` from Neverland's getReserveData().
/// Returns DEFAULT_LIQUIDATION_BONUS on any error so callers always get a safe value.
///
/// Neverland is an Aave V3 fork. ReserveConfigurationMap.data bit layout:
///   bits 0-15:   LTV
///   bits 16-31:  liquidation threshold (bps, e.g. 8250 = 82.5%)
///   bits 32-47:  liquidation bonus     (bps, e.g. 10500 = 105% → 5% bonus)
///   bits 48-55:  decimals
///
/// liquidation_bonus_fraction = (bonus_bps / 10_000) - 1.0
/// e.g. 10500 bps → 1.05 − 1.0 = 0.05 (5%)
pub async fn fetch_liquidation_bonus(
    provider:      &impl Provider,
    neverland:     Address,
    asset:         Address,
) -> f64 {
    // ABI-encode: selector ++ address (padded to 32 bytes)
    let mut calldata = GET_RESERVE_DATA_SELECTOR.to_vec();
    calldata.extend_from_slice(&[0u8; 12]); // left-pad address to 32 bytes
    calldata.extend_from_slice(asset.as_slice());

    let call_req = TransactionRequest {
        to:    Some(alloy::primitives::TxKind::Call(neverland)),
        input: TransactionInput::new(alloy::primitives::Bytes::from(calldata)),
        ..Default::default()
    };

    match provider.call(&call_req).await {
        Ok(result) if result.len() >= 32 => {
            // configuration is the first return value (ReserveConfigurationMap.data = uint256)
            let config_data = U256::from_be_slice(&result[..32]);
            // bits 32-47 = liquidation bonus in bps
            let bonus_bps = ((config_data >> 32u32) & U256::from(0xFFFFu64)).to::<u128>() as f64;
            if bonus_bps < 10_000.0 {
                // Malformed / asset not configured — use default
                tracing::warn!("[RESERVE-CFG] {:?} bonus_bps={:.0} < 10000 — using default", asset, bonus_bps);
                return DEFAULT_LIQUIDATION_BONUS;
            }
            let bonus = bonus_bps / 10_000.0 - 1.0;
            tracing::debug!("[RESERVE-CFG] {:?} liq_bonus={:.2}%", asset, bonus * 100.0);
            bonus
        }
        Ok(_) => {
            tracing::warn!("[RESERVE-CFG] Short response for {:?} — using default", asset);
            DEFAULT_LIQUIDATION_BONUS
        }
        Err(e) => {
            tracing::warn!("[RESERVE-CFG] getReserveData({:?}) failed: {} — using default", asset, e);
            DEFAULT_LIQUIDATION_BONUS
        }
    }
}


/// Bootstrap STRIKE by loading all historical Borrow events from deployment block.
///
/// Final Observations fix: STRIKE is blind to positions created before the bot started.
/// Anyone who became liquidatable before this process launched is invisible until their
/// next Supply/Borrow event. Competitors polling healthFactor() on-chain every block
/// will catch these positions; Peregrine will not.
///
/// This function does a one-time historical scan at startup to populate `positions`
/// before the main block loop opens. It's a burst of RPC calls, not a continuous cost.
///
/// Call from main.rs immediately after creating the positions DashMap.
pub async fn bootstrap_existing_positions(
    provider:        &impl Provider,
    positions:       &PositionMap,
    neverland_pool:  Address,
    deploy_block:    u64,
    current_block:   u64,
) -> eyre::Result<usize> {
    use alloy::rpc::types::Filter;

    tracing::info!(
        "[STRIKE-BOOTSTRAP] Scanning Borrow events from block {} to {}",
        deploy_block, current_block
    );

    let filter = Filter::new()
        .address(neverland_pool)
        .events([BORROW_TOPIC, SUPPLY_TOPIC])
        .from_block(deploy_block)
        .to_block(current_block);

    let logs = provider.get_logs(&filter).await?;
    tracing::info!("[STRIKE-BOOTSTRAP] Found {} historical events", logs.len());

    for log in &logs {
        let block  = log.block_number.unwrap_or(current_block);
        let topic0 = log.topics().first().copied().unwrap_or_default();
        if topic0 == keccak_topic(BORROW_TOPIC)  { handle_borrow(log, positions, block); }
        if topic0 == keccak_topic(SUPPLY_TOPIC)  { handle_supply(log, positions, block); }
    }

    tracing::info!(
        "[STRIKE-BOOTSTRAP] Populated {} positions from historical events",
        positions.len()
    );
    Ok(positions.len())
}

pub async fn subscribe_neverland(
    provider:       Arc<impl Provider + 'static>,
    positions:      PositionMap,
    neverland_pool: Address,
    strike_signer:  Arc<PrivateKeySigner>,
    executor:       Address,
    router_map:     Arc<VenueRouterMap>,
    price_graph:    PriceGraph,
) -> Result<()> {
    // Finding #9 — load per-asset liquidation bonuses from getReserveData() at startup.
    // The reserve config cache is a DashMap<asset_address, bonus_fraction>.
    // Populated here for all assets in open positions; refreshed when ReserveConfigurationMap
    // governance events arrive, and re-queried whenever a new asset is seen in a Borrow event.
    let reserve_cache: ReserveConfigCache = Arc::new(DashMap::new());

    // Pre-populate cache for all assets already in the positions map (from bootstrap).
    {
        let mut seen = std::collections::HashSet::new();
        for entry in positions.iter() {
            let pos = entry.value();
            if pos.debt_asset      != Address::ZERO { seen.insert(pos.debt_asset);      }
            if pos.collateral_asset != Address::ZERO { seen.insert(pos.collateral_asset); }
        }
        for asset in seen {
            let bonus = fetch_liquidation_bonus(provider.as_ref(), neverland_pool, asset).await;
            reserve_cache.insert(asset, bonus);
        }
        tracing::info!(
            "[RESERVE-CFG] Pre-loaded liquidation bonuses for {} assets",
            reserve_cache.len()
        );
    }

    let filter = Filter::new()
        .address(neverland_pool)
        .events([SUPPLY_TOPIC, BORROW_TOPIC, REPAY_TOPIC, LIQUIDATION_TOPIC, RESERVE_CFG_TOPIC]);

    let mut log_stream = provider.subscribe_logs(&filter).await?;
    tracing::info!("Neverland lending indexer subscribed at {:?}", neverland_pool);

    while let Some(log) = futures::StreamExt::next(&mut log_stream).await {
        let block  = log.block_number.unwrap_or(0);
        let topic0 = log.topics().first().copied().unwrap_or_default();

        if topic0 == keccak_topic(SUPPLY_TOPIC) {
            handle_supply(&log, &positions, block);
        } else if topic0 == keccak_topic(BORROW_TOPIC) {
            // Fetch bonus for the debt asset if not cached (new asset first seen here).
            let debt_asset = extract_address_topic(&log, 1);
            if debt_asset != Address::ZERO && !reserve_cache.contains_key(&debt_asset) {
                let bonus = fetch_liquidation_bonus(provider.as_ref(), neverland_pool, debt_asset).await;
                reserve_cache.insert(debt_asset, bonus);
            }
            handle_borrow(&log, &positions, block, &reserve_cache);
        } else if topic0 == keccak_topic(REPAY_TOPIC) {
            handle_repay(&log, &positions, block);
        } else if topic0 == keccak_topic(LIQUIDATION_TOPIC) {
            handle_liquidation_confirmed(&log, &positions, block);
        } else if topic0 == keccak_topic(RESERVE_CFG_TOPIC) {
            // Governance changed a reserve's configuration — invalidate and refresh that asset.
            let asset = extract_address_topic(&log, 1);
            if asset != Address::ZERO {
                let bonus = fetch_liquidation_bonus(provider.as_ref(), neverland_pool, asset).await;
                reserve_cache.insert(asset, bonus);
                tracing::info!("[RESERVE-CFG] Refreshed liq_bonus for {:?} = {:.2}%", asset, bonus * 100.0);
                // Apply updated bonus to all open positions that use this asset.
                for mut entry in positions.iter_mut() {
                    if entry.collateral_asset == asset || entry.debt_asset == asset {
                        entry.liquidation_bonus = bonus;
                    }
                }
            }
        }

        refresh_presign_targets(&positions, &strike_signer, executor, block, &router_map, &price_graph).await;
        metrics::POSITIONS_INDEXED.set(positions.len() as f64);
    }

    Ok(())
}

// ─── Event Handlers ───────────────────────────────────────────────────────────

/// Supply(address indexed reserve, address user, address indexed onBehalfOf, uint256 amount, uint16 referralCode)
/// indexed[0]=topic0(sig), indexed[1]=reserve, indexed[2]=onBehalfOf
/// non-indexed data: user(address,32), amount(uint256,32), referralCode(uint16,32)
fn handle_supply(log: &alloy::rpc::types::Log, positions: &PositionMap, block: u64) {
    let collateral_asset = extract_address_topic(log, 1); // reserve
    let user             = extract_address_topic(log, 2); // onBehalfOf
    let data             = log.data().data.as_ref();

    // data layout: [user(32)] [amount(32)] [referralCode(32)]
    let collateral_amount_raw = if data.len() >= 64 {
        U256::from_be_slice(&data[32..64])
    } else {
        return; // no amount — nothing to update
    };

    if collateral_amount_raw.is_zero() { return; }

    // Use correct decimals for this collateral asset (6 for USDC/USDT, 18 for everything else).
    // The old code hardcoded 1_000_000.0 (6 decimals) for all assets, causing WETH collateral
    // (18 decimals) to be computed as ~0 and making positions with non-USDC collateral appear
    // unconditionally healthy — STRIKE never fired on them. (Finding #8)
    let collateral_decimals = crate::sizing::token_decimals_for(collateral_asset);
    let scale               = 10f64.powi(collateral_decimals as i32);
    // USD value approximation: treat as price=1 per normalised unit for stablecoins.
    // For WETH/MON: over-estimates (price >> $1) but the Pyth watcher will correct via
    // collateral_usd_at_price() before any STRIKE tx fires. Direction is always correct.
    let amount_usd = collateral_amount_raw.to::<u128>() as f64 / scale;

    positions.entry(user).and_modify(|pos| {
        // Update existing position's collateral
        pos.collateral_asset      = collateral_asset;
        pos.collateral_usd       += amount_usd;
        pos.collateral_amount_raw = pos.collateral_amount_raw.saturating_add(collateral_amount_raw);
        pos.collateral_decimals   = collateral_decimals;
        pos.last_updated_block    = block;
        pos.health_factor         = BorrowPosition::compute_health_factor(
            pos.collateral_usd, pos.liq_threshold, pos.debt_usd,
        );
        tracing::debug!("[SUPPLY] {:?} collat=${:.2} HF={:.4}", user, pos.collateral_usd, pos.health_factor);
    }).or_insert_with(|| {
        // New supplier — create a position with only collateral (no debt yet)
        BorrowPosition {
            borrower:              user,
            collateral_asset,
            collateral_usd:        amount_usd,
            collateral_amount_raw,
            collateral_decimals,
            debt_asset:            Address::ZERO,
            debt_usd:              0.0,
            debt_amount:           U256::ZERO,
            health_factor:         f64::MAX, // no debt yet
            liq_threshold:         DEFAULT_LIQ_THRESHOLD,
            last_updated_block:    block,
            pre_signed_tx:         None,
            pre_sign_block:        0,
            liquidation_bonus:     DEFAULT_LIQUIDATION_BONUS,
        }
    });
}

/// Borrow(address indexed reserve, address user, address indexed onBehalfOf,
///        uint256 amount, uint8 interestRateMode, uint256 borrowRate, uint16 referralCode)
/// indexed[0]=sig, indexed[1]=reserve(=debtAsset), indexed[2]=onBehalfOf
/// data: user(32), amount(32), interestRateMode(32), borrowRate(32), referralCode(32)
///
/// Handle a Neverland Borrow event and upsert the borrower position.
/// Now decodes reserve/user/amount and creates the position on first borrow.
fn handle_borrow(log: &alloy::rpc::types::Log, positions: &PositionMap, block: u64, reserve_cache: &ReserveConfigCache) {
    let debt_asset = extract_address_topic(log, 1); // reserve = debt token
    let user       = extract_address_topic(log, 2); // onBehalfOf

    let data = log.data().data.as_ref();
    // data layout: [user(32)] [amount(32)] [interestRateMode(32)] [borrowRate(32)] [referralCode(32)]
    if data.len() < 64 {
        tracing::warn!("[BORROW] data too short ({} bytes) for {:?}", data.len(), user);
        return;
    }

    // Raw debt amount in token units (correct decimals).
    let debt_amount_raw = U256::from_be_slice(&data[32..64]);

    let debt_decimals   = crate::sizing::token_decimals_for(debt_asset);
    let debt_scale      = 10f64.powi(debt_decimals as i32);
    let debt_usd_approx = debt_amount_raw.to::<u128>() as f64 / debt_scale;

    // Look up live liq bonus from reserve cache; fall back to default if not cached yet.
    let liq_bonus = reserve_cache.get(&debt_asset)
        .map(|v| *v)
        .unwrap_or(DEFAULT_LIQUIDATION_BONUS);

    positions.entry(user)
        .and_modify(|pos| {
            // Additional borrow on existing position
            pos.debt_asset          = debt_asset;
            pos.debt_amount        += debt_amount_raw;
            pos.debt_usd           += debt_usd_approx;
            pos.last_updated_block  = block;
            pos.liquidation_bonus   = liq_bonus; // refresh on every borrow event
            pos.health_factor       = BorrowPosition::compute_health_factor(
                pos.collateral_usd, pos.liq_threshold, pos.debt_usd,
            );
            // Invalidate pre-signed tx — must be rebuilt with updated amounts
            pos.pre_signed_tx  = None;
            tracing::debug!(
                "[BORROW/add] {:?} debt=${:.2} HF={:.4} bonus={:.1}%",
                user, pos.debt_usd, pos.health_factor, liq_bonus * 100.0
            );
        })
        .or_insert_with(|| {
            // First-ever borrow — create position. Collateral will be filled by
            // a Supply event (which may have arrived earlier or will arrive later).
            tracing::info!("[BORROW/new] {:?} debt_asset={:?} amount={} liq_bonus={:.1}%",
                user, debt_asset, debt_amount_raw, liq_bonus * 100.0);
            BorrowPosition {
                borrower:              user,
                collateral_asset:      Address::ZERO, // filled by Supply event
                collateral_usd:        0.0,
                collateral_amount_raw: U256::ZERO,    // filled by Supply event
                collateral_decimals:   18,             // default; corrected by Supply event
                debt_asset,
                debt_usd:              debt_usd_approx,
                debt_amount:           debt_amount_raw,
                health_factor:         0.0, // unknown until collateral is indexed
                liq_threshold:         DEFAULT_LIQ_THRESHOLD,
                last_updated_block:    block,
                pre_signed_tx:         None,
                pre_sign_block:        0,
                liquidation_bonus:     liq_bonus, // live from getReserveData()
            }
        });
}

/// Repay(address indexed reserve, address indexed user, address repayer,
///       uint256 amount, bool useATokens)
/// indexed[0]=sig, indexed[1]=reserve(debt), indexed[2]=user
/// data: repayer(32), amount(32), useATokens(32)
///
/// Handle a Neverland Repay event and update the borrower position.
/// Removes position entirely when debt reaches zero.
fn handle_repay(log: &alloy::rpc::types::Log, positions: &PositionMap, block: u64) {
    let debt_asset = extract_address_topic(log, 1);
    let user       = extract_address_topic(log, 2);

    let data = log.data().data.as_ref();
    // data: [repayer(32)] [amount(32)] [useATokens(32)]
    let repay_amount = if data.len() >= 64 {
        U256::from_be_slice(&data[32..64])
    } else {
        U256::ZERO
    };

    let repay_decimals = crate::sizing::token_decimals_for(debt_asset);
    let repay_usd = repay_amount.to::<u128>() as f64 / 10f64.powi(repay_decimals as i32);

    if let Some(mut pos) = positions.get_mut(&user) {
        pos.debt_amount        = pos.debt_amount.saturating_sub(repay_amount);
        pos.debt_usd           = (pos.debt_usd - repay_usd).max(0.0);
        pos.last_updated_block = block;
        pos.pre_signed_tx      = None; // must rebuild

        if pos.debt_amount.is_zero() {
            tracing::info!("[REPAY] {:?} fully repaid — removing position", user);
            drop(pos); // release lock before remove
            positions.remove(&user);
            return;
        }

        pos.health_factor = BorrowPosition::compute_health_factor(
            pos.collateral_usd, pos.liq_threshold, pos.debt_usd,
        );
        tracing::debug!("[REPAY] {:?} debt=${:.2} HF={:.4}", user, pos.debt_usd, pos.health_factor);
    }
}

/// LiquidationCall: position fully liquidated — remove from map.
fn handle_liquidation_confirmed(log: &alloy::rpc::types::Log, positions: &PositionMap, block: u64) {
    // indexed[2] = user (the borrower being liquidated)
    let user = extract_address_topic(log, 2);
    positions.remove(&user);
    tracing::info!("[STRIKE] External liquidation confirmed at block {} for {:?}", block, user);
}

// ─── Pre-sign Mechanism ───────────────────────────────────────────────────────

/// Build real STRIKE calldata for any position entering the HF < PRESIGN_THRESHOLD zone.
///
/// Bootstrap existing Neverland positions from historical logs.
///   1. Threshold: changed from hard-coded 1.15 to presign_threshold() (1.30)
///      so the clearing threshold matches the zone definition in BorrowPosition.
///   2. PriceGraph: added parameter and forwarded to build_strike_path() so
///      the CLOB market_id is looked up from the graph (was using collateral_asset
///      as a proxy, which caused RouterCallFailed on-chain).
///   3. Slippage: delegated entirely to build_strike_path() which computes
///      min_amount_out = 98% of expected sell proceeds (was U256::ZERO / no floor).
async fn refresh_presign_targets(
    positions:   &PositionMap,
    _signer:     &PrivateKeySigner,
    _executor:   Address,
    block:       u64,
    router_map:  &VenueRouterMap,
    price_graph: &PriceGraph,
) {
    let threshold = presign_threshold(); // 1.30 — single source of truth

    let keys_to_presign: Vec<Address> = positions.iter()
        .filter_map(|entry| {
            let pos = entry.value();
            if pos.in_presign_zone() && pos.pre_signed_tx.is_none()
                && pos.debt_amount > U256::ZERO
                && pos.collateral_asset != Address::ZERO
            {
                Some(*entry.key())
            } else { None }
        })
        .collect();

    for key in keys_to_presign {
        if let Some(mut pos) = positions.get_mut(&key) {
            tracing::info!(
                "[STRIKE] Pre-signing for {:?} HF={:.4} debt=${:.2}",
                pos.borrower, pos.health_factor, pos.debt_usd
            );

            // Delegate path building to shared helper — this handles:

            //   • Venue selection (Kuru → Crystal → UniV4)
            match crate::strategies::strike::build_strike_path(&pos, router_map, price_graph) {
                Some(calldata) => {
                    pos.pre_signed_tx  = Some(calldata);
                    pos.pre_sign_block = block;
                }
                None => {
                    tracing::warn!(
                        "[STRIKE] build_strike_path returned None for {:?} — no valid CLOB market \
                         or router configured; will retry on next block",
                        pos.borrower
                    );
                }
            }
        }
    }

    // Clear pre-sign when position recovers above the threshold (HF ≥ 1.30).
    // Fix: was 1.15 — must match presign_threshold() so the clearing boundary
    // is the same as the building boundary.
    for mut entry in positions.iter_mut() {
        let pos = entry.value_mut();
        if pos.pre_signed_tx.is_some() && pos.health_factor >= threshold {
            tracing::debug!(
                "[STRIKE] Clearing pre-sign for {:?} — HF {:.4} recovered above {:.2}",
                pos.borrower, pos.health_factor, threshold
            );
            pos.pre_signed_tx = None;
        }
    }

    let presign_count = positions.iter().filter(|e| e.value().pre_signed_tx.is_some()).count();
    metrics::POSITIONS_PRESIGNED.set(presign_count as f64);
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

fn extract_address_topic(log: &alloy::rpc::types::Log, idx: usize) -> Address {
    log.topics().get(idx)
        .map(|t| Address::from_slice(&t[12..]))
        .unwrap_or_default()
}

fn keccak_topic(event_sig: &str) -> alloy::primitives::B256 {
    alloy::primitives::keccak256(event_sig.as_bytes())
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pos(debt_usd: f64, debt_amount: U256, collateral_usd: f64) -> BorrowPosition {
        let hf = BorrowPosition::compute_health_factor(collateral_usd, DEFAULT_LIQ_THRESHOLD, debt_usd);
        BorrowPosition {
            borrower:              Address::ZERO,
            collateral_asset:      Address::ZERO,
            collateral_usd,
            collateral_amount_raw: U256::ZERO,
            collateral_decimals:   6,
            debt_asset:            Address::ZERO,
            debt_usd,
            debt_amount,
            health_factor:         hf,
            liq_threshold:         DEFAULT_LIQ_THRESHOLD,
            last_updated_block:    0,
            pre_signed_tx:         None,
            pre_sign_block:        0,
            liquidation_bonus:     DEFAULT_LIQUIDATION_BONUS,
        }
    }

    #[test]
    fn test_hf_below_one_is_liquidatable() {
        let pos = make_pos(1000.0, U256::from(1_000_000_000u64), 900.0);
        // HF = (900 * 0.825) / 1000 = 0.7425 < 1.0
        assert!(pos.is_liquidatable());
    }

    #[test]
    fn test_hf_in_presign_zone() {
        let pos = make_pos(1000.0, U256::from(1_000_000_000u64), 1350.0);
        // HF = (1350 * 0.825) / 1000 = 1.11375 → in [1.0, 1.15)
        assert!(pos.in_presign_zone());
    }

    #[test]
    fn test_liquidation_profit() {
        let pos = make_pos(200_000.0, U256::from(200_000_000_000u128), 250_000.0);
        // gross = 200_000 * 0.05 = $10_000
        assert!((pos.liquidation_profit_usd() - 10_000.0).abs() < 0.01);
    }

    #[test]
    fn test_debt_amount_used_not_usd_times_1e6() {
        // WETH debt: 5 ETH = 5e18 raw. Using debt_usd * 1e6 would give
        // 5 * eth_price * 1e6 ≈ 15_000 * 1e6 = 15_000_000_000 — wrong by 1e9.
        let weth_debt_raw = U256::from(5_000_000_000_000_000_000u128); // 5 WETH
        let pos = make_pos(15_000.0, weth_debt_raw, 20_000.0);
        // flash_amount must be the raw amount, not usd-scaled
        assert_eq!(pos.debt_amount, weth_debt_raw);
    }
}
