// src/submit.rs — Transaction submission, receipt tracking, flash liquidity checks

use alloy::{
    network::{EthereumWallet, TransactionBuilder},
    primitives::{Bytes, TxHash, U256},
    providers::Provider,
    rpc::types::TransactionRequest,
    signers::local::PrivateKeySigner,
};
use eyre::Result;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc;

use crate::{
    metrics,
    sizing::compute_priority_fee,
    types::{ArbOpportunity, ExecutionRecord, FlashSource, SimResult, Strategy},
};

// ─── Per-Strategy Daily P&L ───────────────────────────────────────────────────

#[derive(Default)]
pub struct DailyPnl {
    pub by_strategy:   HashMap<Strategy, f64>,
    pub total_usd:     f64,
    pub day_epoch_day: u64,
    // Phantom profit tracking: halt if realized/sim ratio drifts too low.
    sim_receipts:       Vec<(f64, f64)>, // (sim_profit, realized_profit)
    // Finding #M3: count of consecutive txs whose realized profit was < 50% of the
    // simulated profit. Three in a row triggers an immediate halt.
    consecutive_phantom: u32,
}

impl DailyPnl {
    pub fn record_profit_for_strategy(&mut self, strategy: Strategy, usd: f64) {
        // Reset at UTC midnight (wall-clock, survives restarts correctly)
        let now_day = unix_now() / 86_400;
        if now_day != self.day_epoch_day {
            self.by_strategy.clear();
            self.total_usd     = 0.0;
            self.day_epoch_day = now_day;
            self.sim_receipts.clear();
        }
        *self.by_strategy.entry(strategy).or_insert(0.0) += usd;
        self.total_usd += usd;

        let today_for_strategy = *self.by_strategy.get(&strategy).unwrap_or(&0.0);
        metrics::set_strategy_profit_today(&strategy, today_for_strategy);
        metrics::PROFIT_TODAY_USD.set(self.total_usd);
    }

    /// Record a (sim_profit, realized_profit) pair and halt if REVM predictions
    /// stop matching on-chain reality ("phantom profit"). Two guards (Finding #M3):
    ///   - Early halt: 3 consecutive txs whose realized profit is < 50% of simulated.
    ///   - Rolling halt: mean realized/sim ratio < 0.70 over the last 20 txs.
    /// The ratio is realized/sim, so a shortfall (sim predicted profit that did not
    /// materialise) drives it below 1.0 — the original code compared sim/realized,
    /// which flagged the harmless over-performing case instead.
    pub fn record_sim_vs_receipt(
        &mut self,
        sim_profit:      f64,
        realized_profit: f64,
        halt_flag:       &Arc<AtomicBool>,
    ) {
        if sim_profit <= 0.0 { return; }
        let realized = realized_profit.max(0.0);
        let ratio_this = realized / sim_profit;

        // Early halt: three consecutive severe shortfalls.
        if ratio_this < 0.50 {
            self.consecutive_phantom += 1;
            if self.consecutive_phantom >= 3 {
                tracing::error!(
                    "[PHANTOM PROFIT] 3 consecutive txs with realized/sim < 0.50 (last={:.2}) — halting",
                    ratio_this
                );
                halt_flag.store(true, Ordering::SeqCst);
                return;
            }
        } else {
            self.consecutive_phantom = 0;
        }

        // Rolling window of the last 20 (sim, realized) pairs.
        self.sim_receipts.push((sim_profit, realized));
        if self.sim_receipts.len() > 20 {
            self.sim_receipts.drain(..self.sim_receipts.len() - 20);
        }
        if self.sim_receipts.len() < 20 { return; }

        let ratio: f64 = self.sim_receipts.iter()
            .map(|(s, r)| if *s > 0.0 { r / s } else { 1.0 })
            .sum::<f64>()
            / self.sim_receipts.len() as f64;

        if ratio < 0.70 {
            tracing::error!(
                "[PHANTOM PROFIT] mean realized/sim ratio {:.2} < 0.70 over {} txs — halting",
                ratio, self.sim_receipts.len()
            );
            halt_flag.store(true, Ordering::SeqCst);
        }
    }

