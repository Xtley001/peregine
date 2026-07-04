// src/metrics.rs — Prometheus metrics server and counters

use lazy_static::lazy_static;
use prometheus::{
    Counter, CounterVec, Gauge, Histogram, HistogramOpts, IntCounter, Opts,
    register_counter, register_counter_vec, register_gauge, register_histogram, register_int_counter,
};

lazy_static! {
    // ── Opportunity Funnel ───────────────────────────────────────────────
    pub static ref OPPS_DETECTED: Counter = register_counter!(
        "peregrine_opps_detected_total", "Total opportunities detected"
    ).unwrap();

    pub static ref OPPS_SIMULATED: Counter = register_counter!(
        "peregrine_opps_simulated_total", "Total opportunities sent to REVM"
    ).unwrap();

    pub static ref OPPS_FIRED: Counter = register_counter!(
        "peregrine_opps_fired_total", "Total transactions submitted to Monad"
    ).unwrap();

    pub static ref OPPS_WON: Counter = register_counter!(
        "peregrine_opps_won_total", "Total profitable transactions confirmed"
    ).unwrap();

    pub static ref OPPS_REVERTED: Counter = register_counter!(
        "peregrine_opps_reverted_total", "Total reverted transactions (all reasons combined)"
    ).unwrap();

    // Finding #12 — revert classification by reason label
    pub static ref OPPS_REVERTED_BY_CLASS: CounterVec = register_counter_vec!(
        Opts::new("peregrine_reverts_by_class", "Reverted transactions by revert reason"),
        &["reason"]
    ).unwrap();

    // ── Per-Strategy Fire Counters ────────────────────────────────────────
    pub static ref DIVE_FIRED:   IntCounter = register_int_counter!("peregrine_dive_fired_total",   "DIVE txs submitted").unwrap();
    pub static ref MOLT_FIRED:   IntCounter = register_int_counter!("peregrine_molt_fired_total",   "MOLT txs submitted").unwrap();
    pub static ref STRIKE_FIRED: IntCounter = register_int_counter!("peregrine_strike_fired_total", "STRIKE txs submitted").unwrap();
    pub static ref PULSE_FIRED:  IntCounter = register_int_counter!("peregrine_pulse_fired_total",  "PULSE txs submitted").unwrap();

    // ── Per-Strategy Profit Gauges ────────────────────────────────────────
    pub static ref DIVE_PROFIT_TODAY_USD:   Gauge = register_gauge!("peregrine_dive_profit_today_usd",   "DIVE net profit today USD").unwrap();
    pub static ref MOLT_PROFIT_TODAY_USD:   Gauge = register_gauge!("peregrine_molt_profit_today_usd",   "MOLT net profit today USD").unwrap();
    pub static ref STRIKE_PROFIT_TODAY_USD: Gauge = register_gauge!("peregrine_strike_profit_today_usd", "STRIKE net profit today USD").unwrap();
    pub static ref PULSE_PROFIT_TODAY_USD:  Gauge = register_gauge!("peregrine_pulse_profit_today_usd",  "PULSE net profit today USD").unwrap();

    // ── P&L Tracking ─────────────────────────────────────────────────────
    pub static ref PROFIT_USD: Gauge = register_gauge!(
        "peregrine_profit_usd_cumulative", "Cumulative net profit in USD (all time, estimated)"
    ).unwrap();

    pub static ref PROFIT_TODAY_USD: Gauge = register_gauge!(
        "peregrine_profit_today_usd", "Net profit today (UTC) — reset at midnight"
    ).unwrap();

    // Finding #12 — actual on-chain profit from confirmed receipt Profit events
    pub static ref PROFIT_USD_ACTUAL: Gauge = register_gauge!(
        "peregrine_profit_usd_actual",
        "Actual net profit in USD — derived from confirmed on-chain Profit event logs, not REVM estimate"
    ).unwrap();

    pub static ref GAS_SPENT_USD: Counter = register_counter!(
        "peregrine_gas_spent_usd_total", "Total gas spent in USD"
    ).unwrap();

    // ── Latency Histograms ────────────────────────────────────────────────
    pub static ref SIM_LATENCY: Histogram = register_histogram!(
        HistogramOpts::new("peregrine_sim_latency_ms", "REVM simulation duration in ms")
            .buckets(vec![0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 50.0])
    ).unwrap();

    pub static ref PIPELINE_LATENCY: Histogram = register_histogram!(
        HistogramOpts::new("peregrine_pipeline_latency_ms", "Block arrival to simulation-complete latency")
            .buckets(vec![5.0, 10.0, 15.0, 20.0, 25.0, 50.0, 100.0, 200.0, 500.0])
    ).unwrap();

    pub static ref SUBMISSION_LATENCY: Histogram = register_histogram!(
        HistogramOpts::new("peregrine_submission_latency_ms", "Block arrival to inclusion latency")
            .buckets(vec![5.0, 10.0, 15.0, 20.0, 25.0, 50.0, 100.0, 200.0, 500.0])
    ).unwrap();

    pub static ref BLOCK_LAG: Gauge = register_gauge!(
        "peregrine_block_lag_ms", "Milliseconds between consecutive block arrivals"
    ).unwrap();

    // ── Node Health ───────────────────────────────────────────────────────
    pub static ref BLOCKS_PROCESSED: IntCounter = register_int_counter!(
        "peregrine_blocks_processed_total", "Total blocks processed"
    ).unwrap();

    pub static ref NODE_SWITCHOVERS: IntCounter = register_int_counter!(
        "peregrine_node_switchovers_total", "Times the bot switched to backup node"
    ).unwrap();

    // ── STRIKE Specific ───────────────────────────────────────────────────
    pub static ref POSITIONS_INDEXED: Gauge = register_gauge!(
        "peregrine_positions_indexed", "Active borrow positions tracked"
    ).unwrap();

    pub static ref POSITIONS_PRESIGNED: Gauge = register_gauge!(
        "peregrine_positions_presigned", "Positions with pre-signed liquidation tx ready"
    ).unwrap();

    // ── Finding #12 — missing required metrics ────────────────────────────

    /// Bundle landing (inclusion) rate as a gauge — updated every 100 blocks.
    /// Derived from SubmissionTracker.inclusion_rate(). Alerts fire when < 0.50.
    pub static ref LANDING_RATE: Gauge = register_gauge!(
        "peregrine_landing_rate",
        "Bundle inclusion rate (0.0–1.0) over trailing submissions — updated every 100 blocks"
    ).unwrap();

    /// Hot wallet MON balance — polled every 100 blocks.
    /// Alert fires when any wallet drops below 0.2 MON.
    pub static ref WALLET_MON_BALANCE: Gauge = register_gauge!(
        "peregrine_wallet_mon_balance",
        "Lowest hot-wallet MON balance across all four strategy signers (native units)"
    ).unwrap();
}

