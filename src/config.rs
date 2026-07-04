// src/config.rs — Configuration loaded from environment variables

use alloy::primitives::Address;
use eyre::{eyre, Result};

// SECURITY: Debug is NOT derived — deriving it would print all four private keys to
// stdout/stderr on any {:?} format, including panic output and error chains.
// All *_private_key fields are redacted in the manual Debug impl below.
#[derive(Clone)]
pub struct Config {
    // ── Node ─────────────────────────────────────────────────────────────
    pub monad_ipc_path:  Option<String>,
    pub monad_ws_url:    String,
    pub monad_backup_ws: Option<String>,

    // ── Executor Wallets ─────────────────────────────────────────────────
    pub dive_private_key:   String,
    pub molt_private_key:   String,
    pub strike_private_key: String,
    pub pulse_private_key:  String,

    // ── Wallets (addresses only) ──────────────────────────────────────────
    pub profit_wallet:   Address,
    pub operator_wallet: Address,

    // ── Deployed Contracts ───────────────────────────────────────────────
    pub peregrine_executor: Address,

    // ── Strategy Tuning ──────────────────────────────────────────────────
    pub min_profit_usd:    f64,

    // ── Monitoring ───────────────────────────────────────────────────────
    pub metrics_port: u16,

    // ── Protocol Addresses ───────────────────────────────────────────────
    pub uniswap_v4_pm:        Address,
    pub morpho_vault:         Address,
    pub neverland_pool:       Address,
    pub pyth_contract:        Address,
    pub kuru_market_factory:  Address,
    pub crystal_factory:      Address,
    pub monday_trade_factory: Address,

    // ── Venue Router Addresses ────────────────────────────────────────────
    /// Kuru CLOB router — used by DIVE and PULSE for market order encoding
    pub kuru_router:         Address,
    /// Crystal CLOB router
    pub crystal_router:      Address,
    /// MondayTrade CLOB router
    pub monday_trade_router: Address,
    /// UniswapV4 UniversalRouter — used by DIVE and PULSE
    pub uniswap_v4_router:   Address,

    // ── MON Price Feed ────────────────────────────────────────────────────
    /// MON/USD price in USDC at startup — updated each block by Pyth watcher.
    pub mon_price_usd_initial: f64,

    // ── Flash Loan Sizing — per-strategy hard ceilings ───────────────────
    /// Hard ceiling on any single DIVE flash loan, in USD.
    pub dive_max_flash_usd:   f64,
    /// Hard ceiling on any single MOLT flash loan, in USD.
    pub molt_max_flash_usd:   f64,
    /// Hard ceiling on any single STRIKE flash loan, in USD.
    pub strike_max_flash_usd: f64,
    /// Hard ceiling on any single PULSE flash loan, in USD.
    pub pulse_max_flash_usd:  f64,

    // ── Telegram Alerting ─────────────────────────────────────────────────
    /// Telegram bot token — required for out-of-band Critical alerts.
    pub telegram_bot_token: Option<String>,
    /// Telegram chat ID (numeric) to which alerts are sent.
    pub telegram_chat_id:   Option<String>,

    // ── STRIKE Tuning ─────────────────────────────────────────────────────
    pub min_liquidation_profit_usd: f64,

    // ── Dynamic Gas Bidding ───────────────────────────────────────────────
    /// Fallback fraction when a per-strategy value is not set.
    pub priority_fee_profit_fraction: f64,
    /// Per-strategy priority-fee fractions (Finding #M2). STRIKE/PULSE are
    /// winner-take-all so bid higher; DIVE/MOLT spreads persist so bid lower.
    pub dive_priority_fee_fraction:   f64,
    pub molt_priority_fee_fraction:   f64,
    pub strike_priority_fee_fraction: f64,
    pub pulse_priority_fee_fraction:  f64,
    pub min_priority_fee_gwei:        u64,
    pub max_priority_fee_gwei:        u64,

    // ── Per-Strategy Gas Budgets ──────────────────────────────────────────
    pub dive_gas_budget_usd:   f64,
    pub molt_gas_budget_usd:   f64,
    pub strike_gas_budget_usd: f64,
    pub pulse_gas_budget_usd:  f64,

    // ── Dynamic Pair Discovery ────────────────────────────────────────────
    pub min_pool_liquidity_usd: f64,

    // ── Pyth Feed IDs ────────────────────────────────────────────────────
    pub pyth_feed_eth_usd: Option<String>,
    pub pyth_feed_mon_usd: Option<String>,
    pub pyth_feed_btc_usd: Option<String>,

    // ── Token Addresses ──────────────────────────────────────────────────
    pub usdc:  Address,
    pub usdt:  Address,
    pub weth:  Address,
    pub mon:   Address,
    pub shmon: Address,
    pub smon:  Address,
    pub gmon:  Address,

