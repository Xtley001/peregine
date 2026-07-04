# Peregrine — Operational Runbook

Operational procedures for running Peregrine on a bare-metal server co-located with a Monad
node. For architecture see [docs/ARCHITECTURE.md](./docs/ARCHITECTURE.md); for the pre-mainnet
verification steps see [docs/INTEGRATION_CHECKLIST.md](./docs/INTEGRATION_CHECKLIST.md).

---

## 1. Bare-Metal Deployment

Peregrine is built to run on the **same host as the Monad node** and talk to it over a local
IPC socket — the lowest-latency, highest-throughput transport, with no TLS or network hop.

### Node co-location and IPC

- Run the Monad node on the same box and expose its IPC socket (e.g. `/var/run/monad/monad.ipc`).
- Set `MONAD_IPC_PATH` to that socket. `connect_node` prefers IPC, then `MONAD_WS_URL`, then
  `MONAD_BACKUP_WS`. Keep a backup WS on a second host for failover.
- The pre-flight validator asserts the IPC socket exists before the service starts.

### Host tuning

| Setting | Recommendation |
|---|---|
| File descriptors | `LimitNOFILE=65536` (set in `peregrine.service`) |
| OOM protection | `OOMScoreAdjust=-100` (set in the unit) so the bot outlives transient pressure |
| CPU | Pin the node and the bot to separate physical cores; keep the bot off the node's cores |
| Clock | Run `chrony`/`ntpd` — block-lag metrics assume an accurate clock |
| Disk | Local NVMe for `target/` and logs; avoid networked/antivirus-scanned volumes |

### Install and start

```bash
sudo useradd --system --home /opt/peregrine peregrine
sudo install -o peregrine -g peregrine -m 0755 target/release/peregrine /opt/peregrine/
sudo install -o peregrine -g peregrine -m 0600 .env /opt/peregrine/.env
sudo cp -r scripts /opt/peregrine/

sudo cp peregrine.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now peregrine

systemctl status peregrine
journalctl -fu peregrine
```

Healthy startup output:
```
[NODE] IPC connected at block XXXXXX          ← IPC preferred; falls back to WS
[PYTH] Collateral feed map wired for N assets
Nonces — DIVE:N MOLT:N STRIKE:N PULSE:N
[BOOTSTRAP] Loaded N existing borrow positions
Prometheus metrics server on 127.0.0.1:9090
```

---

## 2. Emergency Stop

From any machine with `cast` and the operator key:

```bash
export OPERATOR_PRIVATE_KEY=0x...
export PEREGRINE_EXECUTOR=0x...
export MONAD_WS_URL=wss://your-node:8546

./scripts/pause.sh
```

`pause()` causes every subsequent `onFlashLoan` callback to revert immediately.
Flash loans already in flight are atomic — they complete or revert on their own.

Stop the process:
```bash
sudo systemctl stop peregrine
```

Resume:
```bash
./scripts/unpause.sh
sudo systemctl start peregrine
```

---

## 3. Health Checks

```bash
# Key metrics
curl -s localhost:9090/metrics | grep -E "profit_today|fired|reverted|block_lag|pipeline"

# What to watch:
#   peregrine_block_lag_ms             < 500ms; > 2000ms = node issue
#   peregrine_blocks_processed_total   increments every ~0.5s
#   peregrine_pipeline_latency_seconds p99 < 400ms
#   peregrine_profit_today_usd         today net profit (all strategies)
#   peregrine_dive_profit_today_usd    per-strategy breakdown
#   peregrine_opps_reverted_total      rising fast = price model stale
```

Alert thresholds:
- Block lag > 2s → node connectivity issue
- Revert rate > 20% per strategy → pause and investigate
- Sim/receipt ratio < 0.80 → REVM state drift (halt fires automatically at 0.70)
- Pipeline p99 > 400ms → check graph discovery, REVM concurrency

---

## 4. Nonce Desync Recovery

Symptom: `"nonce too low"` in logs. The bot auto-resyncs on this error.
If it persists after 2 blocks:

```bash
sudo systemctl stop peregrine

# Check on-chain nonces
cast nonce $DIVE_WALLET   --rpc-url $MONAD_WS_URL
cast nonce $MOLT_WALLET   --rpc-url $MONAD_WS_URL
cast nonce $STRIKE_WALLET --rpc-url $MONAD_WS_URL
cast nonce $PULSE_WALLET  --rpc-url $MONAD_WS_URL

# Restart reads fresh nonces from chain at startup
sudo systemctl start peregrine
```

---

## 5. Flash Loan Liquidity Issues

Symptom: `"Morpho liquidity insufficient"` — opportunities detected but not fired.

The bot uses dynamic sizing: it queries `maxFlashLoan(token)` live and downsizes
automatically. If Morpho is below 10% of the target, it falls back to Neverland (5bps fee).

If you want to add an emergency ceiling as a circuit breaker:
```bash
# In /opt/peregrine/.env — these default to unlimited
DIVE_MAX_FLASH_USD=500000
STRIKE_MAX_FLASH_USD=1000000

sudo systemctl restart peregrine
```

