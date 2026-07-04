// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

interface IERC20 {
    function balanceOf(address) external view returns (uint256);
    function transfer(address to, uint256 amount) external returns (bool);
    function approve(address spender, uint256 amount) external returns (bool);
}

interface INeverland {
    function liquidationCall(
        address collateralAsset,
        address debtAsset,
        address user,
        uint256 debtToCover,
        bool    receiveAToken
    ) external;

    struct ReserveConfigurationMap { uint256 data; }
    function getReserveData(address asset) external view returns (
        ReserveConfigurationMap memory configuration,
        uint128 liquidityIndex,
        uint128 currentLiquidityRate,
        uint128 variableBorrowIndex,
        uint128 currentVariableBorrowRate,
        uint128 currentStableBorrowRate,
        uint40  lastUpdateTimestamp,
        uint16  id,
        address aTokenAddress,
        address stableDebtTokenAddress,
        address variableDebtTokenAddress,
        address interestRateStrategyAddress,
        uint128 accruedToTreasury,
        uint128 unbacked,
        uint128 isolationModeTotalDebt
    );
}

interface ILST {
    function redeem(uint256 lstAmount) external returns (uint256 monAmount);
    function instantRedemptionAvailable() external view returns (bool);
}

/**
 * @title  PeregrineExecutor v1.0
 * @notice Flash-loan MEV executor — four strategies, zero capital at rest.
 *         Active strategies: DIVE (1), MOLT (4), STRIKE (5), PULSE (7).
 *
 * Flash sources: Morpho (0 bps, preferred) and Neverland (5 bps, fallback).
 * simulate() mirrors execution by trying Morpho first, then Neverland,
 * so simulated profit accounts for whichever source will be used at execution.
 */