    // ── CLOB Market Lists ────────────────────────────────────────────────────
    // Each entry: (market_address, token_in, token_out)
    // Populated from KURU_MARKETS, CRYSTAL_MARKETS, MONDAY_MARKETS env vars
    // Format: "0xmarket1:0xtokenIn1:0xtokenOut1,0xmarket2:..." (comma-separated triples)
    pub kuru_markets:    Vec<(Address, Address, Address)>,
    pub crystal_markets: Vec<(Address, Address, Address)>,
    pub monday_markets:  Vec<(Address, Address, Address)>,

    // ── LST Pool Addresses ───────────────────────────────────────────────────
    // Each LST entry: (lst_token, name, instant_redeem, dex_pool, staking_contract)
    pub shmon_dex_pool:    Address,
    pub shmon_staking:     Address,
    pub smon_dex_pool:     Address,
    pub smon_staking:      Address,
    pub gmon_dex_pool:     Address,
    pub gmon_staking:      Address,

    // ── Stablecoin Decimal List ──────────────────────────────────────────────
    // Tokens with 6 decimals; everything else defaults to 18.
    // Populated from USDC, USDT addresses automatically.
    pub six_decimal_tokens: Vec<Address>,

    // ── Chain ID (submit.rs fix) ──────────────────────────────────────────
    pub chain_id: u64,

    // ── Monad-specific hardcodes that come from config ────────────────────
    pub wbtc: Address,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        dotenv::dotenv().ok();

