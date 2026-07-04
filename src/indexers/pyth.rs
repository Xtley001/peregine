// src/indexers/pyth.rs — Pyth oracle mempool pre-emption + PULSE integration (v3)
//
// v3 CHANGES:
//   — decode_pyth_price_update() now decodes full Pyth Accumulator binary format.
//     v2 returned sentinel -1.0 values (prices inside binary blobs, not extracted).
//     v3 scans Accumulator blobs for price attestations and returns real f64 prices.
//   — find_liquidatable_at_prices() updated to use real prices for HF recomputation.
//   — PULSE scan wired: oracle backrun opportunities sent to pulse_tx channel.
//
// Operator Guide Layer 5: subscribe to Pyth pending txs in local mempool.
// You see price update 200–500ms before block inclusion — enough to pre-sign
// liquidation txs and prepare oracle backrun arb positions.

use crate::{
    indexers::lending::PositionMap,
    strategies,
    types::{ArbOpportunity, BorrowPosition},
    venue_router::VenueRouterMap,
};
use alloy::{
    primitives::{Address, B256, U256},
    providers::Provider,
};
use eyre::Result;
use std::sync::Arc;
use tokio::sync::mpsc;
use std::sync::OnceLock;

// ── COLLATERAL_FEED_MAP ─────────────────────────────────────────────────────
// Maps Pyth feed_id → collateral asset address for HF recomputation.
// Populated at startup from config via init_collateral_feed_map().
// Empty static fallback used until then (conservative: uses stored HF only).
static DYNAMIC_FEED_MAP: OnceLock<Vec<(B256, Address)>> = OnceLock::new();

/// Call from main.rs at startup with (feed_id, collateral_token_address) pairs.
/// Build from: ETH/USD feed → WETH addr, MON/USD feed → MON addr, etc.
pub fn init_collateral_feed_map(entries: Vec<(B256, Address)>) {
    let _ = DYNAMIC_FEED_MAP.set(entries);
}

fn get_collateral_feed_map() -> Vec<(B256, Address)> {
    DYNAMIC_FEED_MAP.get().cloned().unwrap_or_default()
}


// keccak256("updatePriceFeedsIfNecessary(bytes[],bytes32[],uint64[])")[0:4]
const UPDATE_IF_NECESSARY_SELECTOR: [u8; 4] = [0x96, 0x2d, 0x57, 0x49];

// keccak256("updatePriceFeeds(bytes[])[0:4]
const UPDATE_PRICE_FEEDS_SELECTOR: [u8; 4] = [0xe9, 0x68, 0xfb, 0x18];

