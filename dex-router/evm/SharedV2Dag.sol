// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

import {SplitRouter02, SplitToken} from "./OrderedV2Split.sol";

/// Replays a token DAG through one pinned Router02 using standard ERC20s.
contract SharedV2Dag {
    SplitRouter02 public immutable router;
    bool private executing;

    struct Step {
        address from;
        address to;
        uint256 input;
        uint256 output;
    }

    struct Balance {
        address token;
        uint256 start;
        uint256 available;
        bool spent;
    }

    error InvalidPlan();
    error AmountMismatch();

    constructor(SplitRouter02 router_) {
        if (address(router_).code.length == 0) revert InvalidPlan();
        router = router_;
    }

    function execute(
        bool exactOut,
        address recipient,
        address sell,
        address buy,
        uint256 input,
        uint256 output,
        uint256 deadline,
        Step[] calldata steps
    ) external {
        if (executing || steps.length < 2 || steps.length > 64 || input == 0 ||
            (exactOut && output == 0) || block.timestamp > deadline ||
            recipient == address(0) || recipient == address(this) ||
            sell == address(0) || buy == address(0) || sell == buy) revert InvalidPlan();
        executing = true;
        uint256 spent = checkSteps(steps, sell, buy, exactOut, output);
        if (exactOut ? spent > input : spent != input) revert AmountMismatch();

        uint256 callerBefore = SplitToken(sell).balanceOf(msg.sender);
        uint256 recipientBefore = SplitToken(buy).balanceOf(recipient);
        Balance[] memory balances = new Balance[](steps.length + 1);
        balances[0] = Balance(sell, SplitToken(sell).balanceOf(address(this)), spent, false);
        uint256 count = 1;
        if (!SplitToken(sell).transferFrom(msg.sender, address(this), spent)) revert AmountMismatch();
        address[] memory path = new address[](2);
        for (uint256 i; i < steps.length; ++i) {
            Step calldata step = steps[i];
            uint256 sourceIndex = find(balances, count, step.from);
            if (sourceIndex == count) revert InvalidPlan();
            Balance memory source = balances[sourceIndex];
            if (source.available < step.input) revert AmountMismatch();
            source.available -= step.input;
            source.spent = true;

            bool terminal = step.to == buy;
            address destination = terminal ? recipient : address(this);
            bool bindOutput = exactOut || !terminal;
            uint256 before = bindOutput ? SplitToken(step.to).balanceOf(destination) : 0;
            if (!terminal) {
                uint256 index = find(balances, count, step.to);
                if (index == count) {
                    balances[count++] = Balance(step.to, before, 0, false);
                }
                Balance memory target = balances[index];
                if (target.spent) revert InvalidPlan();
                target.available += step.output;
            }

            path[0] = step.from;
            path[1] = step.to;
            if (!SplitToken(step.from).approve(address(router), step.input)) revert AmountMismatch();
            if (exactOut) {
                if (router.getAmountsIn(step.output, path)[0] != step.input) revert AmountMismatch();
                router.swapTokensForExactTokens(step.output, step.input, path, destination, deadline);
            } else {
                router.swapExactTokensForTokens(step.input, step.output, path, destination, deadline);
            }
            if (bindOutput && SplitToken(step.to).balanceOf(destination) - before != step.output) {
                revert AmountMismatch();
            }
        }

        for (uint256 i; i < count; ++i) {
            Balance memory balance = balances[i];
            if (balance.available != 0 || SplitToken(balance.token).balanceOf(address(this)) != balance.start) {
                revert AmountMismatch();
            }
        }
        uint256 received = SplitToken(buy).balanceOf(recipient) - recipientBefore;
        if (callerBefore - SplitToken(sell).balanceOf(msg.sender) != spent ||
            (exactOut ? received != output : received < output)) revert AmountMismatch();
        executing = false;
    }

    function checkSteps(
        Step[] calldata steps,
        address sell,
        address buy,
        bool exactOut,
        uint256 output
    ) private pure returns (uint256 spent) {
        uint256 totalOut;
        for (uint256 i; i < steps.length; ++i) {
            Step calldata step = steps[i];
            bool terminal = step.to == buy;
            if (step.from == address(0) || step.to == address(0) ||
                step.from == step.to || step.from == buy || step.to == sell ||
                step.input == 0 || ((exactOut || !terminal) ? step.output == 0 : step.output != 0)) {
                revert InvalidPlan();
            }
            if (step.from == sell) spent += step.input;
            if (terminal) totalOut += step.output;
            for (uint256 j; j < i; ++j) {
                Step calldata earlier = steps[j];
                if ((earlier.from == step.from && earlier.to == step.to) ||
                    (earlier.from == step.to && earlier.to == step.from)) revert InvalidPlan();
            }
        }
        if (spent == 0 || (exactOut && totalOut != output)) revert InvalidPlan();
    }

    function find(Balance[] memory balances, uint256 count, address token) private pure returns (uint256) {
        for (uint256 i; i < count; ++i) {
            if (balances[i].token == token) return i;
        }
        return count;
    }
}
