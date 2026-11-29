// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

import {SplitRouter02, SplitToken} from "./OrderedV2Split.sol";

/// Atomic fan-out through a pinned Router02 over standard ERC20s.
contract SharedV2Prefix {
    SplitRouter02 public immutable router;
    bool private executing;

    struct Branch {
        uint256 input;
        uint256 output;
        address[] path;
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
        uint256 input,
        uint256 output,
        uint256 deadline,
        Branch[] calldata branches,
        address[] calldata prefix
    ) external {
        if (executing || branches.length < 2 || branches.length > 8 ||
            prefix.length < 2 || branches[0].path.length < 2 ||
            input == 0 || (exactOut && output == 0) ||
            recipient == address(0) || recipient == address(this) ||
            block.timestamp > deadline) revert InvalidPlan();
        executing = true;

        address sell = prefix[0];
        address fork = prefix[prefix.length - 1];
        address buy = branches[0].path[branches[0].path.length - 1];
        checkPath(prefix);
        uint256 intermediate = checkBranches(branches, prefix, fork, buy, exactOut, output);

        uint256 callerBefore = SplitToken(sell).balanceOf(msg.sender);
        uint256 recipientBefore = SplitToken(buy).balanceOf(recipient);
        uint256 sellBefore = SplitToken(sell).balanceOf(address(this));
        uint256 forkBefore = SplitToken(fork).balanceOf(address(this));
        uint256 spent = exactOut ? router.getAmountsIn(intermediate, prefix)[0] : input;
        if (spent == 0 || spent > input ||
            !SplitToken(sell).transferFrom(msg.sender, address(this), spent) ||
            !SplitToken(sell).approve(address(router), spent)) revert AmountMismatch();
        if (exactOut) {
            router.swapTokensForExactTokens(intermediate, spent, prefix, address(this), deadline);
        } else {
            router.swapExactTokensForTokens(spent, intermediate, prefix, address(this), deadline);
        }
        if (SplitToken(fork).balanceOf(address(this)) - forkBefore != intermediate) revert AmountMismatch();

        for (uint256 i; i < branches.length; ++i) {
            Branch calldata branch = branches[i];
            if (!SplitToken(fork).approve(address(router), branch.input)) revert AmountMismatch();
            if (exactOut) {
                if (router.getAmountsIn(branch.output, branch.path)[0] != branch.input) revert AmountMismatch();
                router.swapTokensForExactTokens(branch.output, branch.input, branch.path, recipient, deadline);
            } else {
                router.swapExactTokensForTokens(branch.input, 0, branch.path, recipient, deadline);
            }
        }
        uint256 received = SplitToken(buy).balanceOf(recipient) - recipientBefore;
        if (callerBefore - SplitToken(sell).balanceOf(msg.sender) != spent ||
            SplitToken(sell).balanceOf(address(this)) != sellBefore ||
            SplitToken(fork).balanceOf(address(this)) != forkBefore ||
            (exactOut ? received != output : received < output)) revert AmountMismatch();
        executing = false;
    }

    function checkBranches(
        Branch[] calldata branches,
        address[] calldata prefix,
        address fork,
        address buy,
        bool exactOut,
        uint256 output
    ) private pure returns (uint256 intermediate) {
        uint256 totalOutput;
        for (uint256 i; i < branches.length; ++i) {
            Branch calldata branch = branches[i];
            checkPath(branch.path);
            if (branch.input == 0 || (exactOut ? branch.output == 0 : branch.output != 0) ||
                branch.path[0] != fork || branch.path[branch.path.length - 1] != buy ||
                prefix.length + branch.path.length > 10) revert InvalidPlan();
            for (uint256 j = 1; j < branch.path.length; ++j) {
                for (uint256 k; k + 1 < prefix.length; ++k) {
                    if (branch.path[j] == prefix[k]) revert InvalidPlan();
                }
            }
            intermediate += branch.input;
            totalOutput += branch.output;
        }
        if (exactOut && totalOutput != output) revert InvalidPlan();
    }

    function checkPath(address[] calldata path) private pure {
        if (path.length < 2 || path.length > 9) revert InvalidPlan();
        for (uint256 i; i < path.length; ++i) {
            if (path[i] == address(0)) revert InvalidPlan();
            for (uint256 j; j < i; ++j) {
                if (path[i] == path[j]) revert InvalidPlan();
            }
        }
    }
}