contract PeregrineExecutor {

    // ── Immutables ──────────────────────────────────────────────────────────
    address public immutable MORPHO_VAULT;
    address public immutable NEVERLAND_POOL;
    address public immutable UNISWAP_V4_PM;
    address public immutable PROFIT_WALLET;
    address public immutable OPERATOR;
    /// @notice Timelock is a second authorised caller for pause()/unpause(),
    ///         allowing governance actions to flow through PeregrineTimelock.
    address public immutable TIMELOCK_ADDRESS;

    // ── Persistent pause ────────────────────────────────────────────────────
    bool private s_paused;

    // ── Transient: reentrancy guard (EIP-1153) ──────────────────────────────
    uint256 private constant REENTRANCY_SLOT = 0;

    // ── Errors ──────────────────────────────────────────────────────────────
    error NotFlashLender(address caller);
    error InsufficientProfit(uint256 got, uint256 needed);
    error Paused();
    error NotOperator();
    /// @dev Thrown when unpause() is called by any account other than TIMELOCK_ADDRESS.
    ///      Resuming after an emergency pause requires the 24h governance queue (Finding #20).
    error NotTimelock();
    error InvalidStrategy(uint8 strategyId);
    error SlippageExceeded(uint256 expected, uint256 actual);
    error Reentrancy();
    error RouterCallFailed(address router);
    error InstantRedeemUnavailable();
    error SimFlashLoanFailed();

    // ── Events ──────────────────────────────────────────────────────────────
    event Profit(uint8 indexed strategy, address indexed token, uint256 amount, uint256 flashSize);
    event EmergencyPause(address indexed operator);
    event EmergencyUnpause(address indexed operator);
    event Sweep(address indexed token, uint256 amount);

    // ── Constructor ─────────────────────────────────────────────────────────
    constructor(
        address morpho,
        address neverland,
        address uniV4,
        address profitWallet,
        address operator,
        address timelock
    ) {
        require(morpho       != address(0), "morpho=0");
        require(neverland    != address(0), "neverland=0");
        require(profitWallet != address(0), "profit=0");
        require(operator     != address(0), "operator=0");
        require(timelock     != address(0), "timelock=0");
        MORPHO_VAULT     = morpho;
        NEVERLAND_POOL   = neverland;
        UNISWAP_V4_PM    = uniV4;
        PROFIT_WALLET    = profitWallet;
        OPERATOR         = operator;
        TIMELOCK_ADDRESS = timelock;
    }

    // ── Flash Loan Callback ─────────────────────────────────────────────────
    function onFlashLoan(
        address,
        address token,
        uint256 amount,
        uint256 fee,
        bytes calldata data
    ) external returns (bytes32) {
        if (s_paused) revert Paused();

        assembly {
            if tload(REENTRANCY_SLOT) {
                mstore(0x00, 0xab143c0600000000000000000000000000000000000000000000000000000000)
                revert(0x00, 0x04)
            }
            tstore(REENTRANCY_SLOT, 1)
        }

        address _morpho    = MORPHO_VAULT;
        address _neverland = NEVERLAND_POOL;
        assembly {
            let lender := caller()
            let valid  := or(eq(lender, _morpho), eq(lender, _neverland))
            if iszero(valid) {
                mstore(0x00, 0x5a68151d00000000000000000000000000000000000000000000000000000000)
                mstore(0x04, lender)
                revert(0x00, 0x24)
            }
        }

        (uint8 strategyId, bytes memory path) = abi.decode(data, (uint8, bytes));
        uint256 received;
        if      (strategyId == 1) received = _executeDIVE(token, amount, path);
        else if (strategyId == 4) received = _executeMOLT(token, amount, path);
        else if (strategyId == 5) received = _executeSTRIKE(token, amount, path);
        else if (strategyId == 7) received = _executePULSE(token, amount, path);
        else revert InvalidStrategy(strategyId);

        uint256 required = amount + fee;
        if (received < required) revert InsufficientProfit(received, required);

        uint256 profit = received - required;
        if (profit > 0) _transferToken(token, PROFIT_WALLET, profit);
        emit Profit(strategyId, token, profit, amount);

        _approveToken(token, msg.sender, required);
        assembly { tstore(REENTRANCY_SLOT, 0) }
        return keccak256("ERC3156FlashBorrower.onFlashLoan");
    }

    // ── Simulation Entry Point ──────────────────────────────────────────────
    //
    // Mirrors the execution path: try Morpho (0 bps) first; if it cannot
    // service the flash loan, fall back to Neverland (5 bps). This ensures
    // simulated profit reflects the fee that will actually be charged on-chain,
    // preventing opportunities that are profitable via Morpho but would revert
    // via Neverland from passing the profit filter.
    function simulate(bytes calldata data) external returns (uint256 profit) {
        address fToken  = _flashToken(data);
        uint256 fAmount = _flashAmount(data);

        uint256 balBefore = IERC20(fToken).balanceOf(address(this));

        bool ok;
        (ok, ) = MORPHO_VAULT.call(
            abi.encodeWithSignature(
                "flashLoan(address,address,uint256,bytes)",
                address(this), fToken, fAmount, data
            )
        );
        if (!ok) {
            // Morpho cannot service this loan — try Neverland (Aave V3 interface).
            // Neverland charges 5 bps; the resulting profit will be correspondingly
            // lower, correctly filtering out opportunities whose margin is too thin.
            (ok, ) = NEVERLAND_POOL.call(
                abi.encodeWithSignature(
                    "flashLoan(address,address,uint256,bytes)",
                    address(this), fToken, fAmount, data
                )
            );
            if (!ok) revert SimFlashLoanFailed();
        }

        uint256 balAfter = IERC20(fToken).balanceOf(address(this));
        profit = balAfter > balBefore ? balAfter - balBefore : 0;
    }

    function _flashToken(bytes calldata data) internal pure returns (address fToken) {
        (, bytes memory path) = abi.decode(data, (uint8, bytes));
        (fToken,) = abi.decode(path, (address, uint256));
    }

    function _flashAmount(bytes calldata data) internal pure returns (uint256 fAmount) {
        (, bytes memory path) = abi.decode(data, (uint8, bytes));
        (, fAmount) = abi.decode(path, (address, uint256));
    }

    // ── Strategy 1: DIVE ────────────────────────────────────────────────────
    function _executeDIVE(address tokenIn, uint256 amount, bytes memory path) internal returns (uint256) {
        (, , address buyRouter, address sellRouter, address tokenOut, uint256 minOut,
         bytes memory buyCalldata, bytes memory sellCalldata) =
            abi.decode(path, (address, uint256, address, address, address, uint256, bytes, bytes));
        uint256 bought   = _swap(buyRouter,  tokenIn,  tokenOut, amount, 0,      buyCalldata);
        uint256 proceeds = _swap(sellRouter, tokenOut, tokenIn,  bought, minOut, sellCalldata);
        return proceeds;
    }

    // ── Strategy 4: MOLT ────────────────────────────────────────────────────
    function _executeMOLT(address tokenIn, uint256 amount, bytes memory path) internal returns (uint256) {
        (, , address lstToken, address buyRouter, address sellRouter, bool instantRedeem,
         address redeemTarget, bytes memory buyCalldata, bytes memory sellCalldata) =
            abi.decode(path, (address, uint256, address, address, address, bool, address, bytes, bytes));

        uint256 lstBought = _swap(buyRouter, tokenIn, lstToken, amount, 0, buyCalldata);

        if (instantRedeem) {
            _approveToken(lstToken, lstToken, lstBought);
            uint256 monReceived = ILST(lstToken).redeem(lstBought);
            return _swap(sellRouter, redeemTarget, tokenIn, monReceived, 0, sellCalldata);
        } else {
            return _swap(sellRouter, lstToken, tokenIn, lstBought, 0, sellCalldata);
        }
    }

    // ── Strategy 5: STRIKE ──────────────────────────────────────────────────
    function _executeSTRIKE(address debtToken, uint256 debtAmount, bytes memory path) internal returns (uint256) {
        (, , address borrower, address collateralAsset, address sellRouter,
         bytes memory sellCalldata) =
            abi.decode(path, (address, uint256, address, address, address, bytes));
        _approveToken(debtToken, NEVERLAND_POOL, debtAmount);
        INeverland(NEVERLAND_POOL).liquidationCall(
            collateralAsset, debtToken, borrower, debtAmount, false
        );
        uint256 collateralBal = IERC20(collateralAsset).balanceOf(address(this));
        return _swap(sellRouter, collateralAsset, debtToken, collateralBal, 0, sellCalldata);
    }

    // ── Strategy 7: PULSE ───────────────────────────────────────────────────
    function _executePULSE(address tokenIn, uint256 amount, bytes memory path) internal returns (uint256) {
        (, , address asset, , address buyRouter, address sellRouter,
         uint256 minOut, bytes memory buyCalldata, bytes memory sellCalldata) =
            abi.decode(path, (address, uint256, address, address, address, address, uint256, bytes, bytes));
        uint256 assetBought = _swap(buyRouter,  tokenIn, asset,   amount,      0,      buyCalldata);
        uint256 proceeds    = _swap(sellRouter, asset,   tokenIn, assetBought, minOut, sellCalldata);
        return proceeds;
    }

    // ── _swap: dispatches pre-encoded router calldata ────────────────────────
    function _swap(
        address router,
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        uint256 minAmountOut,
        bytes memory routerCalldata
    ) internal returns (uint256 amountOut) {
        _approveToken(tokenIn, router, amountIn);
        uint256 balBefore = IERC20(tokenOut).balanceOf(address(this));
        if (routerCalldata.length > 0) {
            (bool success, ) = router.call(routerCalldata);
            if (!success) revert RouterCallFailed(router);
        }
        uint256 balAfter = IERC20(tokenOut).balanceOf(address(this));
        amountOut = balAfter - balBefore;
        if (amountOut < minAmountOut) revert SlippageExceeded(minAmountOut, amountOut);
    }

    // ── Assembly Primitives ─────────────────────────────────────────────────
    function _transferToken(address token, address to, uint256 amount) internal {
        assembly {
            mstore(0x00, 0xa9059cbb00000000000000000000000000000000000000000000000000000000)
            mstore(0x04, and(to, 0xffffffffffffffffffffffffffffffffffffffff))
            mstore(0x24, amount)
            if iszero(call(gas(), token, 0, 0x00, 0x44, 0x00, 0x20)) { revert(0, 0) }
        }
    }

    /// @dev Zero-reset before re-approval (approve→0→approve pattern).
    ///      Required for USDT-style tokens that revert on non-zero → non-zero approval.
    function _approveToken(address token, address spender, uint256 amount) internal {
        assembly {
            let ptr := mload(0x40)

            mstore(ptr,        0x095ea7b300000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 4),  and(spender, 0xffffffffffffffffffffffffffffffffffffffff))
            mstore(add(ptr, 36), 0)

            let ok0 := call(gas(), token, 0, ptr, 68, 0x00, 0x20)
            if iszero(ok0) { revert(0, 0) }
            if gt(returndatasize(), 0) {
                if lt(returndatasize(), 32) { revert(0, 0) }
                if iszero(mload(0x00)) { revert(0, 0) }
            }

            mstore(add(ptr, 36), amount)

            let ok1 := call(gas(), token, 0, ptr, 68, 0x00, 0x20)
            if iszero(ok1) { revert(0, 0) }
            if gt(returndatasize(), 0) {
                if lt(returndatasize(), 32) { revert(0, 0) }
                if iszero(mload(0x00)) { revert(0, 0) }
            }
        }
    }

    // ── Admin ────────────────────────────────────────────────────────────────

    /**
     * @notice Immediately halt all flash loan callbacks.
     * @dev    Emergency stop — callable by OPERATOR or TIMELOCK_ADDRESS for speed.
     *         No delay required: the goal is to stop losses as fast as possible.
     */
    function pause() external {
        if (msg.sender != OPERATOR && msg.sender != TIMELOCK_ADDRESS)
            revert NotOperator();
        s_paused = true;
        emit EmergencyPause(msg.sender);
    }

    /**
     * @notice Resume flash loan callbacks after an emergency pause.
     * @dev    RESTRICTED to TIMELOCK_ADDRESS only (Finding #20).
     *
     *         Rationale: if the OPERATOR key is compromised, an attacker can call
     *         pause() (denying service) and then immediately unpause() to resume
     *         operations — potentially after redeploying a malicious contract in the
     *         same block. Restricting unpause() to the timelock ensures that resuming
     *         operations always requires the 24h governance queue, giving the team
     *         time to detect the compromise and rotate keys before capital is re-exposed.
     *
     *         To unpause: queue unpause() calldata via PeregrineTimelock.queueOperation(),
     *         wait 24 hours, then call PeregrineTimelock.executeOperation().
     */
    function unpause() external {
        if (msg.sender != TIMELOCK_ADDRESS) revert NotTimelock();
        s_paused = false;
        emit EmergencyUnpause(msg.sender);
    }

    function isPaused() external view returns (bool) { return s_paused; }

    function checkZeroBalance(address token) external view returns (uint256) {
        return IERC20(token).balanceOf(address(this));
    }

    function sweep(address token) external {
        if (msg.sender != OPERATOR) revert NotOperator();
        uint256 bal = IERC20(token).balanceOf(address(this));
        if (bal > 0) {
            _transferToken(token, PROFIT_WALLET, bal);
            emit Sweep(token, bal);
        }
    }

    receive()  external payable { revert(); }
    fallback() external payable { revert(); }
}