    pub fn log_summary(&self) {
        tracing::info!("[PNL] Daily total: ${:.2}", self.total_usd);
        for (strategy, profit) in &self.by_strategy {
            tracing::info!("[PNL]   {}: ${:.2}", strategy, profit);
        }
    }
}

// ─── Receipt Poller ─────────────────────────────────────────────────────────────

/// A submitted transaction awaiting on-chain confirmation.
#[derive(Debug, Clone)]
pub struct PendingTx {
    pub tx_hash:        TxHash,
    pub strategy:       Strategy,
    pub sim_profit_usd: f64,
    pub flash_size_usd: f64,
    pub submitted_at:   u64,   // unix timestamp
    pub submitted_block: u64,
    // Finding #M1: fields needed to value the on-chain Profit event in USD.
    pub flash_token:            alloy::primitives::Address,
    /// USD price of the flash token at submit time (flash_size_usd / flash human amount).
    pub flash_token_price_usd:  f64,
}

/// Background task that polls for transaction receipts and books profit only
/// on confirmed status=1 receipts. Profit is booked from actual gasUsed ×
/// effectiveGasPrice, not from the pre-submission estimate.
pub struct ReceiptPoller<P: Provider + Clone + 'static> {
    provider:  Arc<P>,
    receiver:  mpsc::Receiver<PendingTx>,
    halt_flag: Arc<AtomicBool>,
}