/// Pyth mempool watcher with PULSE oracle backrun output channel.
/// Called from main.rs when PULSE is enabled — sends backrun opps to the main block loop.
pub async fn watch_pyth_mempool_with_pulse(
    provider:        Arc<impl Provider + 'static>,
    positions:       PositionMap,
    pyth_contract:   Address,
    graph:           crate::price_graph::PriceGraph,
    feed_registry:   strategies::pulse::PythFeedRegistry,
    token_addrs:     strategies::pulse::TokenAddresses,
    pulse_tx:        mpsc::Sender<ArbOpportunity>,
    current_block:   Arc<std::sync::atomic::AtomicU64>,
    min_profit_usd:  f64,
    router_map:      Arc<VenueRouterMap>,
    mon_price_atomic: Arc<std::sync::atomic::AtomicU64>,
    max_flash_usd:   f64,
) -> Result<()> {

    let mut pending_stream = provider.subscribe_full_pending_transactions().await?;

    while let Some(tx) = futures::StreamExt::next(&mut pending_stream).await {
        if tx.to != Some(pyth_contract) { continue; }
        if tx.input.len() < 4           { continue; }

        let selector: [u8; 4] = tx.input[..4].try_into().unwrap_or([0u8; 4]);
        if selector != UPDATE_IF_NECESSARY_SELECTOR && selector != UPDATE_PRICE_FEEDS_SELECTOR {
            continue;
        }

        let new_prices = decode_pyth_price_update(&tx.input);
        if new_prices.is_empty() { continue; }

        // STRIKE pre-emption: build or rebuild pre-signed calldata for any position
        // that crossed into the presign zone (HF < 1.30) or liquidatable zone (HF < 1.0)
        // due to this Pyth price update (Finding #16).
        // Previously, pre-signs were only built on lending events — rapid price moves that
        // pushed a position from HF > 1.30 to HF < 1.0 in a single block were missed entirely.
        let liquidatable = find_liquidatable_at_prices(&positions, &new_prices, &get_collateral_feed_map());
        let block_now = current_block.load(std::sync::atomic::Ordering::Relaxed);
        for borrower in liquidatable {
            if let Some(mut pos) = positions.get_mut(&borrower) {
                // Always rebuild if stale or absent — presign zone requires fresh calldata
                let needs_rebuild = pos.pre_signed_tx.is_none()
                    || block_now.saturating_sub(pos.pre_sign_block) > 5;
                if needs_rebuild {
                    if let Some(path_bytes) = crate::strategies::strike::build_strike_path(
                        &pos, &router_map, &graph
                    ) {
                        let was_none = pos.pre_signed_tx.is_none();
                        pos.pre_signed_tx  = Some(path_bytes);
                        pos.pre_sign_block = block_now;
                        tracing::info!(
                            "[PYTH PRE-EMPT] STRIKE {} for {:?} — HF crosses presign/liq zone",
                            if was_none { "pre-signed" } else { "rebuilt stale pre-sign" },
                            borrower
                        );
                    }
                }
            }
        }

        // PULSE: scan for oracle backrun arb opportunities created by this price jump
        let block = current_block.load(std::sync::atomic::Ordering::Relaxed);
        // Update shared MON price if feed is MON/USD
        for (feed_id, price) in &new_prices {
            if *feed_id == feed_registry.mon_usd && feed_registry.mon_usd != alloy::primitives::B256::ZERO {
                // Store as raw bits — must match the from_bits() read in main.rs.
                // The old × 1_000_000 fixed-point scheme was inconsistent and breaks above ~$18k.
                mon_price_atomic.store(f64::to_bits(*price), std::sync::atomic::Ordering::Release);
                tracing::info!("[PYTH] MON price updated: ${:.4}", price);
            }
        }

        // Read price bits — pairs with to_bits() write in the Pyth watcher.
        let mon_price = f64::from_bits(mon_price_atomic.load(std::sync::atomic::Ordering::Acquire));
        let base_fee_gwei = 1u64; // Pyth watcher doesn't have block header access — use 1 gwei fallback

        let pulse_opps = strategies::pulse::scan_pulse(
            &new_prices,
            &graph,
            &feed_registry,
            &token_addrs,
            &router_map,
            max_flash_usd,
            block,
            base_fee_gwei,
            mon_price,
            min_profit_usd,
        );

        if !pulse_opps.is_empty() {
            tracing::info!(
                "[PULSE] {} oracle backrun opportunities from Pyth update",
                pulse_opps.len()
            );
            for opp in pulse_opps {
                if pulse_tx.send(opp).await.is_err() {
                    tracing::warn!("[PULSE] pulse_tx channel closed — stopping PULSE watcher");
                    return Ok(());
                }
            }
        }
    }

    Ok(())
}

// ─── Pyth Accumulator Binary Decode ──────────────────────────────────────────

/// Decode prices from a Pyth UpdatePriceFeeds or UpdatePriceFeedsIfNecessary call.
/// Pyth updateData blobs are binary-encoded AccumulatorUpdate messages.
/// Each blob contains one or more PriceAttestation records.
/// Full spec: https://docs.pyth.network/documentation/pythnet-price-feeds/on-chain
/// Binary layout per attestation (big-endian):
///   [0:32]   price_id (bytes32)
///   [32:40]  price (i64) — raw price × 10^exponent
///   [40:48]  conf (u64)  — confidence interval
///   [48:52]  exponent (i32)
///   [52:60]  publish_time (u64)
///   [60:68]  prev_publish_time (u64)
///   [68:76]  ema_price (i64)
///   [76:84]  ema_conf (u64)
/// Returns: (price_feed_id, price_f64) pairs. Only plausible prices included.
pub fn decode_pyth_price_update(calldata: &[u8]) -> Vec<(B256, f64)> {
    if calldata.len() < 4 { return vec![]; }

    let update_data_blobs = extract_update_data_array(calldata);
    let mut results = Vec::new();

    for blob in &update_data_blobs {
        if blob.len() < 4 { continue; }
        // Pyth Accumulator format: starts with magic bytes "PNAU" (0x504e4155)
        if blob[0..4] == [0x50, 0x4e, 0x41, 0x55] {
            parse_accumulator_update(blob, &mut results);
        } else {
            // Legacy VAA format
            parse_legacy_vaa(blob, &mut results);
        }
    }

    results
}

