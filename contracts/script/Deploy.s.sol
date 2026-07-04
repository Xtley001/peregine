// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import "forge-std/Script.sol";
import "../src/PeregrineExecutor.sol";
import "../src/PeregrineTimelock.sol";

/**
 * @notice Deployment sequence (Finding #4):
 *   1. Deploy PeregrineTimelock with a temporary executor placeholder (address(1)).
 *   2. Deploy PeregrineExecutor passing the real timelock address.
 *   3. The timelock's EXECUTOR_CONTRACT is immutable — a second timelock must be
 *      deployed if the executor is ever upgraded. Document this in RUNBOOK.md.
 *
 * Usage:
 *   forge script script/Deploy.s.sol --rpc-url $RPC_URL --broadcast
 *
 * Required env vars: MORPHO_VAULT, NEVERLAND_POOL, UNISWAP_V4_PM,
 *                    PROFIT_WALLET, OPERATOR_WALLET
 */
contract Deploy is Script {
    function run() external {
        address morpho       = vm.envAddress("MORPHO_VAULT");
        address neverland    = vm.envAddress("NEVERLAND_POOL");
        address uniV4        = vm.envAddress("UNISWAP_V4_PM");
        address profitWallet = vm.envAddress("PROFIT_WALLET");
        address operator     = vm.envAddress("OPERATOR_WALLET");

        vm.startBroadcast();

        // Step 1: Deploy the timelock.
        // PeregrineTimelock requires a non-zero EXECUTOR_CONTRACT in its constructor.
        // We use address(1) as a placeholder and deploy the real executor immediately
        // after. The timelock's EXECUTOR_CONTRACT is immutable, so if the executor is
        // later upgraded, a fresh timelock must be deployed and the executor redeployed
        // pointing at it. Document this constraint in RUNBOOK.md.
        PeregrineTimelock timelock = new PeregrineTimelock(operator, address(1));
        console.log("PeregrineTimelock deployed at:", address(timelock));

        // Step 2: Deploy the executor with the timelock address.
        // PeregrineExecutor stores TIMELOCK_ADDRESS as an immutable and checks it in
        // unpause() — resuming after an emergency pause always requires the 24h queue.
        PeregrineExecutor executor = new PeregrineExecutor(
            morpho,
            neverland,
            uniV4,
            profitWallet,
            operator,
            address(timelock)
        );
        console.log("PeregrineExecutor deployed at:", address(executor));

        vm.stopBroadcast();

        // Sanity checks — revert the broadcast if any address is wrong.
        require(address(timelock) != address(0), "Timelock deploy failed");
        require(address(executor) != address(0), "Executor deploy failed");
        require(executor.TIMELOCK_ADDRESS() == address(timelock), "Timelock address mismatch");

        console.log("---");
        console.log("Next steps:");
        console.log("  1. Set PEREGRINE_EXECUTOR=", address(executor), "in your .env");
        console.log("  2. Fund strategy wallets with MON for gas (min 1 MON each)");
        console.log("  3. Verify contracts on Monad explorer");
    }
}
