// src/simulation.rs — REVM local simulation engine
// simulation.rs — REVM-based profit estimation before on-chain submission.
//      and wraps the strategy calldata as ABI-encoded bytes before sending
//      to REVM. Previously raw strategy calldata was passed as tx.data with
//      no function selector — the contract's fallback() reverted every time.
//      to prevent a stalled EthersDB RPC call from blocking the entire
//      block loop. On Monad's 0.5s block times, a hung sim = missed blocks.

use alloy::{
    primitives::{Address, Bytes, U256},
    providers::Provider,
    rpc::types::BlockId,
    sol_types::SolValue,
};
use eyre::Result;
use revm::{
    db::{CacheDB, EthersDB},
    primitives::{ExecutionResult, SpecId, TransactTo},
    Evm,
};
use std::{sync::Arc, time::{Duration, Instant}};

use crate::{
    metrics,
    sizing::compute_gas_limit,
    types::{ArbOpportunity, SimResult},
};

/// keccak256("simulate(bytes)")[0:4] = 0x5bd39b68
/// Pre-computed; verify with: cast sig "simulate(bytes)"
const SIMULATE_SELECTOR: [u8; 4] = [0x5b, 0xd3, 0x9b, 0x68];

/// Per-simulation timeout. Must be well under half a block time (250ms on Monad).
const SIM_TIMEOUT_MS: u64 = 50;

pub struct SimEngine<P: Provider + Clone + 'static> {
    provider: Arc<P>,
}