Remove the lines to return to fully dynamic sizing.

---

## 6. High Revert Rate

Symptom: `"High revert rate"` in logs. A strategy auto-skips when revert rate > 30%.

```bash
# Identify which strategy and what errors
journalctl -u peregrine | grep "REJECTED\|REVERTED" | tail -50
journalctl -u peregrine | grep "stale\|No live pool" | tail -20
```

Common causes and fixes:

| Cause | Fix |
|-------|-----|
| Price graph stale (indexer lost WS) | `sudo systemctl restart peregrine` |
| Router selector mismatch | Verify ABI, update `venue_router.rs`, rebuild |
| Gas price spike | Check `MAX_PRIORITY_FEE_GWEI` in `.env` |
| Morpho paused | Check Morpho protocol status; bot falls back to Neverland |
| CLOB market depth changed | Bot will resize automatically next fill event |

If unresolved after 5 minutes:
```bash
./scripts/pause.sh
```

---

## 7. Daily PnL

```bash
# Live via Prometheus
curl -s localhost:9090/metrics | grep profit_today

# Example healthy output:
# peregrine_profit_today_usd           284.70
# peregrine_dive_profit_today_usd      162.30
# peregrine_strike_profit_today_usd    98.20
# peregrine_molt_profit_today_usd      24.20
# peregrine_pulse_profit_today_usd      0.00

# Logs printed every 3600 blocks (~30 minutes)
journalctl -u peregrine | grep "\[PNL\]"
```

---

## 8. Phantom-Profit Halt

The bot halts automatically when REVM predictions diverge from on-chain results:

- **Early halt**: 3 consecutive receipts with sim/receipt < 0.50 → immediate halt
- **Rolling halt**: sim/receipt ratio < 0.70 over 20 txs → halt

When the halt flag is set:
```
[HALT] Phantom-profit halt active at block N — sim/receipt divergence detected.
```

Diagnosis:
```bash
journalctl -u peregrine | grep "RECEIPT\|PHANTOM\|HALT" | tail -30
```

Common causes:
- Sandwich attack on DIVE/PULSE paths (route via private mempool if available)
- REVM state out of sync (restart to re-fork from latest block)
- Flash loan fee changed on Morpho/Neverland

Fix: stop bot, investigate receipts, fix root cause, restart.
```bash
sudo systemctl restart peregrine
```

The halt flag clears on restart. It does NOT clear automatically.

---

## 9. Router Selector Verification (Pre-Mainnet)

Before any DIVE or PULSE transaction fires, verify CLOB selectors in `venue_router.rs`:

```bash
# Verify selector for each CLOB
cast sig "marketOrder(address,bool,uint256,uint256)"
# Expected: 0xc7debd7e

grep "MARKET_ORDER_SELECTOR" src/venue_router.rs
# Must match: [0xc7, 0xde, 0xbd, 0x7e]
```

Run the integration test to confirm end-to-end calldata is non-empty:
```bash
cargo test --test integration test_dive_calldata_not_empty
```

---

## 10. Deployment Sequence

```bash
# 1. Build
cargo build --release
cargo test --test integration
cd contracts && forge test --fuzz-runs 10000

# 2. Deploy contracts (deploys Timelock first, then Executor)
forge script script/Deploy.s.sol \
  --rpc-url $MONAD_WS_URL \
  --broadcast \
  --private-key $OPERATOR_PRIVATE_KEY

# 3. Update .env with deployed addresses
PEREGRINE_EXECUTOR=0x<from deploy output>
TIMELOCK_ADDRESS=0x<from deploy output>

# 4. Fund strategy wallets with MON for gas
cast send $DIVE_WALLET   --value 5ether --rpc-url $MONAD_WS_URL
cast send $MOLT_WALLET   --value 5ether --rpc-url $MONAD_WS_URL
cast send $STRIKE_WALLET --value 5ether --rpc-url $MONAD_WS_URL
cast send $PULSE_WALLET  --value 5ether --rpc-url $MONAD_WS_URL

# 5. Start and monitor
sudo systemctl start peregrine
journalctl -fu peregrine
```

---

## 11. Key Rotation

Each strategy has a dedicated EOA. To rotate:

1. Fund new EOA with MON for gas
2. Update the key in `.env` (`DIVE_PRIVATE_KEY`, etc.)
3. Ensure old EOA has zero pending txs (`cast nonce $OLD_ADDR`)
4. `sudo systemctl restart peregrine`

The new key is picked up at startup — nonces are read from chain.

---

## 12. Grafana Dashboard Panels

| Panel | Metric | Alert |
|-------|--------|-------|
| Profit/hour by strategy | `peregrine_*_profit_today_usd` rate | < $0 for 10 min |
| Revert rate | `opps_reverted / opps_fired` | > 20% |
| Pipeline latency p99 | `peregrine_pipeline_latency_seconds` | > 400ms |
| Block lag | `peregrine_block_lag_ms` | > 2000ms |
| Node switchovers | `peregrine_node_switchovers_total` | > 2/hour |
| Gas budget consumed | `spent_today_usd` per strategy | > 80% of limit |
