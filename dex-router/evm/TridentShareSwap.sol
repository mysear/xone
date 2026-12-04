// SPDX-License-Identifier: MIT
pragma solidity 0.8.19;

interface TridentWalletToken {
    function balanceOf(address owner) external view returns (uint256);
    function allowance(address owner, address spender) external view returns (uint256);
    function approve(address spender, uint256 amount) external returns (bool);
    function transferFrom(address owner, address recipient, uint256 amount) external returns (bool);
}

interface TridentBento {
    function balanceOf(address token, address account) external view returns (uint256);
    function toShare(address token, uint256 amount, bool roundUp) external view returns (uint256);
    function toAmount(address token, uint256 shares, bool roundUp) external view returns (uint256);
    function deposit(address token, address from, address to, uint256 amount, uint256 shares)
        external returns (uint256 amountOut, uint256 sharesOut);
}

interface TridentMaster {
    function bento() external view returns (address);
    function pools(address pool) external view returns (bool);
}

interface TridentConstantProductFactory {
    function masterDeployer() external view returns (address);
    function calculatePoolAddress(address token0, address token1, uint256 fee, bool twap)
        external view returns (address);
}

interface TridentConstantProductPool {
    function token0() external view returns (address);
    function token1() external view returns (address);
    function swapFee() external view returns (uint256);
    function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 timestamp);
    function bento() external view returns (address);
    function masterDeployer() external view returns (address);
    function swap(bytes calldata data) external returns (uint256 outputShares);
}