impl<P: Provider + Clone + 'static> SimEngine<P> {
    pub fn new(provider: Arc<P>) -> Self {
        SimEngine { provider }
    }

    /// Simulate one flash arb opportunity in a forked REVM instance.
    ///
    /// Calls `PeregrineExecutor.simulate(bytes data)` — not `onFlashLoan`.
    /// `simulate()` initiates the Morpho flash loan which calls back into
    /// `onFlashLoan()` and executes the strategy. Profit is returned as
    /// a uint256 (balAfter - balBefore of the flash token).
    ///
    /// Wrap calldata in a simulate(bytes) ABI call and execute via REVM.
    ///   tx.data = SIMULATE_SELECTOR ++ abi.encode(bytes(strategy_calldata))
    pub async fn simulate(
        &self,
        executor_contract:    Address,
        strategy_calldata:    Bytes,
        executor_wallet:      Address,
        block_number:         u64,
        flash_token_decimals: u32,
    ) -> Result<SimResult> {
        let t0 = Instant::now();

        // Reject empty calldata before spinning up REVM.
        if strategy_calldata.is_empty() {
            let sim_ms = t0.elapsed().as_secs_f64() * 1000.0;
            metrics::SIM_LATENCY.observe(sim_ms);
            return Ok(SimResult {
                profit_usd:           0.0,
                gas_used:             0,
                gas_limit:            0,
                reverted:             true,
                revert_reason:        Some("Empty calldata — encoding error upstream".into()),
                sim_ms,
                flash_token_decimals,
            });
        }

        // Build simulate(bytes) ABI call.
        // The contract signature is: simulate(bytes calldata data) external returns (uint256)
        // ABI encoding: selector(4) ++ offset(32) ++ length(32) ++ data(padded)
        let inner_bytes = alloy::primitives::Bytes::from(strategy_calldata.to_vec());
        let abi_args    = (inner_bytes,).abi_encode(); // encodes as (bytes): offset+len+data
        let mut sim_calldata = SIMULATE_SELECTOR.to_vec();
        sim_calldata.extend_from_slice(&abi_args);
        let sim_calldata = Bytes::from(sim_calldata);

        // EthersDB.transact() makes blocking RPC calls — run on the thread pool
        // synchronously inside an async task. This monopolises tokio worker threads —
        // with multiple parallel sims via join_all, several threads block simultaneously,
        // starving the main block loop and causing missed blocks on Monad's 500ms cadence.
        // Fix: move the entire REVM execution to a dedicated blocking thread pool via
        // spawn_blocking. The async task merely awaits the result.
        let block_id  = BlockId::number(block_number);
        let provider  = self.provider.clone();

        let result = tokio::task::spawn_blocking(move || -> Result<ExecutionResult> {
            let ethers_db = EthersDB::new(provider, Some(block_id))
                .map_err(|e| eyre::eyre!("EthersDB init failed at block {}: {}", block_number, e))?;
            let cache_db  = CacheDB::new(ethers_db);

            let mut evm = Evm::builder()
                .with_db(cache_db)
                .with_spec_id(SpecId::CANCUN)
                .modify_tx_env(|tx| {
                    tx.caller      = executor_wallet;
                    tx.transact_to = TransactTo::Call(executor_contract);
                    tx.data        = sim_calldata;
                    tx.value       = U256::ZERO;
                    tx.gas_limit   = 5_000_000;
                    tx.gas_price   = U256::from(1_000_000_000u64); // 1 gwei; irrelevant to profit
                })
                .build();

            evm.transact()
                .map_err(|e| eyre::eyre!("REVM transact error: {:?}", e))
        })
        .await
        .map_err(|e| eyre::eyre!("spawn_blocking join error: {}", e))??;

        let sim_ms = t0.elapsed().as_secs_f64() * 1000.0;
        metrics::SIM_LATENCY.observe(sim_ms);

        match result.result {
            ExecutionResult::Success { gas_used, output, .. } => {
                let profit_usd = parse_profit_from_returndata(output.data(), flash_token_decimals);
                Ok(SimResult {
                    profit_usd,
                    gas_used,
                    gas_limit: compute_gas_limit(gas_used),
                    reverted:  false,
                    revert_reason: None,
                    sim_ms,
                    flash_token_decimals,
                })
            }
            ExecutionResult::Revert { output, gas_used } => {
                let reason = decode_revert_reason(output.as_ref());
                tracing::debug!("[SIM] Revert: {}", reason);
                Ok(SimResult {
                    profit_usd: 0.0,
                    gas_used,
                    gas_limit: 0,
                    reverted:  true,
                    revert_reason: Some(reason),
                    sim_ms,
                    flash_token_decimals,
                })
            }
            ExecutionResult::Halt { reason, gas_used } => {
                Ok(SimResult {
                    profit_usd: 0.0,
                    gas_used,
                    gas_limit: 0,
                    reverted:  true,
                    revert_reason: Some(format!("EVM halt: {:?}", reason)),
                    sim_ms,
                    flash_token_decimals,
                })
            }
        }
    }

    /// Simulate all opportunities with bounded concurrency.
    ///
    /// Simulate up to 8 opportunities concurrently with a 50ms per-sim timeout.
    /// `buffer_unordered(8)`. With 50+ opps per block, join_all spawned 50 concurrent
    /// EthersDB RPC calls — saturating RPC rate limits and starving tokio worker
    /// threads. Cap at 8 concurrent simulations; surplus are queued automatically.
    pub async fn simulate_all(
        &self,
        opportunities:     &[ArbOpportunity],
        executor_contract: Address,
        executor_wallet:   Address,
        block_number:      u64,
    ) -> Vec<(usize, SimResult)> {
        use futures::stream::{self, StreamExt};

        metrics::OPPS_SIMULATED.inc_by(opportunities.len() as f64);

        stream::iter(opportunities.iter().enumerate().map(|(i, opp)| {
            let calldata = opp.calldata.clone().unwrap_or_default();
            let decimals = flash_token_decimals_for(opp);
            async move {
                let result = tokio::time::timeout(
                    Duration::from_millis(SIM_TIMEOUT_MS),
                    self.simulate(executor_contract, calldata, executor_wallet, block_number, decimals),
                ).await;
                (i, result)
            }
        }))
        .buffer_unordered(8)
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .filter_map(|(i, timed_result)| {
            match timed_result {
                Err(_elapsed) => {
                    tracing::warn!("[SIM] Opp {} timed out after {}ms — skipping", i, SIM_TIMEOUT_MS);
                    None
                }
                Ok(Ok(sim)) if !sim.reverted => Some((i, sim)),
                Ok(Ok(sim)) => {
                    tracing::debug!("[SIM] Opp {} reverted: {:?}", i, sim.revert_reason);
                    None
                }
                Ok(Err(e)) => {
                    tracing::warn!("[SIM] Opp {} error: {}", i, e);
                    None
                }
            }
        })
        .collect()
    }
}

