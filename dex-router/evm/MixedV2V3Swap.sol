// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

interface MixedToken {
    function balanceOf(address account) external view returns (uint256);
    function transfer(address to, uint256 amount) external returns (bool);
    function transferFrom(address from, address to, uint256 amount) external returns (bool);
}

interface MixedV2Factory {
    function getPair(address tokenA, address tokenB) external view returns (address);
}

interface MixedV3Factory {
    function getPool(address tokenA, address tokenB, uint24 fee) external view returns (address);
}

interface MixedV2Pair {
    function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 timestamp);
    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
}

interface MixedV3Pool {
    function swap(address recipient, bool zeroForOne, int256 amountSpecified, uint160 sqrtPriceLimit, bytes calldata data)
        external returns (int256 amount0, int256 amount1);
}

/// Executes ordered routes through the canonical pairs and pools of two pinned factories.
/// Each leg sees changes made by earlier legs. Exact output sources the amount due to
/// each pool from the previous hop, paying the caller's token only at the first hop.
contract MixedV2V3Swap {
    address public immutable v2Factory;
    address public immutable v3Factory;

    uint160 private constant MIN_PRICE = 4295128740;
    uint160 private constant MAX_PRICE = 1461446703485210103287273052203988822378723970341;

    address private payer;
    uint256 private remaining;
    address private callbackPool;
    bytes32 private callbackHash;

    struct Hop {
        address pool;
        address tokenIn;
        address tokenOut;
        uint24 fee;
        bool v3;
    }

    struct Leg {
        uint256 amount;
        Hop[] hops;
    }

    error InvalidPlan();
    error SettlementMismatch();

    constructor(address v2Factory_, address v3Factory_) {
        if (v2Factory_.code.length == 0 || v3Factory_.code.length == 0 || v2Factory_ == v3Factory_) {
            revert InvalidPlan();
        }
        v2Factory = v2Factory_;
        v3Factory = v3Factory_;
    }

    function execute(
        bool exactOut,
        address recipient,
        address sell,
        address buy,
        uint256 limit,
        uint256 deadline,
        Leg[] calldata legs
    ) external returns (uint256 spent, uint256 received) {
        if (payer != address(0) || block.timestamp > deadline || recipient == address(0) ||
            recipient == address(this) || sell == address(0) || buy == address(0) ||
            sell == buy || legs.length == 0 || legs.length > 8 || (exactOut && limit == 0)) {
            revert InvalidPlan();
        }
        payer = msg.sender;
        uint256 sellBefore = MixedToken(sell).balanceOf(msg.sender);
        uint256 buyBefore = MixedToken(buy).balanceOf(recipient);
        uint256 specified;
        for (uint256 i; i < legs.length; ++i) {
            validateLeg(legs[i], sell, buy, recipient);
            specified += legs[i].amount;
        }
        uint256 maxInput = exactOut ? limit : specified;
        remaining = maxInput;
        for (uint256 i; i < legs.length; ++i) {
            Leg calldata leg = legs[i];
            if (exactOut) {
                swapOut(leg.hops, leg.hops.length - 1, leg.amount, recipient);
            } else {
                swapIn(leg.hops, leg.amount, recipient);
            }
        }
        spent = maxInput - remaining;
        received = MixedToken(buy).balanceOf(recipient) - buyBefore;
        if (sellBefore - MixedToken(sell).balanceOf(msg.sender) != spent ||
            (exactOut ? received != specified : (spent != specified || received < limit))) {
            revert SettlementMismatch();
        }
        delete remaining;
        delete payer;
    }

    function validateLeg(Leg calldata leg, address sell, address buy, address recipient) private view {
        if (leg.amount == 0 || leg.hops.length == 0 || leg.hops.length > 8) revert InvalidPlan();
        address input = sell;
        for (uint256 i; i < leg.hops.length; ++i) {
            Hop calldata hop = leg.hops[i];
            if (hop.pool == address(0) || hop.pool == recipient || hop.pool == payer ||
                hop.tokenIn != input || hop.tokenOut == address(0) ||
                hop.tokenIn == hop.tokenOut || hop.tokenOut == sell ||
                (hop.tokenOut == buy) != (i + 1 == leg.hops.length)) {
                revert InvalidPlan();
            }
            address expected;
            if (hop.v3) {
                expected = MixedV3Factory(v3Factory).getPool(input, hop.tokenOut, hop.fee);
            } else {
                if (hop.fee != 0) revert InvalidPlan();
                expected = MixedV2Factory(v2Factory).getPair(input, hop.tokenOut);
            }
            if (expected != hop.pool) revert InvalidPlan();
            for (uint256 j; j < i; ++j) {
                if (leg.hops[j].pool == hop.pool || leg.hops[j].tokenOut == hop.tokenOut) revert InvalidPlan();
            }
            input = hop.tokenOut;
        }
    }

    function swapIn(Hop[] memory hops, uint256 amount, address recipient) private {
        uint256 startingBalance;
        for (uint256 i; i < hops.length; ++i) {
            Hop memory hop = hops[i];
            address destination = i + 1 == hops.length ? recipient : address(this);
            uint256 before = MixedToken(hop.tokenOut).balanceOf(destination);
            bool fromCaller = i == 0;
            uint256 output;
            if (hop.v3) {
                bytes memory data = abi.encode(false, fromCaller, i, amount, hops);
                (uint256 paid, uint256 received) = swapV3(hop, destination, signed(amount), data);
                if (paid != amount) revert SettlementMismatch();
                output = received;
            } else {
                (uint256 reserveIn, uint256 reserveOut) = reserves(hop);
                if (amount > type(uint112).max - reserveIn) revert SettlementMismatch();
                uint256 inputWithFee = amount * 997;
                output = inputWithFee * reserveOut / (reserveIn * 1000 + inputWithFee);
                pay(hop, fromCaller, amount);
                swapV2(hop, destination, output);
            }
            if ((!fromCaller && MixedToken(hop.tokenIn).balanceOf(address(this)) != startingBalance) ||
                output == 0 || MixedToken(hop.tokenOut).balanceOf(destination) - before != output) {
                revert SettlementMismatch();
            }
            startingBalance = before;
            amount = output;
        }
    }

    function swapOut(Hop[] memory hops, uint256 index, uint256 output, address recipient) private {
        Hop memory hop = hops[index];
        uint256 before = MixedToken(hop.tokenOut).balanceOf(recipient);
        if (hop.v3) {
            bytes memory data = abi.encode(true, index == 0, index, output, hops);
            (, uint256 received) = swapV3(hop, recipient, -signed(output), data);
            if (received != output) revert SettlementMismatch();
        } else {
            (uint256 reserveIn, uint256 reserveOut) = reserves(hop);
            if (output == 0 || output >= reserveOut) revert SettlementMismatch();
            uint256 required = reserveIn * output * 1000 / ((reserveOut - output) * 997) + 1;
            if (required > type(uint112).max - reserveIn) revert SettlementMismatch();
            if (index == 0) {
                pay(hop, true, required);
            } else {
                swapOut(hops, index - 1, required, hop.pool);
            }
            swapV2(hop, recipient, output);
        }
        if (MixedToken(hop.tokenOut).balanceOf(recipient) - before != output) revert SettlementMismatch();
    }

    function uniswapV3SwapCallback(int256 amount0, int256 amount1, bytes calldata data) external {
        if (payer == address(0) || msg.sender != callbackPool || keccak256(data) != callbackHash) {
            revert InvalidPlan();
        }
        delete callbackPool;
        delete callbackHash;
        (bool exactOut, bool fromCaller, uint256 index, uint256 specified, Hop[] memory hops) =
            abi.decode(data, (bool, bool, uint256, uint256, Hop[]));
        Hop memory hop = hops[index];
        (uint256 input, uint256 output) = deltas(hop, amount0, amount1);
        if (exactOut) {
            if (output != specified) revert SettlementMismatch();
            if (!fromCaller) {
                swapOut(hops, index - 1, input, msg.sender);
                return;
            }
        } else if (input != specified) {
            revert SettlementMismatch();
        }
        pay(hop, fromCaller, input);
    }

    function swapV3(Hop memory hop, address recipient, int256 amount, bytes memory data)
        private returns (uint256 input, uint256 output)
    {
        if (callbackPool != address(0)) revert InvalidPlan();
        callbackPool = hop.pool;
        callbackHash = keccak256(data);
        bool zeroForOne = hop.tokenIn < hop.tokenOut;
        (int256 amount0, int256 amount1) =
            MixedV3Pool(hop.pool).swap(recipient, zeroForOne, amount, zeroForOne ? MIN_PRICE : MAX_PRICE, data);
        if (callbackPool != address(0)) revert SettlementMismatch();
        return deltas(hop, amount0, amount1);
    }

    function swapV2(Hop memory hop, address recipient, uint256 output) private {
        bool zeroForOne = hop.tokenIn < hop.tokenOut;
        MixedV2Pair(hop.pool).swap(zeroForOne ? 0 : output, zeroForOne ? output : 0, recipient, "");
    }

    function reserves(Hop memory hop) private view returns (uint256 reserveIn, uint256 reserveOut) {
        (uint112 reserve0, uint112 reserve1,) = MixedV2Pair(hop.pool).getReserves();
        (reserveIn, reserveOut) = hop.tokenIn < hop.tokenOut ? (reserve0, reserve1) : (reserve1, reserve0);
        if (reserveIn == 0 || reserveOut == 0 ||
            MixedToken(hop.tokenIn).balanceOf(hop.pool) != reserveIn ||
            MixedToken(hop.tokenOut).balanceOf(hop.pool) != reserveOut) revert SettlementMismatch();
    }

    function deltas(Hop memory hop, int256 amount0, int256 amount1)
        private pure returns (uint256 input, uint256 output)
    {
        (int256 paid, int256 received) = hop.tokenIn < hop.tokenOut ? (amount0, amount1) : (amount1, amount0);
        if (paid <= 0 || received >= 0) revert SettlementMismatch();
        return (uint256(paid), uint256(-received));
    }

    function signed(uint256 amount) private pure returns (int256) {
        if (amount == 0 || amount > uint256(type(int256).max)) revert SettlementMismatch();
        return int256(amount);
    }

    function pay(Hop memory hop, bool fromCaller, uint256 amount) private {
        if (amount == 0) revert SettlementMismatch();
        uint256 before = MixedToken(hop.tokenIn).balanceOf(hop.pool);
        bytes memory data;
        if (fromCaller) {
            if (amount > remaining) revert SettlementMismatch();
            remaining -= amount;
            data = abi.encodeCall(MixedToken.transferFrom, (payer, hop.pool, amount));
        } else {
            data = abi.encodeCall(MixedToken.transfer, (hop.pool, amount));
        }
        (bool success, bytes memory output) = hop.tokenIn.call(data);
        if (!success || (output.length != 0 && (output.length != 32 || !abi.decode(output, (bool)))) ||
            MixedToken(hop.tokenIn).balanceOf(hop.pool) - before != amount) revert SettlementMismatch();
    }
}