impl<P: Provider + Clone + 'static> ReceiptPoller<P> {
    pub fn new(
        provider:  Arc<P>,
        receiver:  mpsc::Receiver<PendingTx>,
        halt_flag: Arc<AtomicBool>,
    ) -> Self {
        ReceiptPoller { provider, receiver, halt_flag }
    }

    /// Run the receipt polling loop. Call this in a spawned tokio task.
    /// Polls pending txs every 250ms for up to 60s (120 blocks at 0.5s each).
    pub async fn run(mut self, daily_pnl: Arc<tokio::sync::Mutex<DailyPnl>>, mon_price_usd_atomic: Arc<std::sync::atomic::AtomicU64>) {
        let mut pending: Vec<PendingTx> = Vec::new();

        loop {
            // Drain all newly submitted txs from the channel
            loop {
                match self.receiver.try_recv() {
                    Ok(ptx) => pending.push(ptx),
                    Err(_)  => break,
                }
            }

            if !pending.is_empty() {
                let mut still_pending: Vec<PendingTx> = Vec::new();

                for ptx in pending.drain(..) {
                    let age_secs = unix_now().saturating_sub(ptx.submitted_at);
                    if age_secs > 60 {
                        // 120 blocks × 0.5s/block = 60s. Timed out — assume reverted.
                        tracing::warn!(
                            "[RECEIPT] {:?} timed out after 60s (~120 blocks) — marking as failed",
                            ptx.tx_hash
                        );
                        metrics::OPPS_REVERTED.inc();
                        continue;
                    }

                    match self.provider.get_transaction_receipt(ptx.tx_hash).await {
                        Ok(Some(receipt)) => {
                            let status = receipt.status();
                            let gas_used = receipt.gas_used;
                            // effectiveGasPrice is in wei
                            let eff_gas_price = receipt.effective_gas_price;
                            let gas_cost_wei  = gas_used as u128 * eff_gas_price;
                            let mon_price_usd  = f64::from_bits(mon_price_usd_atomic.load(Ordering::Acquire));
                            let gas_cost_usd   = (gas_cost_wei as f64 / 1e18) * mon_price_usd;

                            if status {
                                // Finding #M1: value the realized on-chain Profit event instead of
                                // the simulator's estimate. The executor emits
                                //   Profit(uint8 indexed strategy, address indexed token, uint256 amount, uint256 flashSize)
                                // where `amount` (data[0..32]) is the profit paid to PROFIT_WALLET in
                                // flash-token raw units. Falls back to the sim estimate only if the
                                // event is absent (e.g. non-standard lender path).
                                let realized_gross_usd = decode_realized_profit_usd(&receipt, &ptx)
                                    .unwrap_or(ptx.sim_profit_usd);
                                let realized_from_chain = realized_gross_usd != ptx.sim_profit_usd;
                                let receipt_profit = realized_gross_usd - gas_cost_usd;
                                tracing::info!(
                                    "[RECEIPT] {:?} CONFIRMED | strategy={} | sim=${:.2} | realized_gross=${:.2}{} | gas=${:.4} | net=${:.2}",
                                    ptx.tx_hash, ptx.strategy, ptx.sim_profit_usd, realized_gross_usd,
                                    if realized_from_chain { " (on-chain)" } else { " (sim fallback)" },
                                    gas_cost_usd, receipt_profit
                                );
                                metrics::OPPS_WON.inc();
                                metrics::PROFIT_USD.add(receipt_profit.max(0.0));
                                metrics::record_actual_profit_usd(receipt_profit.max(0.0));

                                let mut pnl = daily_pnl.lock().await;
                                pnl.record_profit_for_strategy(ptx.strategy, receipt_profit.max(0.0));
                                // Phantom-profit guard now compares sim vs REALIZED profit.
                                pnl.record_sim_vs_receipt(ptx.sim_profit_usd, receipt_profit, &self.halt_flag);
                            } else {
                                // Reverted on-chain — no profit, only gas cost
                                tracing::warn!(
                                    "[RECEIPT] {:?} REVERTED on-chain | gas_cost=${:.4}",
                                    ptx.tx_hash, gas_cost_usd
                                );
                                metrics::OPPS_REVERTED.inc();
                                let mut pnl = daily_pnl.lock().await;
                                // Record negative profit (gas cost) so daily PnL is accurate
                                pnl.record_profit_for_strategy(ptx.strategy, -gas_cost_usd);
                            }
                        }
                        Ok(None) => {
                            // Not yet mined — keep polling
                            still_pending.push(ptx);
                        }
                        Err(e) => {
                            tracing::warn!("[RECEIPT] RPC error polling {:?}: {} — retrying", ptx.tx_hash, e);
                            still_pending.push(ptx);
                        }
                    }
                }

                pending = still_pending;
            }

            // Poll every ~1s (2 Monad blocks at 0.5s)
            // M-03: poll every 250ms (half a Monad block). Old 1000ms = up to 1.5s latency.
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

/// Create the receipt-poller channel. Returns (sender, poller).
/// Sender goes to execute_opportunity; poller is spawned as a background task.
pub fn create_receipt_poller<P: Provider + Clone + 'static>(
    provider:  Arc<P>,
    halt_flag: Arc<AtomicBool>,
) -> (mpsc::Sender<PendingTx>, ReceiptPoller<P>) {
    let (tx, rx) = mpsc::channel(256);
    (tx, ReceiptPoller::new(provider, rx, halt_flag))
}

// ─── submit_sync ──────────────────────────────────────────────────────────────

pub async fn submit_sync(raw_tx: Bytes, provider: &impl Provider) -> Result<TxHash> {
    let tx_hash = provider
        .raw_request::<_, TxHash>("eth_sendRawTransactionSync".into(), (raw_tx,))
        .await?;
    Ok(tx_hash)
}

// ─── execute_opportunity ──────────────────────────────────────────────────────

pub async fn execute_opportunity(
    opp:               &ArbOpportunity,
    sim:               &SimResult,
    provider:          &impl Provider,
    signer:            &PrivateKeySigner,
    executor:          alloy::primitives::Address,
    block:             u64,
    t_block:           Instant,
    access_list_cache: Option<&AccessListCache>,
    nonce_cell:        &Arc<AtomicU64>,
    base_fee_gwei:     u64,
    mon_price_usd:     f64,
    priority_fee_profit_fraction: f64,
    min_priority_fee_gwei:        u64,
    max_priority_fee_gwei:        u64,
    chain_id:          u64,
    /// Channel to the ReceiptPoller — profit booked only on confirmed receipt.
    pending_tx_sender: &mpsc::Sender<PendingTx>,
) -> ExecutionRecord {
    let t_start = Instant::now();

    let calldata = match &opp.calldata {
        Some(c) if !c.is_empty() => c.clone(),
        Some(_) => {
            return ExecutionRecord {
                strategy: opp.strategy, tx_hash: None,
                flash_size_usd: opp.flash_size_usd, net_profit_usd: 0.0,
                gas_cost_usd: opp.estimated_gas_usd, success: false,
                revert_reason: Some("Empty calldata — strategy skipped".into()),
                block, timestamp: unix_now(), sim_ms: sim.sim_ms,
                total_ms: t_start.elapsed().as_secs_f64() * 1000.0,
            };
        }
        None => {
            return ExecutionRecord {
                strategy: opp.strategy, tx_hash: None,
                flash_size_usd: opp.flash_size_usd, net_profit_usd: 0.0,
                gas_cost_usd: opp.estimated_gas_usd, success: false,
                revert_reason: Some("No calldata — encode step missing".into()),
                block, timestamp: unix_now(), sim_ms: sim.sim_ms,
                total_ms: t_start.elapsed().as_secs_f64() * 1000.0,
            };
        }
    };

    // Nonce increment: Release so the submission task sees the latest value via Acquire reads.
    let nonce = nonce_cell.fetch_add(1, Ordering::Release);

    let priority_fee = compute_priority_fee(
        opp.estimated_net_usd, sim.gas_limit,
        mon_price_usd, priority_fee_profit_fraction,
        min_priority_fee_gwei, max_priority_fee_gwei,
    );

    let max_fee_per_gas  = (base_fee_gwei + priority_fee) * 1_000_000_000;
    let max_priority_fee = priority_fee * 1_000_000_000;

    let mut tx = TransactionRequest::default()
        .with_to(executor)
        .with_input(calldata.clone())
        .with_nonce(nonce)
        .with_gas_limit(sim.gas_limit)
        .with_max_fee_per_gas(max_fee_per_gas as u128)
        .with_max_priority_fee_per_gas(max_priority_fee as u128)
        .with_chain_id(chain_id);

    if let Some(cache) = access_list_cache {
        let pair_key = format!("{:?}:{:?}", opp.strategy,
            opp.path.first().map(|(a, _, _)| *a).unwrap_or_default());
        if let Some(access_list) = cache.get_or_create(
            opp.strategy, pair_key, block, provider, tx.clone()
        ).await {
            tx = tx.with_access_list(access_list);
        }
    }

    let signed = match sign_transaction(tx, signer).await {
        Ok(s) => s,
        Err(e) => {
            let expected = nonce + 1;
            let _ = nonce_cell.compare_exchange(
                expected, nonce, Ordering::SeqCst, Ordering::Relaxed
            );
            return ExecutionRecord {
                strategy: opp.strategy, tx_hash: None,
                flash_size_usd: opp.flash_size_usd, net_profit_usd: 0.0,
                gas_cost_usd: opp.estimated_gas_usd, success: false,
                revert_reason: Some(format!("Signing error: {}", e)),
                block, timestamp: unix_now(), sim_ms: sim.sim_ms,
                total_ms: t_start.elapsed().as_secs_f64() * 1000.0,
            };
        }
    };

    let result = submit_sync(signed, provider).await;
    let total_ms = t_block.elapsed().as_secs_f64() * 1000.0;
    metrics::SUBMISSION_LATENCY.observe(total_ms);

    match result {
        Ok(tx_hash) => {
            tracing::info!(
                "[SUBMITTED] {} | {:?} | flash=${:.0} | inclusion={:.1}ms",
                opp.strategy, tx_hash, opp.flash_size_usd, total_ms
            );
            metrics::OPPS_SUBMITTED.inc();

            // Push to receipt poller — profit is credited only on status=1 confirmation.
            let sim_profit = if sim.profit_usd > 0.0 { sim.profit_usd } else { opp.estimated_net_usd };
            // Finding #M1: per-token USD price implied by the opportunity, used to value
            // the on-chain Profit event. flash_size_usd / (flash amount in human units).
            let flash_human = crate::sizing::to_human(
                opp.flash_amount.min(U256::from(u128::MAX)).to::<u128>(),
                opp.flash_token,
            );
            let flash_token_price_usd = if flash_human > 0.0 { opp.flash_size_usd / flash_human } else { 0.0 };
            let ptx = PendingTx {
                tx_hash,
                strategy:       opp.strategy,
                sim_profit_usd: sim_profit,
                flash_size_usd: opp.flash_size_usd,
                submitted_at:   unix_now(),
                submitted_block: block,
                flash_token:            opp.flash_token,
                flash_token_decimals:   opp.flash_token_decimals,
                flash_token_price_usd,
            };
            if let Err(e) = pending_tx_sender.try_send(ptx) {
                tracing::warn!("[RECEIPT] Failed to enqueue pending tx: {} — profit not tracked", e);
            }

            ExecutionRecord {
                strategy: opp.strategy, tx_hash: Some(tx_hash),
                flash_size_usd: opp.flash_size_usd,
                net_profit_usd: sim_profit, // provisional — receipt poller will update
                gas_cost_usd: opp.estimated_gas_usd, success: true,
                revert_reason: None, block, timestamp: unix_now(),
                sim_ms: sim.sim_ms, total_ms,
            }
        }
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("nonce too low") || msg.contains("nonce") {
                let wallet_addr = signer.address();
                if let Ok(chain_nonce) = provider.get_transaction_count(wallet_addr).await {
                    nonce_cell.store(chain_nonce, Ordering::Release);
                    tracing::warn!("[NONCE] Resynced nonce to {}", chain_nonce);
                }
            }
            tracing::warn!("[REJECTED] {} | {}", opp.strategy, msg);
            metrics::record_revert(&msg); // Finding: classify reverts by reason (also incs OPPS_REVERTED)
            ExecutionRecord {
                strategy: opp.strategy, tx_hash: None,
                flash_size_usd: opp.flash_size_usd, net_profit_usd: 0.0,
                gas_cost_usd: opp.estimated_gas_usd, success: false,
                revert_reason: Some(msg), block, timestamp: unix_now(),
                sim_ms: sim.sim_ms, total_ms,
            }
        }
    }
}

