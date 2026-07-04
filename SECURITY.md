# Security Policy

## Reporting a vulnerability

Report suspected vulnerabilities privately to the operator. Do not open a public issue for
security matters. Include a description, affected component, and a reproduction if possible.
You will receive an acknowledgement within 48 hours and a remediation timeline after triage.

## Supported versions

| Version | Supported |
|---|---|
| `1.x`   | Yes |
| `< 1.0` | No  |

## Security model

Peregrine holds no inventory: every strategy borrows and repays inside a single atomic
transaction, so the executor's balance at rest is zero. The controls below bound the damage
from a compromised key, a stale price model, or a divergent simulation.

### On-chain (`PeregrineExecutor`)

- **Lender-gated callback.** `onFlashLoan` reverts unless `caller()` is the Morpho vault or
  the Neverland pool.
- **Reentrancy guard.** EIP-1153 transient storage guards the callback.
- **Profit floor.** The callback reverts with `InsufficientProfit` unless the amount
  received covers the loan plus fee; realized profit is swept to `PROFIT_WALLET`.
- **Split admin.** `pause()` is callable by the operator or the timelock for speed;
  `unpause()` is restricted to the timelock, so resuming after an emergency stop always
  passes through the 24-hour queue. This blocks a compromised operator key from
  pause→redeploy→unpause in quick succession.
- **Operator-only sweep.** `sweep()` moves any stray balance to `PROFIT_WALLET`.
- **No native value.** `receive()` and `fallback()` revert.
- **USDT-safe approvals.** Approvals reset to zero before re-approving.

### Off-chain (bot)

- **Key isolation.** Four dedicated EOA signers, one per strategy; nonces are never shared.
  Private keys are redacted from all `Debug` output.
- **Phantom-profit halt.** The bot halts automatically when realized profit stops matching
  simulated profit — three consecutive txs below 50%, or a 20-tx mean below 70%.
- **Fail-fast config.** Required addresses and `CHAIN_ID` are validated at startup; a
  missing chain ID is a hard failure rather than a silently mis-signed transaction.
- **Local-only metrics.** The Prometheus endpoint binds to `127.0.0.1`; use an SSH tunnel
  for remote scraping so strategy performance is not exposed.

## Operational guidance

- Store `.env` with `600` permissions; never commit it (it is gitignored).
- Prefer a hardware-backed signer or an encrypted secrets store over plaintext keys on disk.
- Keep the operator and timelock keys on separate machines from the strategy signers.
- Rehearse the emergency stop (`scripts/pause.sh`) before funding wallets.

## Pre-mainnet requirement

This code has not been audited and its venue integrations are unverified against the live
Monad deployments. Do not run with real capital until every item in
[docs/INTEGRATION_CHECKLIST.md](./docs/INTEGRATION_CHECKLIST.md) is complete and an
independent review has been performed.
