// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

/**
 * @title  PeregrineTimelock
 * @notice 24-hour minimum delay on all admin operations.
 *         Prevents immediate drain if the OPERATOR key is compromised.
 *         A compromised key gives a 24h window to detect and respond.
 *
 *         Usage:
 *           1. operator calls queueOperation(calldata)
 *           2. Wait 24 hours
 *           3. operator calls executeOperation(calldata)
 *
 *         To cancel: operator calls cancelOperation(calldata)
 */
contract PeregrineTimelock {

    uint256 public constant DELAY = 24 hours;

    address public immutable OPERATOR;
    address public immutable EXECUTOR_CONTRACT;

    mapping(bytes32 => uint256) public queue; // operationId → earliest execution timestamp

    error NotOperator();
    error AlreadyQueued(bytes32 operationId);
    error NotQueued(bytes32 operationId);
    error TimelockActive(bytes32 operationId, uint256 readyAt);
    error ExecutionFailed(bytes32 operationId);

    event Queued(bytes32 indexed operationId, bytes data, uint256 readyAt);
    event Executed(bytes32 indexed operationId);
    event Cancelled(bytes32 indexed operationId);

    modifier onlyOperator() {
        if (msg.sender != OPERATOR) revert NotOperator();
        _;
    }

    constructor(address operator, address executorContract) {
        require(operator         != address(0));
        require(executorContract != address(0));
        OPERATOR          = operator;
        EXECUTOR_CONTRACT = executorContract;
    }

    /**
     * @notice Queue an admin operation for execution after DELAY.
     * @param data ABI-encoded calldata for the target executor function.
     */
    function queueOperation(bytes calldata data) external onlyOperator {
        bytes32 id = keccak256(data);
        if (queue[id] != 0) revert AlreadyQueued(id);

        uint256 readyAt = block.timestamp + DELAY;
        queue[id] = readyAt;

        emit Queued(id, data, readyAt);
    }

    /**
     * @notice Execute a previously queued operation after the delay has elapsed.
     */
    function executeOperation(bytes calldata data) external onlyOperator {
        bytes32 id = keccak256(data);
        uint256 readyAt = queue[id];

        if (readyAt == 0) revert NotQueued(id);
        if (block.timestamp < readyAt) revert TimelockActive(id, readyAt);

        delete queue[id];

        (bool success,) = EXECUTOR_CONTRACT.call(data);
        if (!success) revert ExecutionFailed(id);

        emit Executed(id);
    }

    /**
     * @notice Cancel a queued operation (e.g., if key rotation is in progress).
     */
    function cancelOperation(bytes calldata data) external onlyOperator {
        bytes32 id = keccak256(data);
        if (queue[id] == 0) revert NotQueued(id);

        delete queue[id];
        emit Cancelled(id);
    }

    /**
     * @notice Check if an operation is queued and how long until it can execute.
     */
    function operationStatus(bytes calldata data)
        external view
        returns (bool isQueued, uint256 readyAt, uint256 secondsRemaining)
    {
        bytes32 id = keccak256(data);
        readyAt = queue[id];
        isQueued = readyAt != 0;
        secondsRemaining = (isQueued && block.timestamp < readyAt)
            ? readyAt - block.timestamp
            : 0;
    }
}
