// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

import {BaseSplitPool, BaseSplitToken} from "./BaseV3Split.sol";

/// Single-pool Base WETH/USDC. The payer authorizes exactly one callback.
contract BaseSlipstream {
    address private constant WETH = 0x4200000000000000000000000000000000000006;
    address private constant USDC = 0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913;
    address private constant SLIP = 0xb2cc224c1c9feE385f8ad6a55b4d94E92359DC59;
    address private constant FACTORY = 0x5e7BB104d84c7CB9B682AaC2F3d509f5F406809A;
    uint160 private constant MIN_PRICE = 4295128740;
    uint160 private constant MAX_PRICE = 1461446703485210103287273052203988822378723970341;

    error InvalidPlan();
    error SettlementMismatch();
    error InputLimit();
    error OutputLimit();

    address private payer;
    bool private sellWeth;
    int256 private specified;
    uint256 private cap;
    bytes32 private payment;

    function executeSlipstream(
        bool exactOut,
        bool zeroForOne,
        address caller,
        address recipient,
        uint256 amount,
        uint256 limit,
        uint256 deadline
    ) external returns (uint256 spent, uint256 received) {
        // The archived fee module prices swaps according to tx.origin.
        if (block.chainid != 8453 || block.timestamp > deadline || payer != address(0) ||
            msg.sender != caller || tx.origin != caller || caller == address(0) || caller.code.length != 0 ||
            recipient == address(0) || recipient == address(this) || recipient == SLIP ||
            recipient == WETH || recipient == USDC ||
            amount == 0 || amount > uint256(type(int256).max) || limit == 0) revert InvalidPlan();
        payer = caller;
        BaseSplitPool pool = BaseSplitPool(SLIP);
        if (pool.factory() != FACTORY || pool.token0() != WETH || pool.token1() != USDC) revert InvalidPlan();
        BaseSplitToken sell = BaseSplitToken(zeroForOne ? WETH : USDC);
        BaseSplitToken buy = BaseSplitToken(zeroForOne ? USDC : WETH);
        uint256 beforeSell = sell.balanceOf(caller);
        uint256 beforeBuy = buy.balanceOf(recipient);

        sellWeth = zeroForOne;
        cap = exactOut ? limit : amount;
        specified = exactOut ? -int256(amount) : int256(amount);
        (int256 a, int256 b) = pool.swap(recipient, zeroForOne, specified, zeroForOne ? MIN_PRICE : MAX_PRICE, "");
        if (specified != 0 || payment != keccak256(abi.encode(a, b))) revert SettlementMismatch();
        spent = uint256(zeroForOne ? a : b);
        received = uint256(-(zeroForOne ? b : a));
        if (beforeSell - sell.balanceOf(caller) != spent || buy.balanceOf(recipient) - beforeBuy != received) {
            revert SettlementMismatch();
        }
        if (!exactOut && received < limit) revert OutputLimit();
        delete payment;
        delete cap;
        delete sellWeth;
        delete payer;
    }

    function uniswapV3SwapCallback(int256 a, int256 b, bytes calldata data) external {
        if (msg.sender != SLIP || specified == 0 || data.length != 0) revert InvalidPlan();
        (int256 input, int256 output) = sellWeth ? (a, b) : (b, a);
        if (input <= 0 || output >= 0 || output == type(int256).min ||
            (specified > 0 ? input : output) != specified) revert SettlementMismatch();
        if (uint256(input) > cap) revert InputLimit();
        // Consume the callback before making the external transfer.
        delete specified;
        payment = keccak256(abi.encode(a, b));
        if (!BaseSplitToken(sellWeth ? WETH : USDC).transferFrom(payer, SLIP, uint256(input))) {
            revert SettlementMismatch();
        }
    }
}