async fn sign_transaction(tx: TransactionRequest, signer: &PrivateKeySigner) -> Result<Bytes> {
    let wallet  = EthereumWallet::from(signer.clone());
    let signed  = tx.build(&wallet).await?;
    let encoded = signed.encoded_2718();
    Ok(Bytes::from(encoded))
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Decode the realized profit (USD) from the executor's `Profit` event in a receipt.
/// Finding #M1: books actual on-chain profit rather than the REVM estimate.
///
/// Event: `Profit(uint8 indexed strategy, address indexed token, uint256 amount, uint256 flashSize)`.
/// `amount` (data[0..32]) is the profit paid to PROFIT_WALLET in flash-token raw units.
/// Returns `None` if no Profit log is present, so the caller can fall back to the sim value.
fn decode_realized_profit_usd(
    receipt: &alloy::rpc::types::TransactionReceipt,
    ptx:     &PendingTx,
) -> Option<f64> {
    let profit_sig = alloy::primitives::keccak256("Profit(uint8,address,uint256,uint256)".as_bytes());
    for log in receipt.inner.logs() {
        if log.topics().first() == Some(&profit_sig) {
            let data = log.data().data.as_ref();
            if data.len() >= 32 {
                // Clamp to u128 before converting to human units (profit never exceeds u128).
                let amount_raw = U256::from_be_slice(&data[0..32]).min(U256::from(u128::MAX)).to::<u128>();
                let human = crate::sizing::to_human(amount_raw, ptx.flash_token);
                return Some(human * ptx.flash_token_price_usd);
            }
        }
    }
    None
}

// ─── AccessListCache ──────────────────────────────────────────────────────────

pub struct AccessListCache {
    cache: dashmap::DashMap<(Strategy, String), (alloy::rpc::types::AccessList, u64)>,
}

impl AccessListCache {
    pub fn new() -> Self {
        AccessListCache { cache: dashmap::DashMap::new() }
    }

    pub async fn get_or_create(
        &self,
        strategy:      Strategy,
        pair_key:      String,
        current_block: u64,
        provider:      &impl Provider,
        tx_request:    TransactionRequest,
    ) -> Option<alloy::rpc::types::AccessList> {
        const TTL_BLOCKS: u64 = 50;
        let key = (strategy, pair_key.clone());

        if let Some(entry) = self.cache.get(&key) {
            let cached_at = entry.1;
            if current_block.saturating_sub(cached_at) <= TTL_BLOCKS {
                return Some(entry.0.clone());
            }
        }

        match provider.create_access_list(tx_request).await {
            Ok(result) => {
                self.cache.insert(key, (result.access_list.clone(), current_block));
                Some(result.access_list)
            }
            Err(e) => {
                tracing::debug!("Access list generation failed: {}", e);
                None
            }
        }
    }
}

// ─── Flash Loan Liquidity Check ────────────────────────────────────────────────

/// Call Morpho.maxFlashLoan(token) → uint256.
/// Selector: keccak256("maxFlashLoan(address)")[0:4] = 0x613255ab
pub async fn morpho_max_flash_loan(
    provider: &impl alloy::providers::Provider,
    morpho:   alloy::primitives::Address,
    token:    alloy::primitives::Address,
) -> eyre::Result<U256> {
    use alloy::{rpc::types::TransactionRequest, sol_types::SolValue};
    use crate::venue_router::MORPHO_MAX_FLASH_LOAN_SELECTOR;

    let arg = (token,).abi_encode();
    let mut calldata = MORPHO_MAX_FLASH_LOAN_SELECTOR.to_vec();
    calldata.extend_from_slice(&arg);

    let result = provider
        .call(
            TransactionRequest::default()
                .with_to(morpho)
                .with_input(Bytes::from(calldata)),
        )
        .await?;

    if result.len() < 32 { return Ok(U256::ZERO); }
    Ok(U256::from_be_slice(&result[..32]))
}

/// Check flash loan liquidity across Morpho and, if needed, Neverland.
///
/// Returns `(adjusted_flash_usd, flash_source)` or `None` to skip.
/// Morpho (0 bps) is checked first. If Morpho has less than 10% of the
/// required amount, Neverland (5 bps) is tried before the opportunity is dropped.
pub async fn check_and_adjust_flash_liquidity(
    opp:            &ArbOpportunity,
    provider:       &impl alloy::providers::Provider,
    morpho:         alloy::primitives::Address,
    neverland:      alloy::primitives::Address,
    flash_token:    alloy::primitives::Address,
    flash_decimals: u32,
    min_profit_usd: f64,
) -> Option<(f64, FlashSource)> {
    let max_morpho = match morpho_max_flash_loan(provider, morpho, flash_token).await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("[MORPHO] maxFlashLoan call failed: {} — proceeding with Morpho optimistically", e);
            return Some((opp.flash_size_usd, FlashSource::Morpho));
        }
    };

    let flash_raw = U256::from(
        (opp.flash_size_usd * 10f64.powi(flash_decimals as i32)) as u128
    );

    if flash_raw <= max_morpho {
        return Some((opp.flash_size_usd, FlashSource::Morpho));
    }

    // Morpho has less than we need — check how much less
    let max_morpho_usd = max_morpho.to::<u128>() as f64 / 10f64.powi(flash_decimals as i32);
    tracing::warn!(
        "[MORPHO] Insufficient: need ${:.0}, have ${:.0}",
        opp.flash_size_usd, max_morpho_usd
    );

    if max_morpho_usd >= opp.flash_size_usd * 0.10 {
        // Morpho has ≥10% of target — downsize within Morpho
        let scaled_profit = opp.estimated_net_usd * (max_morpho_usd / opp.flash_size_usd);
        if scaled_profit >= min_profit_usd {
            tracing::info!("[MORPHO] Downsized to ${:.0} — est profit ${:.2}", max_morpho_usd, scaled_profit);
            return Some((max_morpho_usd, FlashSource::Morpho));
        }
        tracing::warn!("[MORPHO] Downsized profit ${:.2} below minimum — trying Neverland", scaled_profit);
    }

    // Morpho < 10% of target — try Neverland before giving up.
    // Read the live Neverland fee so we don't fire on opportunities that become
    // unprofitable if governance has raised the fee above 5 bps (Finding #15).
    tracing::info!("[NEVERLAND] Falling back to Neverland flash loan for ${:.0}", opp.flash_size_usd);
    let neverland_fee_bps = read_neverland_fee(provider, neverland).await;
    let neverland_fee_usd = opp.flash_size_usd * neverland_fee_bps;
    let neverland_profit  = opp.estimated_net_usd - neverland_fee_usd;

    if neverland_profit < min_profit_usd {
        tracing::warn!(
            "[NEVERLAND] Profit after fee ({:.1}bps) ${:.2} below minimum ${:.2} — skipping",
            neverland_fee_bps * 10_000.0, neverland_profit, min_profit_usd
        );
        return None;
    }

    // Verify Neverland actually has the liquidity (reuse same selector — Neverland is Aave V3 fork)
    match morpho_max_flash_loan(provider, neverland, flash_token).await {
        Ok(max_nl) if flash_raw <= max_nl => {
            tracing::info!("[NEVERLAND] Confirmed liquidity ${:.0} — using Neverland", opp.flash_size_usd);
            Some((opp.flash_size_usd, FlashSource::Neverland))
        }
        Ok(max_nl) => {
            let max_nl_usd = max_nl.to::<u128>() as f64 / 10f64.powi(flash_decimals as i32);
            tracing::warn!(
                "[NEVERLAND] Also insufficient: ${:.0} < ${:.0} — skipping",
                max_nl_usd, opp.flash_size_usd
            );
            None
        }
        Err(e) => {
            tracing::warn!("[NEVERLAND] maxFlashLoan call failed: {} — skipping", e);
            None
        }
    }
}

