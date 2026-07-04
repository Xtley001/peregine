#!/usr/bin/env bash
# pre_start_check.sh — Peregrine v1.0 pre-flight validation
# Called by systemd ExecStartPre before the main binary is launched.
# Any non-zero exit prevents the service from starting.
set -euo pipefail

LOGPFX="[PRE-START]"

echo "$LOGPFX Starting pre-flight checks..."

# ── 1. Required env vars ────────────────────────────────────────────────────
REQUIRED_VARS=(
    MONAD_WS_URL
    PEREGRINE_EXECUTOR
    MORPHO_VAULT
    NEVERLAND_POOL
    PROFIT_WALLET
    OPERATOR_WALLET
    CHAIN_ID
    DIVE_PRIVATE_KEY
    MOLT_PRIVATE_KEY
    STRIKE_PRIVATE_KEY
    PULSE_PRIVATE_KEY
    WBTC
)
for var in "${REQUIRED_VARS[@]}"; do
    if [[ -z "${!var:-}" ]]; then
        echo "$LOGPFX FATAL: Required env var '$var' is not set" >&2
        exit 1
    fi
done
echo "$LOGPFX Required env vars OK"

# ── 2. Private key format check (must not be raw hex placeholder) ───────────
for key_var in DIVE_PRIVATE_KEY MOLT_PRIVATE_KEY STRIKE_PRIVATE_KEY PULSE_PRIVATE_KEY; do
    val="${!key_var}"
    if [[ "$val" == "0x..." ]] || [[ "$val" == "0x" ]]; then
        echo "$LOGPFX FATAL: $key_var is a placeholder — set a real value" >&2
        exit 1
    fi
done
echo "$LOGPFX Private key format OK"

# ── 3. Ping WebSocket RPC endpoint ─────────────────────────────────────────
WS_HOST=$(echo "$MONAD_WS_URL" | sed 's|wss\?://||' | cut -d':' -f1 | cut -d'/' -f1)
WS_PORT=$(echo "$MONAD_WS_URL" | sed 's|wss\?://||' | cut -d':' -f2 | cut -d'/' -f1)
WS_PORT="${WS_PORT:-443}"

if ! timeout 5 bash -c "echo > /dev/tcp/$WS_HOST/$WS_PORT" 2>/dev/null; then
    echo "$LOGPFX FATAL: Cannot reach RPC at $WS_HOST:$WS_PORT" >&2
    exit 1
fi
echo "$LOGPFX RPC connectivity OK ($WS_HOST:$WS_PORT)"

# ── 4. Assert IPC socket if configured ─────────────────────────────────────
if [[ -n "${MONAD_IPC_PATH:-}" ]]; then
    if [[ ! -S "$MONAD_IPC_PATH" ]]; then
        echo "$LOGPFX FATAL: IPC socket not found at $MONAD_IPC_PATH" >&2
        exit 1
    fi
    echo "$LOGPFX IPC socket OK ($MONAD_IPC_PATH)"
fi

# ── 5. Disk space guard (need at least 500MB free for logs) ────────────────
FREE_KB=$(df /opt/peregrine --output=avail | tail -1)
if [[ "$FREE_KB" -lt 512000 ]]; then
    echo "$LOGPFX WARN: Low disk space (${FREE_KB}KB free) — log rotation may fail"
fi

echo "$LOGPFX All pre-flight checks passed — starting Peregrine"
exit 0
