// src/main.rs — Peregrine MEV System v1.0
// Four strategies. Flash loans only. Zero capital at rest.
// Strategies: DIVE · MOLT · STRIKE · PULSE

// Modules live in the library crate (src/lib.rs); the binary consumes them so
// the integration tests can link against the same code (Finding #C4).
use peregrine::{
    config, indexers, metrics, monitor, price_graph, simulation, sizing,
    strategies, submit, types, venue_router,
};

use alloy::{
    primitives::Address,
    providers::{Provider, ProviderBuilder, WsConnect},
    signers::local::PrivateKeySigner,
};
use config::Config;
use dashmap::DashMap;
use eyre::Result;
use monitor::{AlertSystem, GasBudget, SubmissionTracker, WinRateTracker};
use price_graph::new_price_graph;
use simulation::SimEngine;
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::time::Instant;
use submit::{AccessListCache, DailyPnl, check_and_adjust_flash_liquidity, create_receipt_poller, execute_opportunity};
use types::{ArbOpportunity, AlertSeverity, FlashSource, Strategy};
use venue_router::VenueRouterMap;

const STALE_BLOCK_THRESHOLD_S: u64 = 2;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_env("LOG_LEVEL")
                .add_directive("peregrine=info".parse()?),
        )
        .json()
        .init();

    tracing::info!("╔══════════════════════════════════════════════╗");
    tracing::info!("║   PEREGRINE v1.0 — Maximum Extraction        ║");
    tracing::info!("║   Monad MEV — Flash Loans Only               ║");
    tracing::info!("║   Strategies: DIVE · MOLT · STRIKE · PULSE   ║");
    tracing::info!("╚══════════════════════════════════════════════╝");

    let cfg = Config::from_env()?;
    cfg.validate()?; // fail-fast: assert all required addresses non-zero (Finding #17)
    cfg.log_summary();

    // ── Connect to Monad node ─────────────────────────────────────────────────
    let provider = connect_node(&cfg).await?;
    let provider = Arc::new(provider);

    let start_block = provider.get_block_number().await?;
    tracing::info!("Connected to Monad at block {}", start_block);

    // ── Venue router map — loaded once from Config ────────────────────────────
    let router_map = Arc::new(VenueRouterMap::from_config(&cfg));

    // ── Shared MON price (updated by Pyth watcher each block) ────────────────
    // Fetch a live MON/USD price from Pyth REST API at startup.
    // Falls back to the configured initial price if the fetch fails.
    let mon_price_initial = {
        let initial = cfg.mon_price_usd_initial;
        // Try Pyth hermes REST API for MON/USD — replace feed ID once known
        if let Some(ref feed_hex) = cfg.pyth_feed_mon_usd {
            let url = format!(
                "https://hermes.pyth.network/v2/updates/price/latest?ids[]={}&encoding=json",
                feed_hex
            );
            match reqwest::get(&url).await {
                Ok(resp) if resp.status().is_success() => {
                    match resp.json::<serde_json::Value>().await {
                        Ok(json) => {
                            let price = json["parsed"]
                                .get(0)
                                .and_then(|p| p["price"]["price"].as_str())
                                .and_then(|s| s.parse::<f64>().ok())
                                .map(|p| {
                                    let exp = json["parsed"][0]["price"]["expo"]
                                        .as_i64().unwrap_or(-8);
                                    p * 10f64.powi(exp as i32)
                                })
                                .unwrap_or(initial);
                            tracing::info!("[STARTUP] MON price from Pyth REST: ${:.4}", price);
                            price
                        }
                        Err(e) => { tracing::warn!("[STARTUP] Pyth price parse failed: {} — using ${}", e, initial); initial }
                    }
                }
                _ => { tracing::warn!("[STARTUP] Pyth price fetch failed — using MON_PRICE_USD=${}", initial); initial }
            }
        } else {
            tracing::warn!("[STARTUP] PYTH_FEED_MON_USD not set — using MON_PRICE_USD=${}", initial);
            initial
        }
    };
    let mon_price_atomic = Arc::new(AtomicU64::new(
        // Store as raw bits for atomic f64 sharing with the Pyth watcher.
        f64::to_bits(mon_price_initial)
    ));

    // ── Shared state ──────────────────────────────────────────────────────────
    let graph     = new_price_graph();
    let positions = Arc::new(DashMap::<Address, types::BorrowPosition>::new());
    let lst_states = Arc::new(DashMap::<Address, types::LstState>::new());

    // Bootstrap STRIKE with historical Borrow/Supply events so it's not blind
    // to positions created before bot startup. Set NEVERLAND_DEPLOY_BLOCK in .env
    // to skip genesis scan — scanning from block 0 takes hours.
    if cfg.neverland_pool != alloy::primitives::Address::ZERO {
        let deploy_block: u64 = std::env::var("NEVERLAND_DEPLOY_BLOCK")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0); // 0 is safe but slow — set NEVERLAND_DEPLOY_BLOCK in .env
        if deploy_block == 0 {
            tracing::warn!(
                "[BOOTSTRAP] NEVERLAND_DEPLOY_BLOCK not set — scanning from genesis. \
                 This can take hours. Set NEVERLAND_DEPLOY_BLOCK=<block> in .env to skip."
            );
        }
        match indexers::lending::bootstrap_existing_positions(
            provider.as_ref(), &positions, cfg.neverland_pool, deploy_block, start_block,
        ).await {
            Ok(n) => tracing::info!("[BOOTSTRAP] Loaded {} existing borrow positions", n),
            Err(e) => tracing::warn!("[BOOTSTRAP] Historical scan failed: {} — STRIKE starting cold", e),
        }
    }

    let current_block = Arc::new(AtomicU64::new(start_block));

    // ── Strategy signers (one per strategy — NEVER share nonces) ─────────────
    let dive_signer:   Arc<PrivateKeySigner> = Arc::new(cfg.dive_private_key.parse()?);
    let molt_signer:   Arc<PrivateKeySigner> = Arc::new(cfg.molt_private_key.parse()?);
    let strike_signer: Arc<PrivateKeySigner> = Arc::new(cfg.strike_private_key.parse()?);
    let pulse_signer:  Arc<PrivateKeySigner> = Arc::new(cfg.pulse_private_key.parse()?);

    // ── Nonce caches — initialized from chain, incremented locally (0ms) ─────
    let dive_nonce   = Arc::new(AtomicU64::new(
        provider.get_transaction_count(dive_signer.address()).await?));
    let molt_nonce   = Arc::new(AtomicU64::new(
        provider.get_transaction_count(molt_signer.address()).await?));
    let strike_nonce = Arc::new(AtomicU64::new(
        provider.get_transaction_count(strike_signer.address()).await?));
    let pulse_nonce  = Arc::new(AtomicU64::new(
        provider.get_transaction_count(pulse_signer.address()).await?));

    tracing::info!("Nonces — DIVE:{} MOLT:{} STRIKE:{} PULSE:{}",
        dive_nonce.load(Ordering::Relaxed), molt_nonce.load(Ordering::Relaxed),
        strike_nonce.load(Ordering::Relaxed), pulse_nonce.load(Ordering::Relaxed));

    // Stuck-nonce recovery: poll every 30 blocks (~15s) and resync the local
    // AtomicU64 nonce when it has drifted more than 2 ahead of the chain nonce.
    // Prevents a dropped tx from silently blocking all subsequent submissions.
    {
        let provider_n  = provider.clone();
        let dive_addr   = dive_signer.address();
        let molt_addr   = molt_signer.address();
        let strike_addr = strike_signer.address();
        let pulse_addr  = pulse_signer.address();
        let dive_n      = dive_nonce.clone();
        let molt_n      = molt_nonce.clone();
        let strike_n    = strike_nonce.clone();
        let pulse_n     = pulse_nonce.clone();

        tokio::spawn(async move {
            let mut interval = tokio::time::interval(
                std::time::Duration::from_secs(15) // ~30 blocks at 0.5s
            );
            loop {
                interval.tick().await;
                let pairs = [
                    (dive_addr,   &dive_n),
                    (molt_addr,   &molt_n),
                    (strike_addr, &strike_n),
                    (pulse_addr,  &pulse_n),
                ];
                for (addr, nonce_cell) in &pairs {
                    match provider_n.get_transaction_count(*addr).await {
                        Ok(chain_nonce) => {
                            let local = nonce_cell.load(Ordering::Acquire);
                            if local > chain_nonce + 2 {
                                tracing::warn!(
                                    "[NONCE-RECOVERY] {:?} local={} chain={} — resyncing",
                                    addr, local, chain_nonce
                                );
                                // SeqCst: nonce correctness is more important than throughput
                                // here; this path is not in the hot loop (runs every 15s).
                                nonce_cell.store(chain_nonce, Ordering::SeqCst);
                            }
                        }
                        Err(e) => tracing::debug!("[NONCE-RECOVERY] RPC failed: {}", e),
                    }
                }
            }
        });
    }


    // ── REVM simulation engine ────────────────────────────────────────────────
    let sim_engine = Arc::new(SimEngine::new(provider.clone()));

    // ── Access list cache ─────────────────────────────────────────────────────
    let access_list_cache = Arc::new(AccessListCache::new());

    // ── Monitor infrastructure ────────────────────────────────────────────────
    let alerts = Arc::new(AlertSystem::new_with_telegram(
        cfg.telegram_bot_token.clone(),
        cfg.telegram_chat_id.clone(),
    ));

    // ── Per-strategy gas budgets ──────────────────────────────────────────────
    let mut gas_budgets: HashMap<Strategy, GasBudget> = [
        Strategy::Dive, Strategy::Molt, Strategy::Strike, Strategy::Pulse,
    ].iter().map(|s| {
        let limit = s.gas_budget_from_config(&cfg);
        (*s, GasBudget::new_with_limit(*s, limit))
    }).collect();

    // ── Per-strategy win rate trackers ────────────────────────────────────────
    let mut win_trackers: HashMap<Strategy, WinRateTracker> = [
        Strategy::Dive, Strategy::Molt, Strategy::Strike, Strategy::Pulse,
    ].iter().map(|s| (*s, WinRateTracker::default())).collect();

    let mut submission_tracker = SubmissionTracker::default();
    // Halt flag set by the receipt poller when sim/receipt profit ratio drifts below 0.70.
    let halt_flag = Arc::new(AtomicBool::new(false));

    // ReceiptPoller: profit is credited only when the on-chain receipt confirms status=1.
    // Tracks sim/receipt ratio and halts via halt_flag if REVM diverges from chain state.
    let daily_pnl_arc = Arc::new(tokio::sync::Mutex::new(DailyPnl::default()));
    let (pending_tx_sender, receipt_poller) = create_receipt_poller(
        provider.clone(),
        halt_flag.clone(),
    );
    tokio::spawn(receipt_poller.run(daily_pnl_arc.clone(), mon_price_atomic.clone()));

    // ── PULSE oracle backrun channel ──────────────────────────────────────────
    // Buffer sized for burst market moves — a sharp Pyth update can emit many opportunities.
    let (pulse_tx, mut pulse_rx) = tokio::sync::mpsc::channel::<ArbOpportunity>(1000);

    // ── Provider failover channel ─────────────────────────────────────────────
    let (provider_tx, mut provider_rx) = tokio::sync::watch::channel(false);

    // ── Spawn background tasks ────────────────────────────────────────────────
    tokio::spawn(metrics::serve_metrics(cfg.metrics_port));

    tokio::spawn(monitor::monitor_node_health(
        cfg.monad_ws_url.clone(),
        cfg.monad_backup_ws.clone(),
        provider.clone(),
        alerts.clone(),
        provider_tx,
    ));

    // Neverland lending indexer (STRIKE)
    {
        let rm = router_map.clone();
        tokio::spawn(indexers::lending::subscribe_neverland(
            provider.clone(),
            positions.clone(),
            cfg.neverland_pool,
            strike_signer.clone(),
            cfg.peregrine_executor,
            rm,
            graph.clone(), // Finding #C3: STRIKE pre-sign needs the price graph for CLOB market_id lookup
        ));
    }

    // Pyth mempool watcher with PULSE oracle backrun integration
    {
        // Load Pyth feed IDs from config (PYTH_FEED_MON_USD, ETH, BTC).
        let feed_registry = strategies::pulse::PythFeedRegistry::from_config(&cfg);
        let token_addrs   = strategies::pulse::TokenAddresses {
            usdc: cfg.usdc,
            weth: cfg.weth,
            mon:  cfg.mon,
            wbtc: cfg.wbtc,
        };
        // Finding #H2: wire the collateral→feed map so STRIKE can recompute health
        // factors from a Pyth price update in the mempool (before block inclusion).
        // Without this the price-aware liquidation branch was dead and STRIKE only
        // reacted to stored HF from lending events.
        {
            let mut feed_entries: Vec<(alloy::primitives::B256, Address)> = Vec::new();
            if feed_registry.eth_usd != alloy::primitives::B256::ZERO && cfg.weth != Address::ZERO {
                feed_entries.push((feed_registry.eth_usd, cfg.weth));
            }
            if feed_registry.mon_usd != alloy::primitives::B256::ZERO && cfg.mon != Address::ZERO {
                feed_entries.push((feed_registry.mon_usd, cfg.mon));
            }
            if feed_registry.btc_usd != alloy::primitives::B256::ZERO && cfg.wbtc != Address::ZERO {
                feed_entries.push((feed_registry.btc_usd, cfg.wbtc));
            }
            if feed_registry.usdc_usd != alloy::primitives::B256::ZERO && cfg.usdc != Address::ZERO {
                feed_entries.push((feed_registry.usdc_usd, cfg.usdc));
            }
            tracing::info!("[PYTH] Collateral feed map wired for {} assets", feed_entries.len());
            indexers::pyth::init_collateral_feed_map(feed_entries);
        }

        let rm         = router_map.clone();
        let mon_atomic = mon_price_atomic.clone();
        tokio::spawn(indexers::pyth::watch_pyth_mempool_with_pulse(
            provider.clone(),
            positions.clone(),
            cfg.pyth_contract,
            graph.clone(),
            feed_registry,
            token_addrs,
            pulse_tx,
            current_block.clone(),
            cfg.min_profit_usd,
            rm,
            mon_atomic,
            cfg.pulse_max_flash_usd, // PROF-06: PULSE per-strategy flash ceiling
        ));
    }

    // Initialise 6-decimal token cache (USDC, USDT, and any SIX_DECIMAL_TOKENS).
    sizing::init_decimals_cache(cfg.six_decimal_tokens.clone());

    // Subscribe to LST price events (shMON, sMON, gMON) for MOLT strategy.
    tokio::spawn(indexers::lst::subscribe_lst_prices(
        provider.clone(),
        lst_states.clone(),
        graph.clone(),
        vec![
            (cfg.shmon, "shMON".to_string(), false, cfg.shmon_dex_pool, cfg.shmon_staking),
            (cfg.smon,  "sMON".to_string(),  false, cfg.smon_dex_pool,  cfg.smon_staking),
            (cfg.gmon,  "gMON".to_string(),  false, cfg.gmon_dex_pool,  cfg.gmon_staking),
        ],
        mon_price_atomic.clone(),
    ));

    // Subscribe to CLOB depth events for DIVE/PULSE price graph.
    let kuru_depth_cache = Arc::new(DashMap::new());
    tokio::spawn(indexers::kuru::subscribe_kuru(
        provider.clone(), graph.clone(), cfg.kuru_market_factory,
        kuru_depth_cache,
        cfg.kuru_markets.clone(),
    ));

    let crystal_depth_cache = Arc::new(DashMap::new());
    tokio::spawn(indexers::crystal::subscribe_crystal(
        provider.clone(), graph.clone(), cfg.crystal_factory,
        crystal_depth_cache,
        cfg.crystal_markets.clone(),
    ));

    let monday_depth_cache = Arc::new(DashMap::new());
    tokio::spawn(indexers::monday_trade::subscribe_monday_trade(
        provider.clone(), graph.clone(), cfg.monday_trade_factory,
        monday_depth_cache,
        cfg.monday_markets.clone(),
    ));

    // Uniswap V4: pre-warm pool cache from historical Initialize events before
    // subscribing to live Swap events (ensures we know fee tiers from block 0).
    let pool_cache = {
        // Set PEREGRINE_DEPLOY_BLOCK in .env to skip scanning from genesis.
        let deploy_block: u64 = std::env::var("PEREGRINE_DEPLOY_BLOCK")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if deploy_block == 0 {
            tracing::warn!("[POOL_CACHE] PEREGRINE_DEPLOY_BLOCK not set — scanning from genesis (slow).");
        }
        match indexers::uniswap_v4::init_pool_cache(
            provider.as_ref(), cfg.uniswap_v4_pm, deploy_block
        ).await {
            Ok(cache) => cache,
            Err(e) => {
                tracing::warn!("V4 pool cache init failed ({}); starting empty", e);
                Arc::new(DashMap::new())
            }
        }
    };
    tokio::spawn(indexers::uniswap_v4::subscribe_uniswap_v4(
        provider.clone(), graph.clone(), cfg.uniswap_v4_pm, pool_cache,
    ));

    // ── Static monitored pairs ────────────────────────────────────────────────
    let static_pairs = Arc::new(strategies::dive::build_monitored_pairs(
        cfg.usdc, cfg.usdt, cfg.weth, cfg.mon,
    ));

    let min_profit    = cfg.min_profit_usd;
    let executor_addr = cfg.peregrine_executor;
    let morpho_vault  = cfg.morpho_vault;
    let min_liq_usd   = cfg.min_pool_liquidity_usd;
    let mon_addr      = cfg.mon;

    // ── Main block loop ───────────────────────────────────────────────────────
    // Rolling 10-block base fee history — median used as fallback when header parse fails.
    let mut base_fee_history: Vec<u64> = Vec::with_capacity(10);
    let mut block_stream    = provider.subscribe_blocks().await?;
    let mut last_block_time = Instant::now();

    while let Some(block_header) = futures::StreamExt::next(&mut block_stream).await {
        let t_block   = Instant::now();
        let block_num = block_header.number;

        // Provider failover: reconnect to backup WS when the health monitor signals.
        if provider_rx.has_changed().unwrap_or(false) {
            let _ = provider_rx.borrow_and_update();
            tracing::warn!("[FAILOVER] Provider switch signalled — attempting backup reconnect");

            let reconnect_url = cfg.monad_backup_ws
                .as_deref()
                .unwrap_or(cfg.monad_ws_url.as_str());

            match alloy::providers::ProviderBuilder::new()
                .on_ws(alloy::transports::ws::WsConnect::new(reconnect_url))
                .await
            {
                Ok(new_provider) => {
                    match new_provider.subscribe_blocks().await {
                        Ok(new_stream) => {
                            block_stream = new_stream;
                            tracing::info!("[FAILOVER] Reconnected to {}", reconnect_url);
                        }
                        Err(e) => tracing::error!("[FAILOVER] Stream subscribe failed: {}", e),
                    }
                }
                Err(e) => tracing::error!("[FAILOVER] Reconnect to {} failed: {}", reconnect_url, e),
            }
        }

        current_block.store(block_num, Ordering::Relaxed);
        metrics::BLOCKS_PROCESSED.inc();

        // Phantom-profit halt: receipt poller sets this when REVM and chain diverge.
        if halt_flag.load(Ordering::Acquire) {
            tracing::error!(
                "[HALT] Phantom-profit halt active at block {} — sim/receipt divergence detected. \
                 Check REVM state sync before resuming.",
                block_num
            );
            continue;
        }

        let lag_ms = last_block_time.elapsed().as_millis() as f64;
        metrics::BLOCK_LAG.set(lag_ms);
        if lag_ms > (STALE_BLOCK_THRESHOLD_S * 1000) as f64 {
            tracing::warn!("Block lag: {:.0}ms — check node connection", lag_ms);
        }
        last_block_time = t_block;

        // Extract base fee from block header (wei → gwei).
        // Maintain 10-block median as fallback when header parse fails.
        let parsed_fee = block_header.base_fee_per_gas
            .map(|f| f.to::<u64>().saturating_div(1_000_000_000));
        base_fee_history.push(parsed_fee.unwrap_or(0));
        if base_fee_history.len() > 10 { base_fee_history.remove(0); }
        let base_fee_gwei: u64 = parsed_fee.unwrap_or_else(|| {
            let mut sorted: Vec<u64> = base_fee_history.iter().filter(|&&v| v > 0).copied().collect();
            sorted.sort_unstable();
            if sorted.is_empty() { 1 } else { sorted[sorted.len() / 2] }
        });

        // Read live MON price — must use from_bits() to match the to_bits() write in the Pyth watcher.
        let mon_price = f64::from_bits(mon_price_atomic.load(Ordering::Acquire));

        // Reset daily gas budgets if day rolled over
        for budget in gas_budgets.values_mut() { budget.maybe_reset(); }

        // Check alert thresholds
        monitor::check_alert_thresholds(&win_trackers, &gas_budgets, &daily_pnl_arc, &alerts).await;

        // Prune stale edges every 300 blocks (~2.5 min on Monad).
        if block_num % 300 == 0 {
            price_graph::prune_stale_edges(&graph, block_num, 300);
            tracing::debug!("[GRAPH] Stale edge pruning complete at block {}", block_num);
        }

        // PnL log every 3600 blocks (~30 min).
        if block_num % 3600 == 0 {
            daily_pnl_arc.lock().await.log_summary();
        }

        // Strategy stats + landing rate every 100 blocks (~50 sec)
        if block_num % 100 == 0 {
            submission_tracker.log_summary();
            // Export landing rate gauge (Finding #12)
            metrics::LANDING_RATE.set(submission_tracker.inclusion_rate());
            if submission_tracker.is_degraded() {
                alerts.send(
                    AlertSeverity::Critical,
                    format!("Bundle landing rate degraded: {:.1}% over {} submissions",
                        submission_tracker.inclusion_rate() * 100.0, submission_tracker.submissions),
                    None,
                ).await;
            }
            // Poll wallet balances and export to Prometheus (Finding #12)
            let balances = futures::future::join_all([
                dive_signer.address(), molt_signer.address(),
                strike_signer.address(), pulse_signer.address(),
            ].iter().map(|addr| provider.get_balance(*addr))).await;
            let min_balance = balances.iter()
                .filter_map(|r| r.as_ref().ok())
                .map(|b| b.to::<u128>() as f64 / 1e18)
                .fold(f64::MAX, f64::min);
            if min_balance < f64::MAX {
                metrics::WALLET_MON_BALANCE.set(min_balance);
                if min_balance < 0.2 {
                    alerts.send(
                        AlertSeverity::Critical,
                        format!("Hot wallet balance critical: {:.4} MON below 0.2 MON threshold", min_balance),
                        None,
                    ).await;
                }
            }
        }

        // ── Dynamic pair discovery (merged with static pairs each block) ──────
        let g  = graph.clone();
        let p  = positions.clone();
        let ls = lst_states.clone();
        let mp = static_pairs.clone();
        let rm = router_map.clone();

        let dynamic_pairs = strategies::dive::discover_pairs_from_graph(&graph, block_num, min_liq_usd);

        // Per-strategy flash ceilings — sourced from Config (Finding #1/#3)
        let dive_max_flash   = cfg.dive_max_flash_usd;
        let molt_max_flash   = cfg.molt_max_flash_usd;

        // ── Strategy scans (parallel, in-memory) ──────────────────────────────
        let (dive_opps, molt_opps, strike_opps) = tokio::join!(
            tokio::task::spawn_blocking({
                let g = g.clone(); let mp = mp.clone(); let rm = rm.clone();
                let dynamic = dynamic_pairs;
                move || {
                    let mut pairs: Vec<strategies::dive::AssetPair> = Vec::new();
                    // Merge static + dynamic pairs (deduplicate by token pair)
                    let mut seen = std::collections::HashSet::new();
                    for p in mp.iter() {
                        let key = (p.token_in, p.token_out);
                        if seen.insert(key) {
                            pairs.push(strategies::dive::AssetPair {
                                token_in: p.token_in, token_out: p.token_out, name: p.name,
                            });
                        }
                    }
                    for p in dynamic {
                        let key = (p.token_in, p.token_out);
                        if seen.insert(key) { pairs.push(p); }
                    }
                    strategies::dive::scan_dive(&g, block_num, min_profit, &pairs, &rm, dive_max_flash, base_fee_gwei, cfg.min_priority_fee_gwei, mon_price)
                }
            }),
            tokio::task::spawn_blocking({
                let g = g.clone(); let ls = ls.clone(); let rm = rm.clone();
                move || strategies::molt::scan_molt(
                    &ls, &g, block_num, min_profit, mon_price, &rm, molt_max_flash, base_fee_gwei, mon_addr)
            }),
            tokio::task::spawn_blocking({
                let p = p.clone();
                // STRIKE requires base_fee_gwei, priority_fee_gwei, and mon_price_usd
                // for accurate gas cost estimation (Finding #2).
                // Finding #M8: STRIKE uses its own higher floor (MIN_LIQUIDATION_PROFIT_USD),
                // never below the global MIN_PROFIT_USD.
                let strike_min_profit = cfg.min_liquidation_profit_usd.max(min_profit);
                move || strategies::strike::scan_strike(
                    &p, block_num, strike_min_profit,
                    base_fee_gwei, cfg.min_priority_fee_gwei, mon_price)
            }),
        );

        let mut all_opps: Vec<ArbOpportunity> = [
            dive_opps.unwrap_or_default(),
            molt_opps.unwrap_or_default(),
            strike_opps.unwrap_or_default(),
        ].concat();

        // Drain PULSE channel (populated by Pyth mempool watcher)
        while let Ok(pulse_opp) = pulse_rx.try_recv() {
            all_opps.push(pulse_opp);
        }

        if all_opps.is_empty() { continue; }

        // Remove opportunities below the gas cost threshold.
        all_opps.retain(|o| !o.below_gas_threshold());
        if all_opps.is_empty() { continue; }

        // Sort by absolute net profit descending.
        all_opps.sort_by(|a, b| b.rank_score().partial_cmp(&a.rank_score()).unwrap_or(std::cmp::Ordering::Equal));

        tracing::info!(
            "Block {} | {} opps detected | top net=${:.2}",
            block_num, all_opps.len(), all_opps[0].estimated_net_usd
        );

        // Simulate all (parallel REVM forks)
        // Pass the EOA wallet (not the contract) as tx.caller in REVM.
        let passing = sim_engine.simulate_all(&all_opps, executor_addr, dive_signer.address(), block_num).await;

        let pipeline_ms = t_block.elapsed().as_secs_f64() * 1000.0;
        metrics::PIPELINE_LATENCY.observe(pipeline_ms);

        tracing::info!(
            "Block {} | {}/{} passed sim | pipeline={:.1}ms",
            block_num, passing.len(), all_opps.len(), pipeline_ms
        );

        if passing.is_empty() { continue; }

        // ── Execute passing opportunities ──────────────────────────────────────
        for (idx, sim_result) in &passing {
            let opp = &all_opps[*idx];

            if let Some(tracker) = win_trackers.get(&opp.strategy) {
                if tracker.is_critical_revert_rate() {
                    tracing::warn!("[SKIP] {} — revert rate {:.0}% exceeds 30% threshold",
                        opp.strategy, tracker.revert_rate() * 100.0);
                    continue;
                }
            }

            if let Some(b) = gas_budgets.get(&opp.strategy) {
                if !b.can_fire(opp.estimated_gas_usd) {
                    tracing::warn!("[BUDGET] {} — daily gas limit reached (${:.2}/{:.2}), skipping",
                        opp.strategy, b.spent_today_usd, b.daily_limit_usd);
                    continue;
                }
            }

            metrics::OPPS_FIRED.inc();
            metrics::record_strategy_fired(&opp.strategy);

            let (signer, nonce_cell) = match opp.strategy {
                Strategy::Dive   => (dive_signer.clone(),   dive_nonce.clone()),
                Strategy::Molt   => (molt_signer.clone(),   molt_nonce.clone()),
                Strategy::Strike => (strike_signer.clone(), strike_nonce.clone()),
                Strategy::Pulse  => (pulse_signer.clone(),  pulse_nonce.clone()),
            };

            // Check flash liquidity: Morpho (0 bps) first, Neverland (5 bps) fallback.
            let flash_token    = opp.path.first().map(|(t, _, _)| *t).unwrap_or(cfg.usdc);
            let flash_decimals = opp.flash_token_decimals;
            let flash_result = check_and_adjust_flash_liquidity(
                opp, provider.as_ref(), morpho_vault, cfg.neverland_pool,
                flash_token, flash_decimals, min_profit,
            ).await;
            let (adjusted_flash_usd, flash_source) = match flash_result {
                Some(v) => v,
                None => {
                    tracing::warn!("[SKIP] {} — flash liquidity insufficient on both Morpho and Neverland", opp.strategy);
                    continue;
                }
            };
            if flash_source == FlashSource::Neverland {
                tracing::info!("[FLASH] {} routing via Neverland (Morpho below 10% floor)", opp.strategy);
            }

            // Morpho downsized the loan — rebuild calldata with the adjusted flash amount.
            let final_opp;
            let opp = if (adjusted_flash_usd - opp.flash_size_usd).abs() > 0.01 {
                tracing::info!(
                    "[MORPHO] Rebuilding calldata for downsized flash ${:.0} → ${:.0}",
                    opp.flash_size_usd, adjusted_flash_usd
                );
                final_opp = venue_router::rebuild_calldata_with_flash(
                    opp, adjusted_flash_usd, flash_decimals
                );
                &final_opp
            } else {
                opp
            };

            let t_submit = Instant::now();
            let record = execute_opportunity(
                opp, sim_result, provider.as_ref(), signer.as_ref(),
                // Submit and hand off to receipt poller for profit confirmation.
                executor_addr, block_num, t_block,
                Some(access_list_cache.as_ref()), &nonce_cell,
                base_fee_gwei, mon_price,
                cfg.priority_fee_fraction_for(opp.strategy), // Finding #M2: per-strategy bid
                cfg.min_priority_fee_gwei,
                cfg.max_priority_fee_gwei,
                cfg.chain_id,
                &pending_tx_sender,
            ).await;

            submission_tracker.record(record.success, t_submit.elapsed().as_secs_f64() * 1000.0);

            if let Some(b) = gas_budgets.get_mut(&opp.strategy) {
                b.record_spend(opp.estimated_gas_usd);
            }

            if let Some(tracker) = win_trackers.get_mut(&opp.strategy) {
                tracker.record_fired();
                if record.success { tracker.record_won(); } else { tracker.record_reverted(); }
            }

            tracing::info!(
                "[RESULT] {} | success={} | net=${:.2} | hash={:?}",
                record.strategy, record.success, record.net_profit_usd, record.tx_hash
            );
        }
    }

    tracing::error!("Block stream ended — node disconnected");
    Ok(())
}

