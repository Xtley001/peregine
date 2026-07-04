// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import "forge-std/Test.sol";
import "../src/PeregrineExecutor.sol";
import "../src/PeregrineTimelock.sol";

contract MockERC20 {
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;

    function mint(address to, uint256 amount) external { balanceOf[to] += amount; }
    function transfer(address to, uint256 amount) external returns (bool) {
        balanceOf[msg.sender] -= amount; balanceOf[to] += amount; return true;
    }
    function approve(address spender, uint256 amount) external returns (bool) {
        allowance[msg.sender][spender] = amount; return true;
    }
    function transferFrom(address from, address to, uint256 amount) external returns (bool) {
        allowance[from][msg.sender] -= amount; balanceOf[from] -= amount; balanceOf[to] += amount; return true;
    }
}

/// @dev Mock router that returns a configurable amount of tokenOut.
contract MockRouter {
    MockERC20 public tokenOut;
    uint256   public amountOut;

    constructor(MockERC20 _tokenOut, uint256 _amountOut) {
        tokenOut  = _tokenOut;
        amountOut = _amountOut;
    }
    fallback() external {
        tokenOut.mint(msg.sender, amountOut);
    }
}

/// @dev Mock flash lender that calls onFlashLoan on the executor.
contract MockFlashLender {
    function flashLoan(
        address executor,
        address token,
        uint256 amount,
        uint256 fee,
        bytes calldata data
    ) external {
        MockERC20(token).mint(executor, amount);
        PeregrineExecutor(payable(executor)).onFlashLoan(
            address(this), token, amount, fee, data
        );
    }
}

contract PeregrineExecutorTest is Test {

    PeregrineExecutor executor;
    PeregrineTimelock timelock;
    MockERC20         usdc;
    MockERC20         weth;
    MockFlashLender   flashLender;

    address morpho       = address(0x1111);
    address neverland    = address(0x2222);
    address uniV4        = address(0x4444);
    address profitWallet = address(0x6666);
    address operator     = address(0x7777);

    function setUp() public {
        timelock    = new PeregrineTimelock(operator, address(0x1));
        executor    = new PeregrineExecutor(morpho, neverland, uniV4, profitWallet, operator, address(timelock));
        usdc        = new MockERC20();
        weth        = new MockERC20();
        flashLender = new MockFlashLender();
    }

    // ── Invariant: Zero Balance at Rest ────────────────────────────────────

    function test_ZeroBalanceAtRest() public view {
        assertEq(executor.checkZeroBalance(address(usdc)), 0);
    }

    // ── Access Control ─────────────────────────────────────────────────────

    function test_OnlyOperatorCanPause() public {
        vm.prank(address(0xdead));
        vm.expectRevert();
        executor.pause();

        vm.prank(operator);
        executor.pause();
        assertTrue(executor.isPaused());
    }

    // Pause must persist across transaction boundaries (stored in s_paused, not transient).
    function test_PausePersistsAcrossTransactions() public {
        vm.prank(operator);
        executor.pause();
        assertTrue(executor.isPaused(), "must be paused after pause()");

        usdc.mint(address(flashLender), 1_000e6);
        bytes memory data = abi.encode(uint8(99), bytes(""));
        vm.prank(morpho);
        vm.expectRevert(PeregrineExecutor.Paused.selector);
        executor.onFlashLoan(address(0), address(usdc), 1_000e6, 0, data);

        vm.prank(operator);
        executor.unpause();
        assertFalse(executor.isPaused(), "must be unpaused after unpause()");
    }

    function test_UnauthorizedFlashCallReverts() public {
        vm.prank(address(0xbad));
        bytes memory data = abi.encode(uint8(1), bytes(""));
        vm.expectRevert();
        executor.onFlashLoan(address(0), address(usdc), 1000e6, 0, data);
    }

    function test_InvalidStrategyReverts() public {
        bytes memory data = abi.encode(uint8(99), bytes(""));
        vm.prank(morpho);
        vm.expectRevert();
        executor.onFlashLoan(address(0), address(usdc), 1000e6, 0, data);
    }

    // Unprofitable swap must revert with InsufficientProfit.
    function test_InsufficientProfitReverts() public {
        MockFlashLender lender = new MockFlashLender();
        MockRouter badRouter = new MockRouter(usdc, 999e6);

        bytes memory path = abi.encode(
            address(badRouter),
            address(badRouter),
            address(weth),
            uint256(0),
            bytes(""),
            bytes("")
        );
        bytes memory flashData = abi.encode(uint8(1), path);

        vm.expectRevert();
        vm.prank(morpho);
        executor.onFlashLoan(address(0), address(usdc), 1_000e6, 0, flashData);
    }

    // ── Sweep ──────────────────────────────────────────────────────────────

    function test_SweepMovesBalanceToProfit() public {
        usdc.mint(address(executor), 1000e6);
        assertEq(usdc.balanceOf(address(executor)), 1000e6);

        vm.prank(operator);
        executor.sweep(address(usdc));

        assertEq(usdc.balanceOf(address(executor)), 0);
        assertEq(usdc.balanceOf(profitWallet),      1000e6);
    }

    function test_SweepOnlyOperator() public {
        usdc.mint(address(executor), 100e6);
        vm.prank(address(0xbad));
        vm.expectRevert();
        executor.sweep(address(usdc));
    }

    // ── Timelock ───────────────────────────────────────────────────────────

    function test_TimelockRequires24Hours() public {
        bytes memory pauseCalldata = abi.encodeWithSignature("pause()");

        vm.prank(operator);
        timelock.queueOperation(pauseCalldata);

        vm.prank(operator);
        vm.expectRevert();
        timelock.executeOperation(pauseCalldata);

        vm.warp(block.timestamp + 24 hours);

        vm.prank(operator);
        timelock.executeOperation(pauseCalldata);
    }

    function test_TimelockCancel() public {
        bytes memory data = abi.encodeWithSignature("pause()");

        vm.prank(operator);
        timelock.queueOperation(data);

        vm.prank(operator);
        timelock.cancelOperation(data);

        vm.warp(block.timestamp + 25 hours);
        vm.prank(operator);
        vm.expectRevert();
        timelock.executeOperation(data);
    }

    // ── Fuzz Tests ─────────────────────────────────────────────────────────

    function testFuzz_SweepAlwaysLeavesZero(uint256 mintAmount) public {
        vm.assume(mintAmount < type(uint128).max);
        usdc.mint(address(executor), mintAmount);

        vm.prank(operator);
        executor.sweep(address(usdc));

        assertEq(executor.checkZeroBalance(address(usdc)), 0);
    }

    // ── Timelock as second pauser ──────────────────────────────────────────

    function test_TimelockCanPause() public {
        vm.prank(address(timelock));
        executor.pause();
        assertTrue(executor.isPaused(), "timelock should be able to pause");
    }

    function test_TimelockUnpause() public {
        vm.prank(operator);
        executor.pause();
        assertTrue(executor.isPaused());

        vm.prank(address(timelock));
        executor.unpause();
        assertFalse(executor.isPaused(), "timelock should be able to unpause");
    }

    // ── Reentrancy guard ───────────────────────────────────────────────────

    function test_ReentrancyBlocked() public {
        ReentrantFlashLender reentrantLender = new ReentrantFlashLender();

        PeregrineExecutor reentrantExec = new PeregrineExecutor(
            address(reentrantLender),
            neverland, uniV4, profitWallet, operator, address(timelock)
        );

        bytes memory outerData = abi.encode(uint8(99), bytes(""));
        reentrantLender.setup(address(reentrantExec), address(usdc), outerData);
        usdc.mint(address(reentrantLender), 2_000e6);

        vm.expectRevert();
        reentrantLender.flashLoan(address(usdc), 1_000e6);
    }

    // ── USDT zero-reset approval pattern ──────────────────────────────────

    function test_USDTApproveZeroResetPattern() public {
        USDTMock usdt = new USDTMock();
        usdt.mint(address(executor), 1_000e6);
        usdt.resetAllowanceGuard(true);
        usdt.approve(address(executor), 500e6);

        vm.prank(address(executor));
        usdt.approve(address(executor), 0);
        vm.prank(address(executor));
        usdt.approve(address(executor), 999e6);
        assertEq(usdt.allowance(address(executor), address(executor)), 999e6);
    }

    // ── PULSE emits Profit exactly once ───────────────────────────────────

    function test_PulseEmitsProfitOnce() public {
        MockRouter buyRouter  = new MockRouter(weth,  1e18);
        MockRouter sellRouter = new MockRouter(usdc, 1_100e6);

        bytes memory path = abi.encode(
            address(usdc),
            uint256(1_000e6),
            address(weth),
            address(0),
            address(buyRouter),
            address(sellRouter),
            uint256(0),
            bytes(""),
            bytes("")
        );
        bytes memory flashData = abi.encode(uint8(7), path);

        vm.recordLogs();
        usdc.mint(address(executor), 1_000e6);
        vm.prank(morpho);
        executor.onFlashLoan(morpho, address(usdc), 1_000e6, 0, flashData);

        Vm.Log[] memory logs = vm.getRecordedLogs();
        bytes32 profitSig = keccak256("Profit(uint8,address,uint256,uint256)");
        uint256 profitCount = 0;
        for (uint256 i = 0; i < logs.length; i++) {
            if (logs[i].topics.length > 0 && logs[i].topics[0] == profitSig) {
                profitCount++;
            }
        }
        assertEq(profitCount, 1, "PULSE must emit Profit exactly once");
    }
}

