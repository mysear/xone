// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

interface RouteToken {
    function balanceOf(address account) external view returns (uint256);
    function transfer(address to, uint256 amount) external returns (bool);
    function transferFrom(address from, address to, uint256 amount) external returns (bool);
}

interface RoutePair {
    function getReserves() external view returns (uint128, uint128);
    function getProtocolFees() external view returns (uint128, uint128);
    function getSwapIn(uint128 out, bool forY) external view returns (uint128, uint128, uint128);
    function swap(bool forY, address recipient) external returns (bytes32);
}

interface RouteV3 {
    function swap(address recipient, bool zero, int256 specified, uint160 limit, bytes calldata data)
        external returns (int256, int256);
}

/// Fixed Avalanche BTC.b <-> USDC <-> USDt exact-output route. Both
/// deployed runtimes embed the tokens, so neither pool is caller supplied.
contract LfjV3Swap {
    address private constant PAIR = 0x2d8c887A9b691f2B185d76CB3F7408163Bc6717d;
    address private constant IMPL = 0x3e30fdAe04C08Fc20fA2Fe0CF55C95d99a9C2d8f;
    address private constant UNI = 0x804226cA4EDb38e7eF56D16d16E92dc3223347A0;
    address private constant BTC = 0x152b9d0FdC40C096757F570A51E494bd4b943E50;
    address private constant USDT = 0x9702230A8Ea53601f5cD2dc00fDBc13d4dF4A8c7;
    address private constant USDC = 0xB97EF9Ef8734C71904D8002F8b6Bc66Dd9c48a6E;
    address private constant LB_FACTORY = 0x8e42f2F4101563bF679975178e880FD87d3eFd4e;
    address private constant V3_FACTORY = 0x740b1c1de25031C31FF4fC9A62f554A55cdC1baD;

    error InvalidPlan();
    error SettlementMismatch();

    address private payer;
    int256 private delta0;
    int256 private delta1;

    function invalid(address owner) private view returns (bool) {
        return owner == address(0) || owner == address(this) || owner == PAIR || owner == IMPL ||
            owner == UNI || owner == BTC || owner == USDT || owner == USDC ||
            owner == LB_FACTORY || owner == V3_FACTORY;
    }

    function execute(
        bool lfjFirst, address caller, address recipient, uint256 amountIn,
        uint256 midInput, uint256 midDelivered, uint256 targetOut, uint256 expectedOut, uint256 deadline
    ) external returns (uint256 spent, uint256 received, uint256 surplus) {
        if (block.chainid != 43114 || block.timestamp > deadline || payer != address(0) ||
            msg.sender != caller || tx.origin != caller || caller.code.length != 0 ||
            invalid(caller) || invalid(recipient) || amountIn == 0 || amountIn > type(uint128).max ||
            midInput == 0 || midDelivered < midInput || midDelivered > type(uint128).max ||
            targetOut == 0 || expectedOut < targetOut || expectedOut > type(uint128).max ||
            (lfjFirst ? targetOut != expectedOut : midInput != midDelivered) ||
            PAIR.codehash != 0x3cffbb7edda619816f2924955e4663ea8ba736035b3823249a4624ffcaf02937 ||
            IMPL.codehash != 0xf0d4bab12ca36e83f61c13a96b16dc8c997c43356bbab902827e73eada7b08ca ||
            UNI.codehash != 0xe226d7b2de23334e568065e5ae9c023f25e6047bddfe70850d65ae633ac703a3)
            revert InvalidPlan();

        payer = caller;
        RouteToken sell = RouteToken(lfjFirst ? BTC : USDT);
        RouteToken buy = RouteToken(lfjFirst ? USDT : BTC);
        RouteToken mid = RouteToken(USDC);
        uint256 initial = mid.balanceOf(address(this));
        uint256 beforeCaller = mid.balanceOf(caller);
        uint256 beforeSell = sell.balanceOf(caller);
        uint256 beforeBuy = buy.balanceOf(recipient);
        if (lfjFirst) pairSwap(true, amountIn, midInput, midDelivered, address(this));
        else v3Swap(true, amountIn, midInput, address(this));
        if (mid.balanceOf(address(this)) != initial + midDelivered) revert SettlementMismatch();
        if (lfjFirst) v3Swap(false, midInput, targetOut, recipient);
        else pairSwap(false, midInput, targetOut, expectedOut, recipient);

        surplus = midDelivered - midInput;
        if (surplus != 0 && !mid.transfer(caller, surplus)) revert SettlementMismatch();
        spent = beforeSell - sell.balanceOf(caller);
        received = buy.balanceOf(recipient) - beforeBuy;
        if (spent != amountIn || received != expectedOut || mid.balanceOf(address(this)) != initial ||
            mid.balanceOf(caller) != beforeCaller + surplus) revert SettlementMismatch();
        delete payer;
    }

    function balances(bool forY) private view returns (uint256, uint256) {
        (uint128 x, uint128 y) = RoutePair(PAIR).getReserves();
        (uint128 a, uint128 b) = RoutePair(PAIR).getProtocolFees();
        uint256 left = uint256(x) + a;
        uint256 right = uint256(y) + b;
        if (RouteToken(BTC).balanceOf(PAIR) != left || RouteToken(USDC).balanceOf(PAIR) != right)
            revert SettlementMismatch();
        return forY ? (left, right) : (right, left);
    }

    function pairSwap(bool forY, uint256 input, uint256 target, uint256 output, address to) private {
        (uint128 required, uint128 left,) = RoutePair(PAIR).getSwapIn(uint128(target), forY);
        if (left != 0 || required != input) revert SettlementMismatch();
        (uint256 a, uint256 b) = balances(forY);
        if (!(forY ? RouteToken(BTC).transferFrom(payer, PAIR, input) : RouteToken(USDC).transfer(PAIR, input)))
            revert SettlementMismatch();
        uint256 packed = uint256(RoutePair(PAIR).swap(forY, to));
        (uint256 c, uint256 d) = balances(forY);
        if (packed != (forY ? output << 128 : output) || c != a + input || d + output != b)
            revert SettlementMismatch();
    }

    function v3Swap(bool zero, uint256 input, uint256 output, address to) private {
        (int256 a, int256 b) = zero ? (int256(input), -int256(output)) : (-int256(output), int256(input));
        delta0 = a;
        delta1 = b;
        (int256 x, int256 y) = RouteV3(UNI).swap(to, zero, -int256(output),
            zero ? 4295128740 : 1461446703485210103287273052203988822378723970341, "");
        if (x != a || y != b || delta0 != 0 || delta1 != 0) revert SettlementMismatch();
    }

    function uniswapV3SwapCallback(int256 a, int256 b, bytes calldata data) external {
        if (msg.sender != UNI || data.length != 0 || delta0 == 0 || a != delta0 || b != delta1)
            revert SettlementMismatch();
        delete delta0;
        delete delta1;
        if (!(a > 0 ? RouteToken(USDT).transferFrom(payer, UNI, uint256(a)) : RouteToken(USDC).transfer(UNI, uint256(b))))
            revert SettlementMismatch();
    }
}
