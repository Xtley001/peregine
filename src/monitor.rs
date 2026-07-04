// src/monitor.rs — Node health monitoring, alert system, gas budget, win rate tracker

use crate::{
    metrics,
    submit::DailyPnl,
    types::{Alert, AlertSeverity, Strategy},
};
use alloy::providers::{Provider, ProviderBuilder, WsConnect};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const GAS_DRAIN_ALERT_USD: f64 = 10.0;

// ─── Gas Budget ───────────────────────────────────────────────────────────────

pub struct GasBudget {
    pub strategy:        Strategy,
    pub daily_limit_usd: f64,
    pub spent_today_usd: f64,
    pub reset_at:        Instant,
}

impl GasBudget {
    pub fn new_with_limit(strategy: Strategy, daily_limit_usd: f64) -> Self {
        GasBudget { daily_limit_usd, strategy, spent_today_usd: 0.0,
            reset_at: Instant::now() + Duration::from_secs(86_400) }
    }

    pub fn can_fire(&self, estimated_gas_usd: f64) -> bool {
        self.spent_today_usd + estimated_gas_usd < self.daily_limit_usd
    }

    pub fn record_spend(&mut self, gas_usd: f64) {
        self.spent_today_usd += gas_usd;
        metrics::GAS_SPENT_USD.inc_by(gas_usd);
    }

    pub fn maybe_reset(&mut self) {
        if Instant::now() > self.reset_at {
            tracing::info!("[BUDGET] {} reset: spent=${:.2} today", self.strategy, self.spent_today_usd);
            self.spent_today_usd = 0.0;
            self.reset_at = Instant::now() + Duration::from_secs(86_400);
        }
    }
}

// ─── Win Rate Tracker ─────────────────────────────────────────────────────────

#[derive(Default)]
pub struct WinRateTracker {
    pub fired:    u64,
    pub won:      u64,
    pub reverted: u64,
}

impl WinRateTracker {
    pub fn record_fired(&mut self)    { self.fired    += 1; }
    pub fn record_won(&mut self)      { self.won      += 1; }
    pub fn record_reverted(&mut self) { self.reverted += 1; }
    pub fn win_rate(&self) -> f64    { if self.fired == 0 { 0.0 } else { self.won as f64 / self.fired as f64 } }
    pub fn revert_rate(&self) -> f64 { if self.fired == 0 { 0.0 } else { self.reverted as f64 / self.fired as f64 } }
    /// Alert threshold: 20% revert rate. Fires a warning but does not pause the strategy.
    pub fn is_high_revert_rate(&self) -> bool { self.fired >= 5 && self.revert_rate() > 0.20 }
    /// Kill threshold: 30% revert rate. Used in the block loop to skip further execution.
    pub fn is_critical_revert_rate(&self) -> bool { self.fired >= 5 && self.revert_rate() > 0.30 }
}

// ─── Alert System ─────────────────────────────────────────────────────────────

pub struct AlertSystem {
    recent_alerts:     Arc<Mutex<Vec<Alert>>>,
    max_alerts:        usize,
    telegram_bot_token: Option<String>,
    telegram_chat_id:   Option<String>,
}

impl AlertSystem {
    pub fn new() -> Self {
        AlertSystem {
            recent_alerts:      Arc::new(Mutex::new(Vec::with_capacity(100))),
            max_alerts:         100,
            telegram_bot_token: None,
            telegram_chat_id:   None,
        }
    }

    /// Construct with Telegram credentials from Config.
    pub fn new_with_telegram(bot_token: Option<String>, chat_id: Option<String>) -> Self {
        AlertSystem {
            recent_alerts:      Arc::new(Mutex::new(Vec::with_capacity(100))),
            max_alerts:         100,
            telegram_bot_token: bot_token,
            telegram_chat_id:   chat_id,
        }
    }

    pub async fn send(&self, severity: AlertSeverity, message: String, strategy: Option<Strategy>) {
        let alert = Alert { severity: severity.clone(), message: message.clone(), timestamp: unix_now(), strategy };
        match severity {
            AlertSeverity::Critical => tracing::error!("[ALERT CRITICAL] {}", message),
            AlertSeverity::Warning  => tracing::warn!("[ALERT WARNING] {}",  message),
            AlertSeverity::Info     => tracing::info!("[ALERT INFO] {}",     message),
        }
        {
            let mut alerts = self.recent_alerts.lock().await;
            alerts.push(alert);
            if alerts.len() > self.max_alerts { alerts.remove(0); }
        }
        // Telegram out-of-band delivery for Critical and Warning alerts (Finding #11).
        // Fire-and-forget (spawned) so Telegram network latency never blocks the block loop.
        if matches!(severity, AlertSeverity::Critical | AlertSeverity::Warning) {
            if let (Some(token), Some(chat_id)) = (
                self.telegram_bot_token.clone(),
                self.telegram_chat_id.clone(),
            ) {
                let severity_str = match severity {
                    AlertSeverity::Critical => "🔴 CRITICAL",
                    AlertSeverity::Warning  => "🟡 WARNING",
                    AlertSeverity::Info     => "ℹ️ INFO",
                };
                let text = format!("[PEREGRINE] {} — {}", severity_str, message);
                tokio::spawn(async move {
                    let url = format!(
                        "https://api.telegram.org/bot{}/sendMessage",
                        token
                    );
                    let body = serde_json::json!({
                        "chat_id": chat_id,
                        "text":    text,
                        "parse_mode": "HTML"
                    });
                    match reqwest::Client::new().post(&url).json(&body).send().await {
                        Ok(resp) if resp.status().is_success() =>
                            tracing::debug!("[TELEGRAM] Alert delivered"),
                        Ok(resp) =>
                            tracing::warn!("[TELEGRAM] Delivery failed: HTTP {}", resp.status()),
                        Err(e) =>
                            tracing::warn!("[TELEGRAM] Network error: {}", e),
                    }
                });
            }
        }
    }

