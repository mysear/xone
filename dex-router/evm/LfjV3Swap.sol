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

/// Fixed Avalanche BTC.b <-> USDC <-> USDt route. Both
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
    error OutputLimit();

    address private payer;
    int256 private pendingInput;
    uint256 private callbackOutput;

    function invalid(address owner) private view returns (bool) {
        return owner == address(0) || owner == address(this) || owner == PAIR || owner == IMPL ||
            owner == UNI || owner == BTC || owner == USDT || owner == USDC ||
            owner == LB_FACTORY || owner == V3_FACTORY;
    }

    function begin(address caller, address recipient, uint256 amountIn, uint256 deadline) private {
        if (block.chainid != 43114 || block.timestamp > deadline || payer != address(0) ||
            msg.sender != caller || tx.origin != caller || caller.code.length != 0 ||
            invalid(caller) || invalid(recipient) || amountIn == 0 || amountIn > type(uint128).max ||
            PAIR.codehash != 0x3cffbb7edda619816f2924955e4663ea8ba736035b3823249a4624ffcaf02937 ||
            IMPL.codehash != 0xf0d4bab12ca36e83f61c13a96b16dc8c997c43356bbab902827e73eada7b08ca ||
            UNI.codehash != 0xe226d7b2de23334e568065e5ae9c023f25e6047bddfe70850d65ae633ac703a3)
            revert InvalidPlan();
        payer = caller;
    }

    function executeExactIn(
        bool lfjFirst, address caller, address recipient, uint256 amountIn, uint256 minOut, uint256 deadline
    ) external returns (uint256 spent, uint256 received, uint256 surplus) {
        if (minOut == 0 || minOut > type(uint128).max) revert InvalidPlan();
        begin(caller, recipient, amountIn, deadline);
        RouteToken sell = RouteToken(lfjFirst ? BTC : USDT);
        RouteToken buy = RouteToken(lfjFirst ? USDT : BTC);
        RouteToken mid = RouteToken(USDC);
        uint256 initial = mid.balanceOf(address(this));
        uint256 beforeSell = sell.balanceOf(caller);
        uint256 beforeBuy = buy.balanceOf(recipient);
        // Route the measured first-hop delivery, never the executor's entire balance.
        uint256 onward = lfjFirst ? pairSwap(true, amountIn, 0, address(this))
                                  : v3Swap(true, amountIn, 0, address(this));
        if (onward > type(uint128).max || mid.balanceOf(address(this)) != initial + onward)
            revert SettlementMismatch();
        received = lfjFirst ? v3Swap(false, onward, 0, recipient)
                            : pairSwap(false, onward, 0, recipient);
        spent = beforeSell - sell.balanceOf(caller);
        if (spent != amountIn || buy.balanceOf(recipient) != beforeBuy + received ||
            mid.balanceOf(address(this)) != initial) revert SettlementMismatch();
        if (received < minOut) revert OutputLimit();
        delete payer;
        surplus = 0;
    }

    function execute(
        bool lfjFirst, address caller, address recipient, uint256 amountIn,
        uint256 midInput, uint256 midDelivered, uint256 targetOut, uint256 expectedOut, uint256 deadline
    ) external returns (uint256 spent, uint256 received, uint256 surplus) {
        if (midInput == 0 || midDelivered < midInput || midDelivered > type(uint128).max ||
            targetOut == 0 || expectedOut < targetOut || expectedOut > type(uint128).max ||
            (lfjFirst ? targetOut != expectedOut : midInput != midDelivered)) revert InvalidPlan();
        begin(caller, recipient, amountIn, deadline);
        RouteToken sell = RouteToken(lfjFirst ? BTC : USDT);
        RouteToken buy = RouteToken(lfjFirst ? USDT : BTC);
        RouteToken mid = RouteToken(USDC);
        uint256 initial = mid.balanceOf(address(this));
        uint256 beforeCaller = mid.balanceOf(caller);
        uint256 beforeSell = sell.balanceOf(caller);
        uint256 beforeBuy = buy.balanceOf(recipient);
        uint256 actualMid = lfjFirst ? pairSwap(true, amountIn, midInput, address(this))
                                      : v3Swap(true, amountIn, midInput, address(this));
        if (actualMid != midDelivered || mid.balanceOf(address(this)) != initial + midDelivered)
            revert SettlementMismatch();
        received = lfjFirst ? v3Swap(false, midInput, targetOut, recipient)
                            : pairSwap(false, midInput, targetOut, recipient);

        surplus = midDelivered - midInput;
        if (surplus != 0 && !mid.transfer(caller, surplus)) revert SettlementMismatch();
        spent = beforeSell - sell.balanceOf(caller);
        if (spent != amountIn || received != expectedOut || buy.balanceOf(recipient) != beforeBuy + received ||
            mid.balanceOf(address(this)) != initial ||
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

    // A zero target specifies exact input on either venue.
    function pairSwap(bool forY, uint256 input, uint256 target, address to) private returns (uint256 output) {
        if (target != 0) {
            (uint128 required, uint128 left,) = RoutePair(PAIR).getSwapIn(uint128(target), forY);
            if (left != 0 || required != input) revert SettlementMismatch();
        }
        (uint256 a, uint256 b) = balances(forY);
        if (!(forY ? RouteToken(BTC).transferFrom(payer, PAIR, input) : RouteToken(USDC).transfer(PAIR, input)))
            revert SettlementMismatch();
        uint256 packed = uint256(RoutePair(PAIR).swap(forY, to));
        (uint256 c, uint256 d) = balances(forY);
        output = forY ? packed >> 128 : uint128(packed);
        if (output == 0 || packed != (forY ? output << 128 : output) || c != a + input || d + output != b)
            revert SettlementMismatch();
    }

    function v3Swap(bool zero, uint256 input, uint256 target, address to) private returns (uint256 output) {
        // The sign identifies the paying token. Never accept a partial fill.
        pendingInput = zero ? int256(input) : -int256(input);
        (int256 x, int256 y) = RouteV3(UNI).swap(to, zero, target == 0 ? int256(input) : -int256(target),
            zero ? 4295128740 : 1461446703485210103287273052203988822378723970341, "");
        output = callbackOutput;
        if (pendingInput != 0 || output == 0 || (target != 0 && output != target) ||
            (zero ? x : y) != int256(input) || (zero ? y : x) != -int256(output)) revert SettlementMismatch();
        delete callbackOutput;
    }

    function uniswapV3SwapCallback(int256 a, int256 b, bytes calldata data) external {
        int256 due = pendingInput;
        bool zero = due > 0;
        int256 out = zero ? b : a;
        if (msg.sender != UNI || data.length != 0 || due == 0 || out >= 0 || out == type(int256).min ||
            (zero ? a != due : b != -due))
            revert SettlementMismatch();
        delete pendingInput;
        callbackOutput = uint256(-out);
        if (!(zero ? RouteToken(USDT).transferFrom(payer, UNI, uint256(a)) : RouteToken(USDC).transfer(UNI, uint256(b))))
            revert SettlementMismatch();
    }
}