        Ok(Config {
            monad_ipc_path:  std::env::var("MONAD_IPC_PATH").ok(),
            monad_ws_url:    require_env("MONAD_WS_URL")?,
            monad_backup_ws: std::env::var("MONAD_BACKUP_WS").ok(),

            dive_private_key:   require_env("DIVE_PRIVATE_KEY")?,
            molt_private_key:   require_env("MOLT_PRIVATE_KEY")?,
            strike_private_key: require_env("STRIKE_PRIVATE_KEY")?,
            pulse_private_key:  require_env("PULSE_PRIVATE_KEY")?,

            profit_wallet:   parse_addr("PROFIT_WALLET")?,
            operator_wallet: parse_addr("OPERATOR_WALLET")?,

            peregrine_executor: parse_addr("PEREGRINE_EXECUTOR")?,

            // $1.00 minimum — $0.50 left insufficient margin after gas on volatile pairs.
            min_profit_usd:    env_f64("MIN_PROFIT_USD", 1.50),
            metrics_port:      env_u64("METRICS_PORT", 9090) as u16,

            uniswap_v4_pm:        parse_addr("UNISWAP_V4_PM")?,
            morpho_vault:         parse_addr("MORPHO_VAULT")?,
            neverland_pool:       parse_addr("NEVERLAND_POOL")?,
            pyth_contract:        parse_addr("PYTH_CONTRACT")?,
            kuru_market_factory:  parse_addr("KURU_MARKET_FACTORY")?,
            crystal_factory:      parse_addr("CRYSTAL_FACTORY")?,
            monday_trade_factory: parse_addr("MONDAY_TRADE_FACTORY")
                .unwrap_or(Address::ZERO),

            kuru_router:         parse_addr("KURU_ROUTER")
                .unwrap_or(Address::ZERO),
            crystal_router:      parse_addr("CRYSTAL_ROUTER")
                .unwrap_or(Address::ZERO),
            monday_trade_router: parse_addr("MONDAY_TRADE_ROUTER")
                .unwrap_or(Address::ZERO),
            uniswap_v4_router:   parse_addr("UNISWAP_V4_ROUTER")
                .unwrap_or(Address::ZERO),

            mon_price_usd_initial:      env_f64("MON_PRICE_USD", 1.0),
            // Start at $10k until profitability is proven on mainnet.
            min_liquidation_profit_usd: env_f64("MIN_LIQUIDATION_PROFIT_USD", 10.0),

            // 4% Day-1 default — tune upward (8–12% on STRIKE) after first 50–100 profitable txs.
            priority_fee_profit_fraction: env_f64("PRIORITY_FEE_PROFIT_FRACTION", 0.04),
            // Per-strategy fractions (Finding #M2). Defaults match README/.env.example.
            dive_priority_fee_fraction:   env_f64("DIVE_PRIORITY_FEE_FRACTION",   0.03),
            molt_priority_fee_fraction:   env_f64("MOLT_PRIORITY_FEE_FRACTION",   0.03),
            strike_priority_fee_fraction: env_f64("STRIKE_PRIORITY_FEE_FRACTION", 0.12),
            pulse_priority_fee_fraction:  env_f64("PULSE_PRIORITY_FEE_FRACTION",  0.08),
            min_priority_fee_gwei:        env_u64("MIN_PRIORITY_FEE_GWEI", 1),
            max_priority_fee_gwei:        env_u64("MAX_PRIORITY_FEE_GWEI", 500),

            dive_gas_budget_usd:   env_f64("DIVE_GAS_BUDGET_USD",   50.0),
            molt_gas_budget_usd:   env_f64("MOLT_GAS_BUDGET_USD",   20.0),
            strike_gas_budget_usd: env_f64("STRIKE_GAS_BUDGET_USD", 40.0),
            pulse_gas_budget_usd:  env_f64("PULSE_GAS_BUDGET_USD",  30.0),

            // Low floor for new-chain discovery — pools start small on Monad mainnet.
            min_pool_liquidity_usd: env_f64("MIN_POOL_LIQUIDITY_USD", 10_000.0),

            pyth_feed_eth_usd: std::env::var("PYTH_FEED_ETH_USD").ok(),
            pyth_feed_mon_usd: std::env::var("PYTH_FEED_MON_USD").ok(),
            pyth_feed_btc_usd: std::env::var("PYTH_FEED_BTC_USD").ok(),

            usdc:  parse_addr("USDC")?,
            usdt:  parse_addr("USDT")?,
            weth:  parse_addr("WETH")?,
            mon:   parse_addr("MON")?,
            shmon: parse_addr("SHMON")?,
            smon:  parse_addr("SMON")?,
            gmon:  parse_addr("GMON")?,

            // CLOB market lists: comma-separated addr:tokenIn:tokenOut triples
            kuru_markets:    parse_market_list("KURU_MARKETS"),
            crystal_markets: parse_market_list("CRYSTAL_MARKETS"),
            monday_markets:  parse_market_list("MONDAY_MARKETS"),

            // LST pool and staking contract addresses
            shmon_dex_pool: parse_addr("SHMON_DEX_POOL").unwrap_or(Address::ZERO),
            shmon_staking:  parse_addr("SHMON_STAKING").unwrap_or(Address::ZERO),
            smon_dex_pool:  parse_addr("SMON_DEX_POOL").unwrap_or(Address::ZERO),
            smon_staking:   parse_addr("SMON_STAKING").unwrap_or(Address::ZERO),
            gmon_dex_pool:  parse_addr("GMON_DEX_POOL").unwrap_or(Address::ZERO),
            gmon_staking:   parse_addr("GMON_STAKING").unwrap_or(Address::ZERO),

            // 6-decimal token list — USDC and USDT always included
            six_decimal_tokens: {
                let mut v = Vec::new();
                if let Ok(a) = parse_addr("USDC") { v.push(a); }
                if let Ok(a) = parse_addr("USDT") { v.push(a); }
                v
            },

            // SECURITY: CHAIN_ID has no fallback — a missing value would silently sign
            // all transactions for the wrong chain, causing 100% silent mempool rejection.
            chain_id: require_env("CHAIN_ID")?.parse::<u64>()
                .map_err(|_| eyre!("CHAIN_ID must be a valid u64 integer"))?,

            // Per-strategy flash loan hard ceilings (Finding #3)
            dive_max_flash_usd:   env_f64("DIVE_MAX_FLASH_USD",   f64::MAX),
            molt_max_flash_usd:   env_f64("MOLT_MAX_FLASH_USD",   f64::MAX),
            strike_max_flash_usd: env_f64("STRIKE_MAX_FLASH_USD", f64::MAX),
            pulse_max_flash_usd:  env_f64("PULSE_MAX_FLASH_USD",  f64::MAX),

            // Telegram alerting (Finding #11)
            telegram_bot_token: std::env::var("TELEGRAM_BOT_TOKEN").ok(),
            telegram_chat_id:   std::env::var("TELEGRAM_CHAT_ID").ok(),

            wbtc: parse_addr("WBTC")?,
        })
    }

    /// Fail-fast startup validation: assert all required protocol addresses are non-zero.
    /// Call immediately after from_env() — before the block loop — so misconfiguration
    /// surfaces as a clear error rather than 100% revert rate in production (Finding #17).
    pub fn validate(&self) -> eyre::Result<()> {
        let required_non_zero: &[(&str, Address)] = &[
            ("PEREGRINE_EXECUTOR",  self.peregrine_executor),
            ("UNISWAP_V4_PM",       self.uniswap_v4_pm),
            ("MORPHO_VAULT",        self.morpho_vault),
            ("NEVERLAND_POOL",      self.neverland_pool),
            ("PYTH_CONTRACT",       self.pyth_contract),
            ("KURU_MARKET_FACTORY", self.kuru_market_factory),
            ("CRYSTAL_FACTORY",     self.crystal_factory),
            ("PROFIT_WALLET",       self.profit_wallet),
            ("OPERATOR_WALLET",     self.operator_wallet),
        ];
        for (name, addr) in required_non_zero {
            if *addr == Address::ZERO {
                return Err(eyre!("Required config address {} is zero — set it in .env before starting", name));
            }
        }
        // Warn on optional addresses that are zero (venues may not be live yet)
        let optional_warn: &[(&str, Address)] = &[
            ("KURU_ROUTER",         self.kuru_router),
            ("CRYSTAL_ROUTER",      self.crystal_router),
            ("MONDAY_TRADE_ROUTER", self.monday_trade_router),
            ("UNISWAP_V4_ROUTER",   self.uniswap_v4_router),
        ];
        for (name, addr) in optional_warn {
            if *addr == Address::ZERO {
                tracing::warn!("[CONFIG] {} is Address::ZERO — swaps through this venue will revert", name);
            }
        }
        if self.telegram_bot_token.is_none() || self.telegram_chat_id.is_none() {
            tracing::warn!("[CONFIG] TELEGRAM_BOT_TOKEN/TELEGRAM_CHAT_ID not set — alerts will log only");
        }
        Ok(())
    }

    /// Per-strategy priority-fee fraction of net profit (Finding #M2).
    pub fn priority_fee_fraction_for(&self, strategy: crate::types::Strategy) -> f64 {
        use crate::types::Strategy;
        match strategy {
            Strategy::Dive   => self.dive_priority_fee_fraction,
            Strategy::Molt   => self.molt_priority_fee_fraction,
            Strategy::Strike => self.strike_priority_fee_fraction,
            Strategy::Pulse  => self.pulse_priority_fee_fraction,
        }
    }

    pub fn log_summary(&self) {
        tracing::info!("─── Peregrine v1.0 Configuration ───────────────────");
        tracing::info!("  IPC path:          {:?}", self.monad_ipc_path);
        tracing::info!("  WS URL:            {}", self.monad_ws_url);
        tracing::info!("  Backup WS:         {:?}", self.monad_backup_ws);
        tracing::info!("  Min profit USD:    ${}", self.min_profit_usd);
        tracing::info!("  MON price (init):  ${}", self.mon_price_usd_initial);
        tracing::info!("  Metrics port:      {}", self.metrics_port);
        tracing::info!("  Executor:          {:?}", self.peregrine_executor);
        tracing::info!("  Profit wallet:     {:?}", self.profit_wallet);
        tracing::info!("  Kuru router:       {:?}", self.kuru_router);
        tracing::info!("  Crystal router:    {:?}", self.crystal_router);
        tracing::info!("  MondayTrade rtr:   {:?}", self.monday_trade_router);
        tracing::info!("  UniV4 router:      {:?}", self.uniswap_v4_router);
        tracing::info!("  Priority fee frac: {:.0}%", self.priority_fee_profit_fraction * 100.0);
        tracing::info!("  DIVE max flash:    ${}", self.dive_max_flash_usd);
        tracing::info!("  MOLT max flash:    ${}", self.molt_max_flash_usd);
        tracing::info!("  Telegram:          {}", if self.telegram_bot_token.is_some() { "configured" } else { "NOT SET" });
        tracing::info!("────────────────────────────────────────────────────");
    }
}