    pub async fn recent(&self) -> Vec<Alert> { self.recent_alerts.lock().await.clone() }
}

// ─── Node Health Monitor with Provider Failover via watch channel ─────────────

pub async fn monitor_node_health(
    primary_url:  String,
    backup_url:   Option<String>,
    provider:     Arc<impl Provider + Clone + 'static>,
    alerts:       Arc<AlertSystem>,
    provider_tx:  tokio::sync::watch::Sender<bool>, // signals main loop to reconnect
) {
    let mut consecutive_failures: u32 = 0;
    // 2 consecutive failures (~10s) before signalling failover: avoids false positives
    // while keeping the window small enough to catch real outages within ~20 blocks.
    const FAILURE_THRESHOLD: u32 = 2;

    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;

        match provider.get_block_number().await {
            Ok(block) => {
                if consecutive_failures > 0 {
                    tracing::info!("Node recovered at block {}", block);
                    consecutive_failures = 0;
                }
            }
            Err(e) => {
                consecutive_failures += 1;
                tracing::warn!("Node health check failed ({}/{}): {}", consecutive_failures, FAILURE_THRESHOLD, e);

                if consecutive_failures >= FAILURE_THRESHOLD {
                    metrics::NODE_SWITCHOVERS.inc();
                    alerts.send(
                        AlertSeverity::Critical,
                        format!("Primary node down after {} failures: {}", consecutive_failures, e),
                        None,
                    ).await;

                    if let Some(ref backup) = backup_url {
                        tracing::warn!("Attempting backup connection: {}", backup);
                        match ProviderBuilder::new().on_ws(WsConnect::new(backup.clone())).await {
                            Ok(_) => {
                                tracing::info!("Backup node connected: {}", backup);
                                alerts.send(AlertSeverity::Info,
                                    format!("Switched to backup node: {}", backup), None).await;
                                // Signal main loop to reconnect its block stream
                                let _ = provider_tx.send(true);
                            }
                            Err(be) => tracing::error!("Backup connection also failed: {}", be),
                        }
                    } else {
                        tracing::error!("No backup URL configured — manual intervention required");
                    }

                    consecutive_failures = 0;
                }
            }
        }
        let _ = primary_url.as_str(); // suppress unused warning
    }
}

// ─── Alert Thresholds ─────────────────────────────────────────────────────────

pub async fn check_alert_thresholds(
    win_rates:   &HashMap<Strategy, WinRateTracker>,
    gas_budgets: &HashMap<Strategy, GasBudget>,
    daily_pnl:   &Arc<Mutex<DailyPnl>>,
    alerts:      &Arc<AlertSystem>,
) {
    let pnl = daily_pnl.lock().await;
    for (strategy, budget) in gas_budgets {
        let today_profit = pnl.by_strategy.get(strategy).copied().unwrap_or(0.0);
        if budget.spent_today_usd > GAS_DRAIN_ALERT_USD && today_profit == 0.0 {
            alerts.send(
                AlertSeverity::Critical,
                format!("{}: Gas drain — ${:.2} spent, $0 profit today. Kill switch recommended.",
                    strategy, budget.spent_today_usd),
                Some(*strategy),
            ).await;
        }
    }

    for (strategy, tracker) in win_rates {
        if tracker.is_high_revert_rate() {
            alerts.send(
                AlertSeverity::Warning,
                format!("{}: Revert rate {:.1}% over {} txs — price model may be stale.",
                    strategy, tracker.revert_rate() * 100.0, tracker.fired),
                Some(*strategy),
            ).await;
        }
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()
}

// ─── Submission Tracker ───────────────────────────────────────────────────────

#[derive(Default)]
pub struct SubmissionTracker {
    pub submissions: u64,
    pub inclusions:  u64,
    pub total_ms:    f64,
    pub recent_ms:   std::collections::VecDeque<f64>,
}

impl SubmissionTracker {
    pub fn record(&mut self, included: bool, latency_ms: f64) {
        self.submissions += 1;
        if included {
            self.inclusions += 1;
            self.total_ms   += latency_ms;
            self.recent_ms.push_back(latency_ms);
            if self.recent_ms.len() > 100 { self.recent_ms.pop_front(); }
        }
    }

    pub fn p50_ms(&self) -> f64 {
        if self.recent_ms.is_empty() { return 0.0; }
        let mut sorted: Vec<f64> = self.recent_ms.iter().copied().collect();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        sorted[sorted.len() / 2]
    }

    pub fn avg_ms(&self) -> f64 { if self.inclusions == 0 { 0.0 } else { self.total_ms / self.inclusions as f64 } }
    pub fn inclusion_rate(&self) -> f64 { if self.submissions == 0 { 0.0 } else { self.inclusions as f64 / self.submissions as f64 } }
    /// Degraded when inclusion rate < 15% over 20+ submissions.
    pub fn is_degraded(&self) -> bool { self.submissions >= 20 && self.inclusion_rate() < 0.15 }

    pub fn log_summary(&self) {
        tracing::info!("[SUBMIT] landing={:.1}% | p50={:.1}ms | avg={:.1}ms | total={}/{}",
            self.inclusion_rate() * 100.0, self.p50_ms(), self.avg_ms(),
            self.inclusions, self.submissions);
    }
}