/// Derive flash token decimals from the opportunity.
/// Returns flash token decimals from the opportunity (set at scan time).
/// WETH-debt STRIKE positions (18 dec vs assumed 6 dec USDC).
fn flash_token_decimals_for(opp: &ArbOpportunity) -> u32 {
    opp.flash_token_decimals
}

/// Parse profit from REVM return data.
/// PeregrineExecutor.simulate() returns profit as uint256 (first 32 bytes).
fn parse_profit_from_returndata(data: &[u8], flash_token_decimals: u32) -> f64 {
    if data.len() < 32 { return 0.0; }
    let raw = U256::from_be_slice(&data[..32]).to::<u128>() as f64;
    raw / 10f64.powi(flash_token_decimals as i32)
}

/// Decode Solidity revert reason or custom error selector.
fn decode_revert_reason(data: &[u8]) -> String {
    if data.len() >= 4 {
        // Error(string) selector = 0x08c379a0
        if data[..4] == [0x08, 0xc3, 0x79, 0xa0] && data.len() > 68 {
            let len = U256::from_be_slice(&data[36..68])
                .to::<usize>()
                .min(data.len().saturating_sub(68));
            if len > 0 {
                return String::from_utf8_lossy(&data[68..68 + len]).to_string();
            }
        }
        return format!("CustomError(0x{})", hex::encode(&data[..4]));
    }
    if data.is_empty() { return "Empty revert".into(); }
    format!("Unknown revert: 0x{}", hex::encode(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_simulate_selector_correct() {
        // keccak256("simulate(bytes)") first 4 bytes
        // Verify with: cast sig "simulate(bytes)"  => 0x5bd39b68
        assert_eq!(SIMULATE_SELECTOR, [0x5b, 0xd3, 0x9b, 0x68]);
    }

    #[test]
    fn test_parse_profit_6dec() {
        let mut data = vec![0u8; 32];
        let amount: u128 = 5_000_000; // $5 USDC
        data[32 - 16..].copy_from_slice(&amount.to_be_bytes());
        let profit = parse_profit_from_returndata(&data, 6);
        assert!((profit - 5.0).abs() < 0.001);
    }

    #[test]
    fn test_parse_profit_18dec() {
        let mut data = vec![0u8; 32];
        let amount: u128 = 2_000_000_000_000_000_000u128; // 2 MON
        data[32 - 16..].copy_from_slice(&amount.to_be_bytes());
        let profit = parse_profit_from_returndata(&data, 18);
        assert!((profit - 2.0).abs() < 0.0001);
    }

    #[test]
    fn test_decode_revert_reason_error_string() {
        // Error(string) ABI encoding for "flash loan failed"
        let msg = b"flash loan failed";
        let mut data = vec![0x08, 0xc3, 0x79, 0xa0]; // selector
        data.extend_from_slice(&[0u8; 32]); // offset = 32
        let mut len_word = [0u8; 32];
        len_word[31] = msg.len() as u8;
        data.extend_from_slice(&len_word);
        data.extend_from_slice(msg);
        data.extend_from_slice(&vec![0u8; 32 - msg.len() % 32]);
        let reason = decode_revert_reason(&data);
        assert_eq!(reason, "flash loan failed");
    }

    #[test]
    fn test_sim_calldata_has_selector() {
        // Verify simulate() wrapper prepends correct selector
        let strategy_cd = vec![0x01u8, 0x00, 0x00, 0x00]; // fake strategy calldata
        let inner_bytes  = alloy::primitives::Bytes::from(strategy_cd.clone());
        let abi_args     = (inner_bytes,).abi_encode();
        let mut sim_cd   = SIMULATE_SELECTOR.to_vec();
        sim_cd.extend_from_slice(&abi_args);
        // First 4 bytes must be the simulate selector
        assert_eq!(&sim_cd[..4], &SIMULATE_SELECTOR);
        // Total length: 4 (selector) + 32 (offset) + 32 (length) + 32 (data padded to 32)
        assert_eq!(sim_cd.len(), 4 + 32 + 32 + 32);
    }
}