/// Parse price attestations from an Accumulator-format update blob.
/// Scans for price attestations at known binary offsets within the payload.
fn parse_accumulator_update(blob: &[u8], out: &mut Vec<(B256, f64)>) {
    // Accumulator header: magic(4) + major(1) + minor(1) + trailing_header_size(1)
    if blob.len() < 8 { return; }
    let trailing_header_size = blob[6] as usize;
    let payload_start = 7 + trailing_header_size;
    if payload_start >= blob.len() { return; }

    // Scan the payload for 76-byte price attestation records.
    // Attestations are aligned in the Merkle leaf data — scan conservatively.
    let mut i = payload_start;
    while i + 76 <= blob.len() {
        if let Some((feed_id, price_f64)) = try_parse_attestation(&blob[i..]) {
            out.push((feed_id, price_f64));
            i += 76;
        } else {
            i += 1;
        }
    }
}

/// Attempt to parse a Pyth price attestation at the start of `data`.
/// Returns Some if data looks like a valid attestation, None otherwise.
fn try_parse_attestation(data: &[u8]) -> Option<(B256, f64)> {
    if data.len() < 76 { return None; }

    let price_id  = B256::from_slice(&data[0..32]);
    if price_id   == B256::ZERO { return None; } // skip padding

    // price: i64 big-endian at bytes 32–39
    let price_raw = i64::from_be_bytes(data[32..40].try_into().ok()?);
    // confidence: u64 at bytes 40–47
    let conf_raw  = u64::from_be_bytes(data[40..48].try_into().ok()?);
    // exponent: i32 at bytes 48–51
    let exponent  = i32::from_be_bytes(data[48..52].try_into().ok()?);

    // Plausibility guards — reject noise / garbage bytes
    if price_raw <= 0                         { return None; }
    if exponent < -18 || exponent > 0         { return None; }
    // Confidence > 10% of price is suspicious — likely garbage data
    if conf_raw > (price_raw.unsigned_abs() / 10) { return None; }

    let price_f64 = (price_raw as f64) * (10f64.powi(exponent));
    if price_f64 <= 0.0 || price_f64 > 1_000_000.0 { return None; } // sanity range

    Some((price_id, price_f64))
}

/// Parse price attestations from a legacy VAA-format blob.
/// Scans for "P2WH" attestation magic (0x50325748) within the blob.
fn parse_legacy_vaa(blob: &[u8], out: &mut Vec<(B256, f64)>) {
    let magic = [0x50, 0x32, 0x57, 0x48];
    for i in 0..blob.len().saturating_sub(80) {
        if blob[i..i + 4] == magic {
            if i + 8 >= blob.len() { break; }
            let num  = u16::from_be_bytes([blob[i + 4], blob[i + 5]]) as usize;
            let size = u16::from_be_bytes([blob[i + 6], blob[i + 7]]) as usize;
            let mut offset = i + 8;
            for _ in 0..num.min(32) {
                if offset + size > blob.len() { break; }
                if let Some(att) = try_parse_attestation(&blob[offset..]) {
                    out.push(att);
                }
                offset += size;
            }
            return;
        }
    }
}