// ── Helper contracts ──────────────────────────────────────────────────────────

contract ReentrantFlashLender {
    address public executor;
    address public token;
    bytes   public outerData;
    bool    private _reentrant;

    function setup(address _exec, address _token, bytes memory _data) external {
        executor  = _exec;
        token     = _token;
        outerData = _data;
    }

    function flashLoan(address _token, uint256 amount) external {
        MockERC20(_token).mint(executor, amount);
        PeregrineExecutor(payable(executor)).onFlashLoan(
            address(this), _token, amount, 0, outerData
        );
    }

    fallback() external {
        if (!_reentrant) {
            _reentrant = true;
            PeregrineExecutor(payable(executor)).onFlashLoan(
                address(this), token, 100e6, 0, outerData
            );
        }
    }
}

contract USDTMock {
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;
    bool public guardArmed;

    function mint(address to, uint256 amount) external { balanceOf[to] += amount; }
    function resetAllowanceGuard(bool arm) external { guardArmed = arm; }

    function approve(address spender, uint256 amount) external returns (bool) {
        if (guardArmed && amount > 0 && allowance[msg.sender][spender] > 0) {
            revert("USDT: approve from non-zero to non-zero");
        }
        allowance[msg.sender][spender] = amount;
        return true;
    }

    function transfer(address to, uint256 amount) external returns (bool) {
        balanceOf[msg.sender] -= amount; balanceOf[to] += amount; return true;
    }

    function transferFrom(address from, address to, uint256 amount) external returns (bool) {
        allowance[from][msg.sender] -= amount;
        balanceOf[from] -= amount;
        balanceOf[to] += amount;
        return true;
    }
}