/// Manual Debug impl — private keys are always redacted.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("monad_ws_url",        &self.monad_ws_url)
            .field("chain_id",            &self.chain_id)
            .field("peregrine_executor",  &self.peregrine_executor)
            .field("dive_private_key",    &"[REDACTED]")
            .field("molt_private_key",    &"[REDACTED]")
            .field("strike_private_key",  &"[REDACTED]")
            .field("pulse_private_key",   &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

fn require_env(key: &str) -> eyre::Result<String> {
    std::env::var(key).map_err(|_| eyre!("Required env var {} not set", key))
}
fn parse_addr(key: &str) -> eyre::Result<Address> {
    let s = require_env(key)?;
    s.parse::<Address>().map_err(|e| eyre!("Invalid address for {}: {}", key, e))
}
pub fn env_f64(key: &str, default: f64) -> f64 {
    std::env::var(key).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}
pub fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// Parse a comma-separated list of "market:tokenIn:tokenOut" address triples.
/// Example: KURU_MARKETS=0xabc...:0xdef...:0xghi...,0x123...:0x456...:0x789...
/// Returns empty Vec if env var is absent or malformed.
fn parse_market_list(key: &str) -> Vec<(Address, Address, Address)> {
    let raw = match std::env::var(key) {
        Ok(v) if !v.is_empty() => v,
        _ => return Vec::new(),
    };
    raw.split(',')
        .filter_map(|triple| {
            let parts: Vec<&str> = triple.trim().split(':').collect();
            if parts.len() != 3 { return None; }
            let market = parts[0].parse::<Address>().ok()?;
            let ti     = parts[1].parse::<Address>().ok()?;
            let to     = parts[2].parse::<Address>().ok()?;
            Some((market, ti, to))
        })
        .collect()
}
