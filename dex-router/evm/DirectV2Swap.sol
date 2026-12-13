// SPDX-License-Identifier: MIT
pragma solidity 0.8.19;

interface DirectV2Token {
    function balanceOf(address account) external view returns (uint256);
    function transferFrom(address from, address to, uint256 amount) external returns (bool);
}

interface DirectV2Pair {
    function token0() external view returns (address);
    function token1() external view returns (address);
    function getReserves() external view returns (uint256, uint256, uint256);
    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
}

/// The off-chain binding admits the pool and fixes both amounts for either
/// quote kind. Only the caller can spend its approval, directly into the pair.
contract DirectV2Swap {
    error InvalidPlan();
    error SettlementMismatch();
    error Reentry();

    bool private locked;

    struct Balances {
        uint256 payer;
        uint256 recipient;
        uint256 heldIn;
        uint256 heldOut;
        uint256 reserveIn;
        uint256 reserveOut;
    }

    function balances(DirectV2Pair pair, DirectV2Token sell, DirectV2Token buy,
                      address recipient, bool zeroForOne) private view returns (Balances memory b) {
        (uint256 r0, uint256 r1,) = pair.getReserves();
        (b.reserveIn, b.reserveOut) = zeroForOne ? (r0, r1) : (r1, r0);
        if (sell.balanceOf(address(pair)) != b.reserveIn || buy.balanceOf(address(pair)) != b.reserveOut)
            revert SettlementMismatch();
        b.payer = sell.balanceOf(msg.sender);
        b.recipient = buy.balanceOf(recipient);
        b.heldIn = sell.balanceOf(address(this));
        b.heldOut = buy.balanceOf(address(this));
    }

    function pay(DirectV2Token sell, address pool, uint256 amount, uint256 reserve) private {
        (bool ok, bytes memory data) = address(sell).call(
            abi.encodeCall(DirectV2Token.transferFrom, (msg.sender, pool, amount))
        );
        if (!ok || (data.length != 0 && (data.length != 32 || !abi.decode(data, (bool)))) ||
            sell.balanceOf(pool) != reserve + amount) revert SettlementMismatch();
    }

    function swap(address pool, address tokenIn, address tokenOut, address recipient,
                  uint256 amountIn, uint256 amountOut, uint256 deadline) external {
        if (locked) revert Reentry();
        locked = true;
        if (block.timestamp > deadline || amountIn == 0 || amountOut == 0 ||
            pool == address(this) || pool == msg.sender || pool == tokenIn || pool == tokenOut ||
            recipient == address(0) || recipient == address(this) || recipient == pool ||
            recipient == tokenIn || recipient == tokenOut || tokenIn == tokenOut ||
            tokenIn == msg.sender || tokenOut == msg.sender) revert InvalidPlan();

        DirectV2Pair pair = DirectV2Pair(pool);
        bool zeroForOne = tokenIn < tokenOut;
        if (pair.token0() != (zeroForOne ? tokenIn : tokenOut) ||
            pair.token1() != (zeroForOne ? tokenOut : tokenIn)) revert InvalidPlan();

        DirectV2Token sell = DirectV2Token(tokenIn);
        DirectV2Token buy = DirectV2Token(tokenOut);
        Balances memory start = balances(pair, sell, buy, recipient, zeroForOne);
        if (start.payer < amountIn || start.reserveOut <= amountOut) revert InvalidPlan();
        pay(sell, pool, amountIn, start.reserveIn);
        pair.swap(zeroForOne ? 0 : amountOut, zeroForOne ? amountOut : 0, recipient, "");

        // Aerodrome and Velodrome move fees out of the pool during swap.
        // Check gross payment before swap and reconciled reserves afterwards.
        Balances memory end = balances(pair, sell, buy, recipient, zeroForOne);
        if (end.payer != start.payer - amountIn || end.recipient != start.recipient + amountOut ||
            end.reserveOut != start.reserveOut - amountOut || end.reserveIn <= start.reserveIn ||
            end.reserveIn > start.reserveIn + amountIn ||
            end.heldIn != start.heldIn || end.heldOut != start.heldOut) revert SettlementMismatch();
        locked = false;
    }
}
