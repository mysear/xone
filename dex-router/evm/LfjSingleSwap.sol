// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

interface LfjToken {
    function balanceOf(address owner) external view returns (uint256);
    function transferFrom(address from, address to, uint256 amount) external returns (bool);
}

interface LfjPair {
    function getTokenX() external view returns (address);
    function getTokenY() external view returns (address);
    function getBinStep() external view returns (uint16);
    function getFactory() external view returns (address);
    function getReserves() external view returns (uint128, uint128);
    function getProtocolFees() external view returns (uint128, uint128);
    function getSwapIn(uint128 output, bool swapForY) external view returns (uint128, uint128, uint128);
    function swap(bool swapForY, address recipient) external returns (bytes32);
}

/// Avalanche v2.1 WAVAX/USDC only. The payer funds the pair directly.
/// ExactOut fixes the quoted minimum input and pays all rounding surplus to the recipient.
contract LfjSingleSwap {
    address private constant PAIR = 0xD446eb1660F766d533BeCeEf890Df7A69d26f7d1;
    address private constant IMPLEMENTATION = 0xee5A90098b270596Ec35D637b30d908C862c86df;
    address private constant FACTORY = 0x8e42f2F4101563bF679975178e880FD87d3eFd4e;
    address private constant X = 0xB31f66AA3C1e785363F0875A1B74E27b85FD66c7;
    address private constant Y = 0xB97EF9Ef8734C71904D8002F8b6Bc66Dd9c48a6E;

    error InvalidPlan();
    error InputChanged();
    error SettlementMismatch();
    error OutputLimit();

    function invalid(address account) private view returns (bool) {
        return account == address(0) || account == address(this) || account == PAIR ||
            account == IMPLEMENTATION || account == FACTORY || account == X || account == Y;
    }

    // LBPair derives the input from unaccounted balances. Reject donations
    // on either side instead of including them in this swap's payment.
    function reserves(LfjPair pair, bool swapForY) private view returns (uint256, uint256) {
        (uint128 rx, uint128 ry) = pair.getReserves();
        (uint128 fx, uint128 fy) = pair.getProtocolFees();
        uint256 x = uint256(rx) + fx;
        uint256 y = uint256(ry) + fy;
        if (LfjToken(X).balanceOf(PAIR) != x || LfjToken(Y).balanceOf(PAIR) != y) revert SettlementMismatch();
        return swapForY ? (x, y) : (y, x);
    }

    function execute(
        bool exactOut,
        bool swapForY,
        address caller,
        address recipient,
        uint256 amountIn,
        uint256 minOut,
        uint256 deadline
    ) external returns (uint256 spent, uint256 received) {
        if (block.chainid != 43114 || block.timestamp > deadline ||
            msg.sender != caller || tx.origin != caller || caller.code.length != 0 ||
            invalid(caller) || invalid(recipient) ||
            amountIn == 0 || amountIn > type(uint128).max || minOut == 0 || minOut > type(uint128).max)
            revert InvalidPlan();

        LfjPair pair = LfjPair(PAIR);
        if (PAIR.codehash != 0x17ba2bf000973329f9bb7a327e8dff7e0e90726074f058688badc8f6b087ba32 ||
            IMPLEMENTATION.codehash != 0x7448b22da032fbf210a2cb5e1b41c8abe69fa07f23d04b0bcaf9d0b1aa7f7158 ||
            pair.getTokenX() != X || pair.getTokenY() != Y ||
            pair.getFactory() != FACTORY || pair.getBinStep() != 20) revert InvalidPlan();
        if (exactOut) {
            (uint128 required, uint128 left,) = pair.getSwapIn(uint128(minOut), swapForY);
            if (required != amountIn || left != 0) revert InputChanged();
        }

        LfjToken sell = LfjToken(swapForY ? X : Y);
        LfjToken buy = LfjToken(swapForY ? Y : X);
        (uint256 oldIn, uint256 oldOut) = reserves(pair, swapForY);
        uint256 beforeSell = sell.balanceOf(caller);
        uint256 beforeBuy = buy.balanceOf(recipient);
        if (!sell.transferFrom(caller, PAIR, amountIn) || sell.balanceOf(PAIR) != oldIn + amountIn)
            revert SettlementMismatch();
        uint256 packed = uint256(pair.swap(swapForY, recipient));
        spent = beforeSell - sell.balanceOf(caller);
        received = buy.balanceOf(recipient) - beforeBuy;
        if (received < minOut) revert OutputLimit();
        (uint256 newIn, uint256 newOut) = reserves(pair, swapForY);
        if (spent != amountIn || newIn != oldIn + spent || newOut + received != oldOut ||
            received > type(uint128).max || packed != (swapForY ? received << 128 : received))
            revert SettlementMismatch();
    }
}