/// Record a revert with a classified reason label (Finding #12).
/// Parses revert data string for known selectors/strings; falls back to "Unknown".
pub fn record_revert(revert_reason: &str) {
    let label = if revert_reason.contains("InsufficientProfit") { "InsufficientProfit" }
        else if revert_reason.contains("RouterCallFailed")  { "RouterCallFailed" }
        else if revert_reason.contains("SlippageExceeded")  { "SlippageExceeded" }
        else if revert_reason.contains("Paused")            { "Paused" }
        else if revert_reason.contains("FlashLoanFailed")   { "FlashLoanFailed" }
        else                                                 { "Unknown" };
    OPPS_REVERTED_BY_CLASS.with_label_values(&[label]).inc();
    OPPS_REVERTED.inc();
}

/// Credit actual on-chain profit from a confirmed Profit event log (Finding #12).
pub fn record_actual_profit_usd(usd: f64) {
    PROFIT_USD_ACTUAL.add(usd);
}

pub async fn serve_metrics(port: u16) {
    use prometheus::Encoder;
    let encoder = prometheus::TextEncoder::new();

    let app = axum::Router::new()
        .route(
            "/metrics",
            axum::routing::get(move || async move {
                let mut buf = vec![];
                encoder.encode(&prometheus::gather(), &mut buf).unwrap();
                String::from_utf8(buf).unwrap()
            }),
        )
        .route("/health", axum::routing::get(|| async { "peregrine-ok" }));

    // Finding #13 — bind to 127.0.0.1 only; use SSH tunnel for remote Prometheus scraping.
    // Binding to 0.0.0.0 exposes strategy performance data (profit, positions, wallet balance)
    // to any process that can reach the port — a potential alpha leak on cloud VMs.
    let bind_addr = format!("127.0.0.1:{}", port);
    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .expect("Failed to bind metrics port");

    tracing::info!("Prometheus metrics server on {} (localhost only — use SSH tunnel for remote scraping)", bind_addr);
    axum::serve(listener, app).await.unwrap()
}

pub fn record_strategy_fired(strategy: &crate::types::Strategy) {
    use crate::types::Strategy;
    match strategy {
        Strategy::Dive   => DIVE_FIRED.inc(),
        Strategy::Molt   => MOLT_FIRED.inc(),
        Strategy::Strike => STRIKE_FIRED.inc(),
        Strategy::Pulse  => PULSE_FIRED.inc(),
    }
}

pub fn set_strategy_profit_today(strategy: &crate::types::Strategy, usd: f64) {
    use crate::types::Strategy;
    match strategy {
        Strategy::Dive   => DIVE_PROFIT_TODAY_USD.set(usd),
        Strategy::Molt   => MOLT_PROFIT_TODAY_USD.set(usd),
        Strategy::Strike => STRIKE_PROFIT_TODAY_USD.set(usd),
        Strategy::Pulse  => PULSE_PROFIT_TODAY_USD.set(usd),
    }
}