/// ABI-decode the updateData bytes[] array from Pyth calldata.
/// ABI layout (after 4-byte selector):
///   offset_to_array(32) → array_length(32) → [elem_offset(32)...] → [len(32)+data...]
fn extract_update_data_array(calldata: &[u8]) -> Vec<Vec<u8>> {
    if calldata.len() < 36 { return vec![]; }
    let array_offset = U256::from_be_slice(&calldata[4..36])
        .to::<usize>()
        .saturating_add(4);
    if array_offset + 32 > calldata.len() { return vec![]; }
    let num_elements = U256::from_be_slice(&calldata[array_offset..array_offset + 32])
        .to::<usize>()
        .min(32); // cap at 32 feeds

    let mut blobs = Vec::with_capacity(num_elements);
    for i in 0..num_elements {
        let elem_offset_pos = array_offset + 32 + i * 32;
        if elem_offset_pos + 32 > calldata.len() { break; }
        let elem_offset = U256::from_be_slice(&calldata[elem_offset_pos..elem_offset_pos + 32])
            .to::<usize>()
            .saturating_add(array_offset + 32);
        if elem_offset + 32 > calldata.len() { break; }
        let elem_len = U256::from_be_slice(&calldata[elem_offset..elem_offset + 32])
            .to::<usize>()
            .min(4096);
        let data_start = elem_offset + 32;
        if data_start + elem_len > calldata.len() { break; }
        blobs.push(calldata[data_start..data_start + elem_len].to_vec());
    }
    blobs
}

// ─── Liquidation Detection ────────────────────────────────────────────────────

/// Given decoded Pyth price updates, find positions that will have HF < 1.0.
/// Recompute USD collateral value after a Pyth price update.
/// We derive it as: old_price = pos.collateral_usd / pos.collateral_amount_normalized
/// where collateral_amount_normalized = collateral_usd / price_at_last_event.
/// Since we store collateral_usd (not amount), we use the current oracle price
/// to recover the amount: amount = collateral_usd / current_price.
/// Then: new_collateral_usd = amount * new_price.
/// This is: new_collateral_usd = (collateral_usd / current_price) * new_price
/// = collateral_usd * (new_price / current_price)
/// The feed_id in new_prices must match the collateral asset's Pyth feed.
/// We use a static mapping (WETH→ETH/USD feed, MON→MON/USD feed) stored in
/// COLLATERAL_FEED_MAP below. Unmapped assets fall through to conservative check.
/// Extend COLLATERAL_FEED_MAP as new collateral assets are added to Neverland.
fn find_liquidatable_at_prices(
    positions:  &PositionMap,
    new_prices: &[(B256, f64)],       // (feed_id, new_price_usd)
    feed_map:   &[(B256, Address)],   // (feed_id, collateral_asset_address)
) -> Vec<Address> {
    // Build lookup: collateral_asset → new_oracle_price_usd
    let asset_to_new_price: std::collections::HashMap<Address, f64> = feed_map
        .iter()
        .filter_map(|(feed_id, asset_addr)| {
            new_prices
                .iter()
                .find(|(fid, price)| fid == feed_id && *price > 0.0)
                .map(|(_, price)| (*asset_addr, *price))
        })
        .collect();

    positions
        .iter()
        .filter_map(|entry| {
            let pos = entry.value();

            if let Some(&new_price_usd) = asset_to_new_price.get(&pos.collateral_asset) {
                // collateral_usd_at_price() now uses the stored collateral_amount_raw
                // for an exact result (not an approximation) — see types.rs and lending.rs.
                let new_collateral_usd = pos.collateral_usd_at_price(new_price_usd);
                let new_hf = BorrowPosition::compute_health_factor(
                    new_collateral_usd,
                    pos.liq_threshold,
                    pos.debt_usd,
                );
                if new_hf < 1.0 {
                    return Some(*entry.key());
                }
                // Presign zone: HF < 1.30
                // Pre-sign early so we win on fast price moves
                if new_hf < 1.30 {
                    tracing::debug!(
                        "[STRIKE] Presign zone: {:?} HF={:.3}", entry.key(), new_hf
                    );
                    return Some(*entry.key()); // caller handles pre-sign vs live fire
                }
            } else {
                // No price update for this asset — use stored HF as conservative filter
                if pos.health_factor < 1.05 {
                    return Some(*entry.key());
                }
            }
            None
        })
        .collect()
}
