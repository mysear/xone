// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

interface BaseSplitToken {
    function balanceOf(address account) external view returns (uint256);
    function transferFrom(address from, address to, uint256 amount) external returns (bool);
}

interface BaseSplitPool {
    function factory() external view returns (address);
    function token0() external view returns (address);
    function token1() external view returns (address);
    function swap(address recipient, bool zeroForOne, int256 amountSpecified, uint160 sqrtPriceLimit, bytes calldata data)
        external returns (int256 amount0, int256 amount1);
}

/// Ordered single-hop WETH/USDC splits on Base. Both pools collect the input
/// directly from the payer in their callback and send output to the recipient.
contract BaseV3Split {
    address private constant WETH = 0x4200000000000000000000000000000000000006;
    address private constant USDC = 0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913;
    address private constant UNI = 0xd0b53D9277642d899DF5C87A3966A349A798F224;
    address private constant SLIP = 0xb2cc224c1c9feE385f8ad6a55b4d94E92359DC59;
    address private constant UNI_FACTORY = 0x33128a8fC17869897dcE68Ed026d694621f6FDfD;
    address private constant SLIP_FACTORY = 0x5e7BB104d84c7CB9B682AaC2F3d509f5F406809A;
    uint160 private constant MIN_PRICE = 4295128740;
    uint160 private constant MAX_PRICE = 1461446703485210103287273052203988822378723970341;

    error InvalidPlan();
    error SettlementMismatch();
    error InputLimit();
    error OutputLimit();

    address private payer;
    bool private sellWeth;
    address private activePool;
    int256 private specified;
    uint256 private remaining;

    function execute(
        bool exactOut,
        bool zeroForOne,
        bool slipFirst,
        address caller,
        address recipient,
        uint256 firstAmount,
        uint256 secondAmount,
        uint256 limit,
        uint256 deadline
    ) external returns (uint256 spent, uint256 received) {
        // msg.sender authorizes payment. Slipstream also prices by origin,
        // so a relayer cannot execute a quote priced for a different account.
        if (block.chainid != 8453 || block.timestamp > deadline || payer != address(0) ||
            msg.sender != caller || tx.origin != caller || caller == address(0) || caller.code.length != 0 ||
            recipient == address(0) || recipient == address(this) || recipient == UNI || recipient == SLIP ||
            firstAmount == 0 || secondAmount == 0 || firstAmount > uint256(type(int256).max) ||
            secondAmount > uint256(type(int256).max) || limit == 0) revert InvalidPlan();

        payer = caller;
        sellWeth = zeroForOne;
        uint256 total = firstAmount + secondAmount;
        uint256 cap = exactOut ? limit : total;
        remaining = cap;
        uint256 beforeSell = BaseSplitToken(zeroForOne ? WETH : USDC).balanceOf(caller);
        uint256 beforeBuy = BaseSplitToken(zeroForOne ? USDC : WETH).balanceOf(recipient);
        received = swap(slipFirst ? SLIP : UNI, recipient, exactOut, firstAmount);
        received += swap(slipFirst ? UNI : SLIP, recipient, exactOut, secondAmount);
        spent = cap - remaining;
        if (beforeSell - BaseSplitToken(zeroForOne ? WETH : USDC).balanceOf(caller) != spent ||
            BaseSplitToken(zeroForOne ? USDC : WETH).balanceOf(recipient) - beforeBuy != received ||
            (exactOut ? received != total : spent != total)) revert SettlementMismatch();
        if (!exactOut && received < limit) revert OutputLimit();
        delete remaining;
        delete sellWeth;
        delete payer;
    }

    function swap(address target, address recipient, bool exactOut, uint256 amount) private returns (uint256) {
        BaseSplitPool pool = BaseSplitPool(target);
        if (pool.factory() != (target == SLIP ? SLIP_FACTORY : UNI_FACTORY) ||
            pool.token0() != WETH || pool.token1() != USDC) revert InvalidPlan();
        uint256 available = remaining;
        activePool = target;
        specified = exactOut ? -int256(amount) : int256(amount);
        (int256 a, int256 b) = pool.swap(recipient, sellWeth, specified, sellWeth ? MIN_PRICE : MAX_PRICE, "");
        (uint256 paid, uint256 bought) = deltas(a, b);
        if (activePool != address(0) || paid != available - remaining) revert SettlementMismatch();
        delete specified;
        return bought;
    }

    function deltas(int256 a, int256 b) private view returns (uint256 paid, uint256 bought) {
        (int256 input, int256 output) = sellWeth ? (a, b) : (b, a);
        if (input <= 0 || output >= 0 || output == type(int256).min ||
            (specified > 0 ? input : output) != specified) revert SettlementMismatch();
        return (uint256(input), uint256(-output));
    }

    function uniswapV3SwapCallback(int256 a, int256 b, bytes calldata data) external {
        if (payer == address(0) || msg.sender != activePool || data.length != 0) revert InvalidPlan();
        (uint256 due,) = deltas(a, b);
        if (due > remaining) revert InputLimit();
        delete activePool;
        remaining -= due;
        if (!BaseSplitToken(sellWeth ? WETH : USDC).transferFrom(payer, msg.sender, due)) {
            revert SettlementMismatch();
        }
    }
}