/// Read FLASHLOAN_PREMIUM_TOTAL() from the Neverland contract and return as a fraction.
/// Falls back to 5 bps (0.0005) on any error to avoid over-optimistic sizing.
/// Call this at startup and every 1000 blocks to catch governance fee changes (Finding #15).
async fn read_neverland_fee(provider: &impl alloy::providers::Provider, neverland: alloy::primitives::Address) -> f64 {
    // FLASHLOAN_PREMIUM_TOTAL() selector — keccak256("FLASHLOAN_PREMIUM_TOTAL()")[0:4]
    // Returns uint128 fee in basis points (e.g. 9 = 9bps)
    const SELECTOR: [u8; 4] = [0xbc, 0x06, 0x04, 0xa0];
    let call_req = alloy::rpc::types::TransactionRequest {
        to: Some(alloy::primitives::TxKind::Call(neverland)),
        input: alloy::rpc::types::TransactionInput::new(alloy::primitives::Bytes::from(SELECTOR.to_vec())),
        ..Default::default()
    };
    match provider.call(&call_req).await {
        Ok(result) if result.len() >= 32 => {
            let bps = alloy::primitives::U256::from_be_slice(&result[result.len()-32..]).to::<u128>() as f64;
            let fee_frac = bps / 10_000.0;
            tracing::debug!("[NEVERLAND-FEE] Live fee: {:.1}bps ({:.6})", bps, fee_frac);
            fee_frac
        }
        Ok(_) => {
            tracing::warn!("[NEVERLAND-FEE] Short response — using 5bps fallback");
            0.0005
        }
        Err(e) => {
            tracing::warn!("[NEVERLAND-FEE] RPC call failed: {} — using 5bps fallback", e);
            0.0005
        }
    }
}
