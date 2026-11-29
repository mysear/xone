// SPDX-License-Identifier: MIT
pragma solidity 0.8.19;

interface CurveNGSwapPool {
    function coins(uint256 index) external view returns (address);
    function exchange(int128 sell, int128 buy, uint256 input, uint256 minimum, address recipient)
        external returns (uint256);
}

interface CurveNGSwapToken {
    function balanceOf(address account) external view returns (uint256);
    function allowance(address owner, address spender) external view returns (uint256);
    function approve(address spender, uint256 amount) external returns (bool);
    function transferFrom(address owner, address recipient, uint256 amount) external returns (bool);
}

/// Single-pool exact input. The input token must preserve its balance deltas.
contract CurveNGSingleSwap {
    CurveNGSwapPool public immutable pool;
    bool private active;

    error InvalidSwap();
    error AmountMismatch();
    error ReentrantSwap();

    constructor(CurveNGSwapPool pool_) {
        if (address(pool_).code.length == 0) revert InvalidSwap();
        pool = pool_;
    }

    function execute(uint256 sell, uint256 buy, uint256 input, uint256 minimum, address recipient, uint256 deadline)
        external returns (uint256 received)
    {
        if (active) revert ReentrantSwap();
        if (sell >= 8 || buy >= 8 || sell == buy || input == 0 || minimum == 0 ||
            recipient == address(0) || recipient == address(this) || recipient == address(pool) ||
            block.timestamp > deadline) revert InvalidSwap();
        active = true;

        CurveNGSwapToken inputToken = CurveNGSwapToken(pool.coins(sell));
        CurveNGSwapToken outputToken = CurveNGSwapToken(pool.coins(buy));
        if (address(inputToken).code.length == 0 || address(outputToken).code.length == 0 ||
            address(inputToken) == address(outputToken)) revert InvalidSwap();
        uint256 payerBefore = inputToken.balanceOf(msg.sender);
        uint256 executorBefore = inputToken.balanceOf(address(this));
        uint256 recipientBefore = outputToken.balanceOf(recipient);
        if (inputToken.allowance(address(this), address(pool)) != 0 ||
            !inputToken.transferFrom(msg.sender, address(this), input) ||
            inputToken.balanceOf(address(this)) - executorBefore != input ||
            !inputToken.approve(address(pool), input)) revert AmountMismatch();

        pool.exchange(int128(int256(sell)), int128(int256(buy)), input, minimum, recipient);

        received = outputToken.balanceOf(recipient) - recipientBefore;
        if (payerBefore - inputToken.balanceOf(msg.sender) != input ||
            inputToken.balanceOf(address(this)) != executorBefore ||
            inputToken.allowance(address(this), address(pool)) != 0 ||
            received < minimum) revert AmountMismatch();
        active = false;
    }
}