/// Wallet-to-wallet settlement for standard ERC-20 routes in one pinned BentoBox.
contract TridentShareSwap {
    TridentMaster public immutable master;
    TridentBento public immutable bento;
    TridentConstantProductFactory public immutable factory;
    bool private active;

    struct Hop {
        address pool;
        bool twap;
    }

    error InvalidSwap();
    error AmountMismatch();
    error ReentrantSwap();

    constructor(TridentMaster master_, TridentBento bento_, TridentConstantProductFactory factory_) {
        if (address(master_).code.length == 0 || address(bento_).code.length == 0 ||
            address(factory_).code.length == 0 || master_.bento() != address(bento_) ||
            factory_.masterDeployer() != address(master_)) revert InvalidSwap();
        master = master_;
        bento = bento_;
        factory = factory_;
    }

    function execute(Hop[] calldata path, address sell, address buy, uint256 input, uint256 minimum,
        address recipient, uint256 deadline) external returns (uint256 received)
    {
        begin(path.length, sell, buy, input, minimum, recipient, deadline);
        address[] memory tokens = validatePath(path, sell, buy, recipient);
        return settle(path, tokens, input, minimum, recipient);
    }

    function executeExactOut(Hop[] calldata path, address sell, address buy, uint256 maximum, uint256 target,
        address recipient, uint256 deadline) external returns (uint256 spent, uint256 received)
    {
        begin(path.length, sell, buy, maximum, target, recipient, deadline);
        address[] memory tokens = validatePath(path, sell, buy, recipient);
        uint256 shares = bento.toShare(buy, target, true);
        for (uint256 i = path.length; i != 0; --i) {
            shares = requiredShares(path[i - 1].pool, tokens[i - 1], tokens[i - 1] < tokens[i], shares);
        }
        spent = bento.toAmount(sell, shares, true);
        if (spent == 0 || spent > maximum) revert AmountMismatch();
        received = settle(path, tokens, spent, target, recipient);
    }

    function requiredShares(address poolAddress, address tokenIn, bool zeroForOne, uint256 target)
        private view returns (uint256)
    {
        TridentConstantProductPool pool = TridentConstantProductPool(poolAddress);
        (uint112 reserve0, uint112 reserve1,) = pool.getReserves();
        (uint256 reserveIn, uint256 reserveOut) = zeroForOne ? (reserve0, reserve1) : (reserve1, reserve0);
        uint256 fee = pool.swapFee();
        if (reserveIn == 0 || target == 0 || target >= reserveOut || fee >= 10_000) revert AmountMismatch();
        uint256 balance = bento.balanceOf(tokenIn, poolAddress);
        if (balance < reserveIn || balance >= type(uint112).max) revert AmountMismatch();
        uint256 denominator = (reserveOut - target) * (10_000 - fee);
        uint256 required = (reserveIn * target * 10_000 + denominator - 1) / denominator;
        uint256 prefunded = balance - reserveIn;
        uint256 input = required > prefunded ? required - prefunded : 1;
        if (input > type(uint112).max - balance) revert AmountMismatch();
        return input;
    }

    function begin(uint256 pathLength, address sell, address buy, uint256 input, uint256 minimum,
        address recipient, uint256 deadline) private
    {
        if (active) revert ReentrantSwap();
        if (pathLength == 0 || pathLength > 8 || sell == buy || input == 0 || minimum == 0 ||
            sell.code.length == 0 || buy.code.length == 0 || recipient == address(0) ||
            recipient == address(this) || recipient == address(bento) || block.timestamp > deadline) {
            revert InvalidSwap();
        }
        active = true;
    }

    function settle(Hop[] calldata path, address[] memory tokens, uint256 input, uint256 minimum,
        address recipient) private returns (uint256 received)
    {
        TridentWalletToken outputToken = TridentWalletToken(tokens[path.length]);
        uint256 recipientBefore = outputToken.balanceOf(recipient);
        deposit(tokens[0], path[0].pool, input);

        for (uint256 i; i < path.length; ++i) {
            bool last = i + 1 == path.length;
            address target = last ? recipient : path[i + 1].pool;
            TridentConstantProductPool(path[i].pool).swap(abi.encode(tokens[i], target, last));
        }
        uint256 recipientAfter = outputToken.balanceOf(recipient);
        if (recipientAfter < recipientBefore || recipientAfter - recipientBefore < minimum) revert AmountMismatch();
        received = recipientAfter - recipientBefore;
        active = false;
    }

    function validatePath(Hop[] calldata path, address sell, address buy, address recipient)
        private view returns (address[] memory tokens)
    {
        tokens = new address[](path.length + 1);
        tokens[0] = sell;
        for (uint256 i; i < path.length; ++i) {
            address next = nextToken(path[i], tokens[i], recipient);
            for (uint256 j; j <= i; ++j) {
                if (tokens[j] == next) revert InvalidSwap();
            }
            tokens[i + 1] = next;
        }
        if (tokens[path.length] != buy) revert InvalidSwap();
    }

    function nextToken(Hop calldata hop, address input, address recipient) private view returns (address) {
        address id = hop.pool;
        if (id == recipient || id.code.length == 0 || !master.pools(id)) revert InvalidSwap();
        TridentConstantProductPool pool = TridentConstantProductPool(id);
        address token0 = pool.token0();
        address token1 = pool.token1();
        if (token0 >= token1 || token0.code.length == 0 || token1.code.length == 0 ||
            pool.bento() != address(bento) || pool.masterDeployer() != address(master) ||
            factory.calculatePoolAddress(token0, token1, pool.swapFee(), hop.twap) != id) {
            revert InvalidSwap();
        }
        if (input == token0) return token1;
        if (input == token1) return token0;
        revert InvalidSwap();
    }

    function deposit(address sell, address pool, uint256 input) private {
        TridentWalletToken token = TridentWalletToken(sell);
        uint256 payerBefore = token.balanceOf(msg.sender);
        uint256 executorBefore = token.balanceOf(address(this));
        uint256 vaultBefore = token.balanceOf(address(bento));
        if (token.allowance(address(this), address(bento)) != 0 ||
            !token.transferFrom(msg.sender, address(this), input) ||
            token.balanceOf(address(this)) != executorBefore + input ||
            !token.approve(address(bento), input)) revert AmountMismatch();
        (uint256 paid, uint256 shares) = bento.deposit(sell, address(this), pool, input, 0);
        if (paid != input || shares == 0 || token.balanceOf(msg.sender) + input != payerBefore ||
            token.balanceOf(address(this)) != executorBefore || token.balanceOf(address(bento)) != vaultBefore + input ||
            token.allowance(address(this), address(bento)) != 0) revert AmountMismatch();
    }
}