// ─── Three-Tier Node Connection ───────────────────────────────────────────────

async fn connect_node(cfg: &Config) -> Result<impl Provider> {
    if let Some(ref ipc_path) = cfg.monad_ipc_path {
        if std::path::Path::new(ipc_path).exists() {
            tracing::info!("[NODE] Connecting via IPC: {}", ipc_path);
            match ProviderBuilder::new()
                .on_ipc(alloy::providers::IpcConnect::new(ipc_path.clone()))
                .await
            {
                Ok(provider) => {
                    match provider.get_block_number().await {
                        Ok(block) => {
                            tracing::info!("[NODE] IPC connected at block {}", block);
                            return Ok(provider);
                        }
                        Err(e) => tracing::warn!("[NODE] IPC unresponsive: {} — falling back", e),
                    }
                }
                Err(e) => tracing::warn!("[NODE] IPC failed: {} — falling back", e),
            }
        }
    }

    tracing::info!("[NODE] Connecting via WebSocket: {}", cfg.monad_ws_url);
    match ProviderBuilder::new().on_ws(WsConnect::new(cfg.monad_ws_url.clone())).await {
        Ok(provider) => {
            match provider.get_block_number().await {
                Ok(block) => { tracing::info!("[NODE] WS connected at block {}", block); return Ok(provider); }
                Err(e)    => tracing::warn!("[NODE] Primary WS unresponsive: {} — trying backup", e),
            }
        }
        Err(e) => tracing::warn!("[NODE] Primary WS failed: {} — trying backup", e),
    }

    if let Some(ref backup) = cfg.monad_backup_ws {
        tracing::warn!("[NODE] Connecting to backup WS: {}", backup);
        let provider = ProviderBuilder::new()
            .on_ws(WsConnect::new(backup.clone())).await
            .map_err(|e| eyre::eyre!("Backup WS also failed: {}", e))?;
        let block = provider.get_block_number().await
            .map_err(|e| eyre::eyre!("Backup WS unresponsive: {}", e))?;
        tracing::info!("[NODE] Backup WS connected at block {}", block);
        metrics::NODE_SWITCHOVERS.inc();
        return Ok(provider);
    }

    eyre::bail!(
        "All node connection tiers failed.\n\
         Tier 1 (IPC):    MONAD_IPC_PATH={:?}\n\
         Tier 2 (WS):     MONAD_WS_URL={}\n\
         Tier 3 (Backup): MONAD_BACKUP_WS={:?}",
        cfg.monad_ipc_path, cfg.monad_ws_url, cfg.monad_backup_ws
    )
}
