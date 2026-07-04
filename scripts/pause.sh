#!/usr/bin/env bash
# Emergency pause — call from any machine with cast installed.
# Usage: OPERATOR_PRIVATE_KEY=0x... PEREGRINE_EXECUTOR=0x... MONAD_WS_URL=wss://... ./scripts/pause.sh
set -euo pipefail

if [[ -z "${OPERATOR_PRIVATE_KEY:-}" ]]; then
  echo "ERROR: OPERATOR_PRIVATE_KEY not set"
  exit 1
fi

EXECUTOR="${PEREGRINE_EXECUTOR:?PEREGRINE_EXECUTOR not set}"
RPC="${MONAD_WS_URL:?MONAD_WS_URL not set}"

echo "Pausing PeregrineExecutor at $EXECUTOR..."
cast send "$EXECUTOR" "pause()" \
  --private-key "$OPERATOR_PRIVATE_KEY" \
  --rpc-url "$RPC"

echo "Verifying pause state..."
PAUSED=$(cast call "$EXECUTOR" "isPaused()" --rpc-url "$RPC")
echo "isPaused() = $PAUSED"

if [[ "$PAUSED" == "0x0000000000000000000000000000000000000000000000000000000000000001" ]]; then
  echo "SUCCESS: Contract is paused."
else
  echo "WARNING: Pause state unexpected: $PAUSED"
  exit 1
fi
