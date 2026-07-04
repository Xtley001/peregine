#!/usr/bin/env bash
# Unpause after emergency stop.
# Usage: OPERATOR_PRIVATE_KEY=0x... PEREGRINE_EXECUTOR=0x... MONAD_WS_URL=wss://... ./scripts/unpause.sh
set -euo pipefail

if [[ -z "${OPERATOR_PRIVATE_KEY:-}" ]]; then
  echo "ERROR: OPERATOR_PRIVATE_KEY not set"
  exit 1
fi

EXECUTOR="${PEREGRINE_EXECUTOR:?PEREGRINE_EXECUTOR not set}"
RPC="${MONAD_WS_URL:?MONAD_WS_URL not set}"

echo "Unpausing PeregrineExecutor at $EXECUTOR..."
cast send "$EXECUTOR" "unpause()" \
  --private-key "$OPERATOR_PRIVATE_KEY" \
  --rpc-url "$RPC"

echo "Verifying pause state..."
PAUSED=$(cast call "$EXECUTOR" "isPaused()" --rpc-url "$RPC")
echo "isPaused() = $PAUSED"

if [[ "$PAUSED" == "0x0000000000000000000000000000000000000000000000000000000000000000" ]]; then
  echo "SUCCESS: Contract is unpaused."
else
  echo "WARNING: Unpause state unexpected: $PAUSED"
  exit 1
fi
